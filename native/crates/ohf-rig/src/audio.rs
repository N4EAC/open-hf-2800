//! Pure-Rust cross-platform 48 kHz live audio backend (`cpal`) for `ohf-rig`.
//!
//! Features:
//! - Stable `"<name>, <host API>"` device identifiers matching `ohf-app`'s `audio_select.rs`
//!   and Python's `audio_devices.py` (with numeric index and substring fallback).
//! - Automatic channel downmix (stereo/multi-channel -> mono) and streaming Kaiser-windowed
//!   sinc resampler fallback whenever hardware only supports a non-48 kHz rate (e.g. 44.1 kHz).
//! - Real-time lock-minimal RX callback accumulating 50 ms blocks into a bounded 256-block queue
//!   consumed by a dedicated `ohf-rig-rx` worker running [`MultiSlotBurstDetector`] and
//!   [`ChannelBusyDetector`], with backpressure idle-scan shedding at >= 12 blocks (~600 ms).
//! - Callback-driven non-blocking TX playback with 100 ms lead / 250 ms tail silence, live
//!   `tx_gain` ramping for `CALIBRATE_TX`, immediate `<1 ms` abort on TX Hold / TOT watchdog,
//!   and guaranteed PTT unkey in all exit paths.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, Host, SampleFormat, SampleRate, Stream, StreamConfig};
use num_complex::Complex64;
use ohf_l2::{
    burst_overlaps_session, BusyLevelsSnapshot, BusySensitivitySettings, CatStatusSnapshot,
    ContinuousTxResult, L2RigBackend, RxBurstPacket, RxHealthSnapshot,
};
use ohf_phy::filters::{bessel_i0, sinc_norm};
use ohf_phy::simd::dot_f64;
use ohf_proto::{AudioDeviceInfo, AUDIO_FS_HZ, USB_CARRIER_HZ};
use serde_json::{json, Map as JsonMap, Value as JsonValue};
use thiserror::Error;

use crate::busy::UNKNOWN_BAND;
use crate::detector::MultiSlotBurstDetector;
use crate::ptt::{CatPoller, PttDriver, PttWatchdog, VoxPtt};
use crate::{AudioTapFn, AudioWarningFn};

const RX_BLOCK_SAMPLES: usize = (AUDIO_FS_HZ as usize) / 20; // 2400 samples = 50 ms
const RX_QUEUE_CAPACITY: usize = 256;
const RX_SHED_BLOCKS: usize = 12; // ~600 ms backlog
const RX_SHED_RECENT_WINDOW_SEC: f64 = 30.0;

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("audio host error: {0}")]
    Host(String),
    #[error("audio device not found: {0}")]
    DeviceNotFound(String),
    #[error("stream config error: {0}")]
    Config(String),
    #[error("audio stream error: {0}")]
    Stream(String),
}

/// Host API human label matching PortAudio naming where practical.
fn host_api_label(host: &Host) -> String {
    let id = host.id();
    let name = id.name();
    if name.is_empty() {
        format!("{id:?}")
    } else {
        name.to_owned()
    }
}

/// Enumerate all available input & output audio devices with stable `"<name>, <host API>"` IDs.
pub fn probe_audio_devices() -> Result<(Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>), AudioError> {
    let host = cpal::default_host();
    let api = host_api_label(&host);

    let default_in_name = host.default_input_device().and_then(|d| d.name().ok());
    let default_out_name = host.default_output_device().and_then(|d| d.name().ok());

    struct RawDev {
        index: u32,
        name: String,
        hostapi: String,
        is_in: bool,
        is_out: bool,
        default_in: bool,
        default_out: bool,
        input_sr: u32,
        output_sr: u32,
    }

    let mut raw: Vec<RawDev> = Vec::new();
    let devices = host
        .devices()
        .map_err(|e| AudioError::Host(e.to_string()))?;
    for (idx, dev) in devices.enumerate() {
        let name = dev.name().unwrap_or_else(|_| format!("dev-{idx}"));
        let in_result = pick_stream_config(&dev, true);
        let out_result = pick_stream_config(&dev, false);
        if let (Err(input), Err(output)) = (&in_result, &out_result) {
            eprintln!("[audio-probe] Skipping {name}: input: {input}; output: {output}");
        }
        let in_cfg = in_result.ok();
        let out_cfg = out_result.ok();
        let is_in = in_cfg.is_some();
        let is_out = out_cfg.is_some();
        if !is_in && !is_out {
            continue;
        }
        let input_sr = in_cfg.as_ref().map(|(c, _)| c.sample_rate.0).unwrap_or(AUDIO_FS_HZ);
        let output_sr = out_cfg.as_ref().map(|(c, _)| c.sample_rate.0).unwrap_or(AUDIO_FS_HZ);
        let default_in = is_in && default_in_name.as_deref() == Some(name.as_str());
        let default_out = is_out && default_out_name.as_deref() == Some(name.as_str());
        raw.push(RawDev {
            index: idx as u32,
            name,
            hostapi: api.clone(),
            is_in,
            is_out,
            default_in,
            default_out,
            input_sr,
            output_sr,
        });
    }

    let make_ids = |is_input: bool| -> BTreeMap<u32, String> {
        let mut cands: Vec<(u32, String)> = Vec::new();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for d in &raw {
            if (is_input && !d.is_in) || (!is_input && !d.is_out) {
                continue;
            }
            let cand = if d.hostapi.is_empty() {
                d.name.clone()
            } else {
                format!("{}, {}", d.name, d.hostapi)
            };
            *counts.entry(cand.clone()).or_insert(0) += 1;
            cands.push((d.index, cand));
        }
        cands
            .into_iter()
            .map(|(idx, cand)| {
                let id = if counts.get(&cand).copied().unwrap_or(0) == 1 {
                    cand
                } else {
                    idx.to_string()
                };
                (idx, id)
            })
            .collect()
    };

    let in_ids = make_ids(true);
    let out_ids = make_ids(false);
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    for d in raw {
        if let Some(id) = in_ids.get(&d.index) {
            inputs.push(AudioDeviceInfo {
                id: id.clone(),
                name: d.name.clone(),
                is_default: d.default_in,
                sample_rates: vec![d.input_sr],
                hostapi: (!d.hostapi.is_empty()).then(|| d.hostapi.clone()),
                index: Some(d.index),
            });
        }
        if let Some(id) = out_ids.get(&d.index) {
            outputs.push(AudioDeviceInfo {
                id: id.clone(),
                name: d.name.clone(),
                is_default: d.default_out,
                sample_rates: vec![d.output_sr],
                hostapi: (!d.hostapi.is_empty()).then(|| d.hostapi.clone()),
                index: Some(d.index),
            });
        }
    }

    #[cfg(target_os = "linux")]
    {
        let has_pipewire_alsa = inputs.iter().any(|d| d.name == "pipewire")
            || outputs.iter().any(|d| d.name == "pipewire");
        if has_pipewire_alsa {
            let pw_nodes = crate::pipewire::query_pipewire_nodes();
            if !pw_nodes.is_empty() {
                let (mut pw_in, mut pw_out) = crate::pipewire::nodes_to_device_infos(&pw_nodes);
                pw_in.append(&mut inputs);
                pw_out.append(&mut outputs);
                inputs = pw_in;
                outputs = pw_out;
            }
        }
    }

    Ok((inputs, outputs))
}

enum AudioTarget {
    Tci(Arc<crate::tci_audio::TciAudioSession>),
    Cpal(Device),
    #[cfg(target_os = "linux")]
    AlsaPipeWire {
        pcm_name: String,
    },
}

fn resolve_audio_target(
    host: &Host,
    selector: Option<&str>,
    is_input: bool,
) -> Result<AudioTarget, AudioError> {
    // Tests only: open a raw ALSA PCM by name (e.g. `alsa-pcm:null`, which needs no hardware and
    // is not listed by cpal) through the same direct-ALSA path PipeWire nodes use.
    #[cfg(all(test, target_os = "linux"))]
    if let Some(pcm) = selector.and_then(|q| q.trim().strip_prefix("alsa-pcm:")) {
        return Ok(AudioTarget::AlsaPipeWire { pcm_name: pcm.to_owned() });
    }
    #[cfg(target_os = "linux")]
    if let Some(q) = selector.map(str::trim).filter(|s| !s.is_empty()) {
        if crate::pipewire::selector_may_be_pipewire(q) {
            let pw_nodes = crate::pipewire::query_pipewire_nodes();
            match crate::pipewire::resolve_pipewire_selector(q, &pw_nodes, is_input) {
                crate::pipewire::PipeWireMatch::Node(node) => {
                    let pcm_name = crate::pipewire::format_alsa_pipewire_pcm(&node.node_name)?;
                    return Ok(AudioTarget::AlsaPipeWire { pcm_name });
                }
                crate::pipewire::PipeWireMatch::ExplicitNotFound(msg)
                | crate::pipewire::PipeWireMatch::Ambiguous(msg) => {
                    return Err(AudioError::DeviceNotFound(msg));
                }
                crate::pipewire::PipeWireMatch::NotPipeWire => {}
            }
        }
    }
    resolve_device(host, selector, is_input).map(AudioTarget::Cpal)
}

fn resolve_device(host: &Host, selector: Option<&str>, is_input: bool) -> Result<Device, AudioError> {
    let sel = selector.map(str::trim).filter(|s| !s.is_empty());
    let Some(query) = sel else {
        let dev = if is_input {
            host.default_input_device()
        } else {
            host.default_output_device()
        };
        return dev.ok_or_else(|| {
            AudioError::DeviceNotFound(
                if is_input {
                    "no default input device"
                } else {
                    "no default output device"
                }
                .into(),
            )
        });
    };

    let api = host_api_label(host);
    let all: Vec<(usize, Device, String)> = host
        .devices()
        .map_err(|e| AudioError::Host(e.to_string()))?
        .enumerate()
        .filter_map(|(idx, d)| {
            let ok = pick_stream_config(&d, is_input).is_ok();
            if !ok {
                return None;
            }
            let name = d.name().unwrap_or_else(|_| format!("dev-{idx}"));
            Some((idx, d, name))
        })
        .collect();

    // 1. Exact `"<name>, <host API>"` match
    for (_, dev, name) in &all {
        let full = if api.is_empty() {
            name.clone()
        } else {
            format!("{name}, {api}")
        };
        if full == query || name == query {
            return Ok(dev.clone());
        }
    }

    // 2. Strip trailing `", <host API>"` if saved from PortAudio/another API name
    let query_name = query
        .rsplit_once(", ")
        .map(|(n, _)| n)
        .unwrap_or(query);
    for (_, dev, name) in &all {
        if name == query_name {
            return Ok(dev.clone());
        }
    }

    // 3. Case-insensitive substring match
    let q_low = query_name.to_ascii_lowercase();
    for (_, dev, name) in &all {
        if name.to_ascii_lowercase().contains(&q_low) {
            return Ok(dev.clone());
        }
    }

    // 4. Numeric index fallback
    if let Ok(req_idx) = query.parse::<usize>() {
        for (idx, dev, _) in &all {
            if *idx == req_idx {
                return Ok(dev.clone());
            }
        }
    }

    Err(AudioError::DeviceNotFound(query.to_owned()))
}

/// Select the best supported stream config: prefer 48 kHz, mono (or lowest channel count), F32.
fn pick_stream_config(device: &Device, is_input: bool) -> Result<(StreamConfig, SampleFormat), AudioError> {
    let default_cfg = if is_input {
        device.default_input_config()
    } else {
        device.default_output_config()
    };
    let ranges = if is_input {
        device.supported_input_configs().map(|r| r.collect())
    } else {
        device.supported_output_configs().map(|r| r.collect())
    };
    select_stream_config(default_cfg, ranges)
}

/// A failed default query does not rule out usable advertised stream configurations.
fn select_stream_config(
    default_cfg: Result<cpal::SupportedStreamConfig, cpal::DefaultStreamConfigError>,
    ranges: Result<Vec<cpal::SupportedStreamConfigRange>, cpal::SupportedStreamConfigsError>,
) -> Result<(StreamConfig, SampleFormat), AudioError> {
    let target_sr = SampleRate(AUDIO_FS_HZ);

    let try_ranges = |ranges: Vec<cpal::SupportedStreamConfigRange>| {
        let mut chosen: Option<(StreamConfig, SampleFormat, i32)> = None;
        for r in ranges {
            let sr = if r.min_sample_rate() <= target_sr && target_sr <= r.max_sample_rate() {
                target_sr
            } else {
                r.max_sample_rate()
            };
            let fmt = r.sample_format();
            if !matches!(fmt, SampleFormat::F32 | SampleFormat::I16 | SampleFormat::U16) {
                continue;
            }
            let ch = r.channels();
            let mut score = 0i32;
            if sr.0 == AUDIO_FS_HZ {
                score += 1000;
            }
            if fmt == SampleFormat::F32 {
                score += 200;
            } else if fmt == SampleFormat::I16 {
                score += 100;
            }
            if ch == 1 {
                score += 50;
            } else if ch == 2 {
                score += 30;
            }
            let cfg = r.with_sample_rate(sr).config();
            if chosen.as_ref().is_none_or(|c| score > c.2) {
                chosen = Some((cfg, fmt, score));
            }
        }
        chosen
    };

    let ranges_error = ranges.as_ref().err().map(ToString::to_string);
    if let Ok(ranges) = ranges {
        if let Some((cfg, fmt, _)) = try_ranges(ranges) {
            return Ok((cfg, fmt));
        }
    }
    let default_cfg = default_cfg.map_err(|e| AudioError::Config(format!(
        "default configuration: {e}; supported configurations: {}",
        ranges_error.as_deref().unwrap_or("no usable F32/I16/U16 configuration")
    )))?;
    let fmt = default_cfg.sample_format();
    Ok((default_cfg.config(), fmt))
}

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a.max(1)
}

/// Streaming Kaiser-windowed sinc resampler for non-48 kHz devices (e.g. 44.1 kHz <-> 48 kHz).
pub struct SincResampler {
    fs_in: u64,
    fs_out: u64,
    gcd_fs: u64,
    ratio_in_per_out: f64,
    cutoff: f64,
    half_taps: usize,
    beta: f64,
    inv_i0_beta: f64,
    /// Optional precomputed normalized polyphase FIR table (`n_phases * (2*half_taps + 2)`) for
    /// exact rational ratios with `fs_out / gcd <= 512` (covers 44.1k <-> 48k, 22.05k, 96k, etc.).
    polyphase_taps: Option<Vec<f64>>,
    hist: Vec<f64>,
    /// Exact rational input position: `hist_idx + phase_num / fs_out`, preventing float phase drift
    /// across chunk drains and long sessions.
    hist_idx: usize,
    phase_num: u64,
}

impl SincResampler {
    pub fn new(fs_in: u32, fs_out: u32) -> Self {
        let fs_in_u = (fs_in.max(1)) as u64;
        let fs_out_u = (fs_out.max(1)) as u64;
        let gcd_fs = gcd_u64(fs_in_u, fs_out_u);
        let ratio = (fs_in_u as f64) / (fs_out_u as f64);
        let cutoff = if ratio > 1.0 { 0.92 / ratio } else { 0.92 };
        let half_taps = 16usize;
        let beta = 6.5;
        let inv_i0_beta = 1.0 / bessel_i0(beta);

        let n_phases = fs_out_u / gcd_fs;
        let n_taps = 2 * half_taps + 2;
        let polyphase_taps = if fs_in_u != fs_out_u && n_phases <= 512 {
            let mut tbl = vec![0.0_f64; (n_phases as usize) * n_taps];
            let ht = half_taps as isize;
            for p in 0..(n_phases as usize) {
                let frac = (p as f64) / (n_phases as f64);
                let row = &mut tbl[p * n_taps..(p + 1) * n_taps];
                let mut wsum = 0.0_f64;
                for (ti, k) in (-ht..=(ht + 1)).enumerate() {
                    let x = (k as f64) - frac;
                    let u = x / (half_taps as f64);
                    if u.abs() <= 1.0 {
                        let win =
                            bessel_i0(beta * (1.0 - u * u).max(0.0).sqrt()) * inv_i0_beta;
                        let h = cutoff * sinc_norm(cutoff * x) * win;
                        row[ti] = h;
                        wsum += h;
                    }
                }
                if wsum.abs() > 1e-9 {
                    let inv_w = 1.0 / wsum;
                    for v in row.iter_mut() {
                        *v *= inv_w;
                    }
                }
            }
            Some(tbl)
        } else {
            None
        };

        Self {
            fs_in: fs_in_u,
            fs_out: fs_out_u,
            gcd_fs,
            ratio_in_per_out: ratio,
            cutoff,
            half_taps,
            beta,
            inv_i0_beta,
            polyphase_taps,
            hist: Vec::new(),
            hist_idx: 0,
            phase_num: 0,
        }
    }

    pub fn process(&mut self, input: &[f64]) -> Vec<f64> {
        if self.fs_in == self.fs_out {
            return input.to_vec();
        }
        if input.is_empty() {
            return Vec::new();
        }
        self.hist.extend_from_slice(input);
        let ht = self.half_taps as isize;
        let n_taps = 2 * self.half_taps + 2;
        let hist_len = self.hist.len() as isize;
        let limit = hist_len - ht - 2;
        if limit <= 0 {
            return Vec::new();
        }
        let pos_f = (self.hist_idx as f64) + (self.phase_num as f64) / (self.fs_out as f64);
        let est_out = (((limit as f64) - pos_f) / self.ratio_in_per_out).max(0.0) as usize + 2;
        let mut out = Vec::with_capacity(est_out);
        while (self.hist_idx as isize) < limit {
            let center = self.hist_idx as isize;
            if let Some(ref tbl) = self.polyphase_taps {
                if center >= ht && (center + ht + 1) < hist_len {
                    let phase_idx = (self.phase_num / self.gcd_fs) as usize;
                    let taps = &tbl[phase_idx * n_taps..(phase_idx + 1) * n_taps];
                    let start = (center - ht) as usize;
                    out.push(dot_f64(&self.hist[start..start + n_taps], taps));
                    self.phase_num += self.fs_in;
                    self.hist_idx += (self.phase_num / self.fs_out) as usize;
                    self.phase_num %= self.fs_out;
                    continue;
                }
            }
            let frac = (self.phase_num as f64) / (self.fs_out as f64);
            let mut acc = 0.0_f64;
            let mut wsum = 0.0_f64;
            for k in -ht..=(ht + 1) {
                let idx = center + k;
                if idx >= 0 && (idx as usize) < self.hist.len() {
                    let x = (k as f64) - frac;
                    let u = x / (self.half_taps as f64);
                    if u.abs() <= 1.0 {
                        let win = bessel_i0(self.beta * (1.0 - u * u).max(0.0).sqrt())
                            * self.inv_i0_beta;
                        let h = self.cutoff * sinc_norm(self.cutoff * x) * win;
                        acc += self.hist[idx as usize] * h;
                        wsum += h;
                    }
                }
            }
            out.push(if wsum.abs() > 1e-9 { acc / wsum } else { acc });
            self.phase_num += self.fs_in;
            self.hist_idx += (self.phase_num / self.fs_out) as usize;
            self.phase_num %= self.fs_out;
        }
        let consumed = (self.hist_idx as isize - ht - 1).max(0) as usize;
        if consumed > 0 && consumed <= self.hist.len() {
            self.hist.drain(..consumed);
            self.hist_idx -= consumed;
        }
        out
    }

    pub fn resample_buffer(input: &[f64], fs_in: u32, fs_out: u32) -> Vec<f64> {
        if fs_in == fs_out || input.is_empty() {
            return input.to_vec();
        }
        let mut rs = Self::new(fs_in, fs_out);
        let mut padded = Vec::with_capacity(input.len() + 40);
        padded.extend_from_slice(&[0.0; 18]);
        padded.extend_from_slice(input);
        padded.extend_from_slice(&[0.0; 22]);
        rs.process(&padded)
    }
}

/// Configuration for [`SoundcardRigBackend`].
pub struct SoundcardConfig {
    pub tci_audio: Option<Arc<crate::tci_audio::TciAudioSession>>,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub ptt: Option<Arc<dyn PttDriver>>,
    pub ptt_lead_ms: f64,
    pub ptt_tail_ms: f64,
    pub tx_gain: f64,
    pub tx_timeout_sec: f64,
    pub narrow_slots_hz: Vec<f64>,
    pub manual_freq_hz: Option<f64>,
    pub busy_sensitivity: Option<BusySensitivitySettings>,
}

impl Default for SoundcardConfig {
    fn default() -> Self {
        Self {
            tci_audio: None,
            input_device: None,
            output_device: None,
            ptt: None,
            ptt_lead_ms: 120.0,
            ptt_tail_ms: 120.0,
            tx_gain: 0.5,
            tx_timeout_sec: 25.0,
            narrow_slots_hz: Vec::new(),
            manual_freq_hz: None,
            busy_sensitivity: None,
        }
    }
}

struct RxBurstQueue {
    queue: Mutex<VecDeque<RxBurstPacket>>,
    cv: Condvar,
}

impl RxBurstQueue {
    fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
        }
    }

    fn push(&self, pkt: RxBurstPacket) {
        let mut q = self.queue.lock().unwrap();
        if q.len() >= 32 {
            q.pop_front();
        }
        q.push_back(pkt);
        self.cv.notify_one();
    }

    fn pop_timeout(&self, timeout: Duration) -> Option<RxBurstPacket> {
        let mut q = self.queue.lock().unwrap();
        if let Some(p) = q.pop_front() {
            return Some(p);
        }
        let (mut q, _) = self.cv.wait_timeout(q, timeout).unwrap();
        q.pop_front()
    }
}

struct RxHealthState {
    input_overflows: AtomicU64,
    rx_queue_drops: AtomicU64,
    rx_scans_shed: AtomicU64,
    rx_backlog_blocks: AtomicUsize,
    shed_times: Mutex<VecDeque<Instant>>,
    reported: Mutex<RxReportState>,
}

struct RxReportState {
    counts: [u64; 3],
    times: [Option<Instant>; 3],
}

impl RxHealthState {
    fn new() -> Self {
        Self {
            input_overflows: AtomicU64::new(0),
            rx_queue_drops: AtomicU64::new(0),
            rx_scans_shed: AtomicU64::new(0),
            rx_backlog_blocks: AtomicUsize::new(0),
            shed_times: Mutex::new(VecDeque::new()),
            reported: Mutex::new(RxReportState {
                counts: [0; 3],
                times: [None; 3],
            }),
        }
    }

    fn note_backlog(&self, depth: usize) -> bool {
        self.rx_backlog_blocks.store(depth, Ordering::Relaxed);
        if depth < RX_SHED_BLOCKS {
            return false;
        }
        let total = self.rx_scans_shed.fetch_add(1, Ordering::Relaxed) + 1;
        let now = Instant::now();
        let cutoff = now
            .checked_sub(Duration::from_secs_f64(RX_SHED_RECENT_WINDOW_SEC))
            .unwrap_or(now);
        let mut times = self.shed_times.lock().unwrap();
        while times.front().is_some_and(|&t| t < cutoff) {
            times.pop_front();
        }
        times.push_back(now);
        drop(times);
        if total == 1 || total.is_multiple_of(100) {
            println!(
                "[ohf-rx] Backpressure: shedding idle preamble scans to drain RX backlog (depth={depth} x 50 ms, total_shed={total})"
            );
        }
        true
    }

    fn recent_sheds(&self) -> u64 {
        let now = Instant::now();
        let cutoff = now
            .checked_sub(Duration::from_secs_f64(RX_SHED_RECENT_WINDOW_SEC))
            .unwrap_or(now);
        let mut times = self.shed_times.lock().unwrap();
        while times.front().is_some_and(|&t| t < cutoff) {
            times.pop_front();
        }
        times.len() as u64
    }

    fn report_events(&self, on_warning: &Option<AudioWarningFn>) {
        let now = Instant::now();
        let kinds = [
            ("audio_overflow", self.input_overflows.load(Ordering::Relaxed), 1.0),
            ("rx_queue_overflow", self.rx_queue_drops.load(Ordering::Relaxed), 1.0),
            ("rx_scans_shed", self.rx_scans_shed.load(Ordering::Relaxed), 5.0),
        ];
        let mut rep = self.reported.lock().unwrap();
        for (i, (kind, count, min_gap)) in kinds.into_iter().enumerate() {
            let prev = rep.counts[i];
            if count == prev {
                continue;
            }
            if prev != 0 {
                if let Some(last_t) = rep.times[i] {
                    if now.duration_since(last_t).as_secs_f64() < min_gap {
                        continue;
                    }
                }
            }
            rep.counts[i] = count;
            rep.times[i] = Some(now);
            if kind == "audio_overflow" && (prev == 0 || count / 20 != prev / 20) {
                println!("[ohf-rx] WARNING: audio input overflow (count={count})");
            } else if kind == "rx_queue_overflow" && (prev == 0 || count / 20 != prev / 20) {
                println!(
                    "[ohf-rx] WARNING: RX audio backlog overflow — lost 50 ms audio block(s) (count={count})! CPU cannot keep up with RX scanning."
                );
            }
            if let Some(ref cb) = on_warning {
                let mut info = JsonMap::new();
                info.insert("count".into(), json!(count));
                info.insert("new".into(), json!(count - prev));
                info.insert(
                    "backlog_blocks".into(),
                    json!(self.rx_backlog_blocks.load(Ordering::Relaxed)),
                );
                cb(kind, info);
            }
        }
    }

    fn snapshot(&self) -> RxHealthSnapshot {
        RxHealthSnapshot {
            rx_audio_drops: self.input_overflows.load(Ordering::Relaxed)
                + self.rx_queue_drops.load(Ordering::Relaxed),
            rx_queue_depth: self.rx_backlog_blocks.load(Ordering::Relaxed) as u32,
            rx_scans_shed: self.rx_scans_shed.load(Ordering::Relaxed),
            rx_scans_shed_recent: self.recent_sheds(),
        }
    }
}

enum TxJob {
    OneShot {
        buf: Arc<Vec<f32>>,
        pos: usize,
        done: Arc<AtomicBool>,
    },
    Continuous {
        base: Arc<Vec<f64>>,
        pos: usize,
        lead_left: usize,
        prev_gain: f64,
        deadline: Instant,
        timed_out: Arc<AtomicBool>,
    },
}

/// Shared state driving the persistent TX output audio stream.
///
/// The output stream stays open from [`SoundcardRigBackend::open`] until [`SoundcardRigBackend::close`]
/// so PipeWire / PulseAudio / `pavucontrol` keep the application's Playback volume slider
/// continuously visible and adjustable without keying PTT, and per-over stream open/close pops
/// and latency are eliminated. While idle, the callback hits an atomic fast-path (`active == false`)
/// and outputs exact digital zeros (`0.0` / `0` / `32768`) without locking.
struct TxOutputShared {
    active: AtomicBool,
    out_sr: AtomicU32,
    stream_error: AtomicBool,
    job: Mutex<Option<TxJob>>,
    tx_gain_bits: Arc<AtomicU64>,
    tx_abort: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    tx_abort_cv: Arc<(Mutex<()>, Condvar)>,
    on_audio_tap: Arc<Mutex<Option<AudioTapFn>>>,
}

impl TxOutputShared {
    fn new(
        tx_gain_bits: Arc<AtomicU64>,
        tx_abort: Arc<AtomicBool>,
        closed: Arc<AtomicBool>,
        tx_abort_cv: Arc<(Mutex<()>, Condvar)>,
        on_audio_tap: Arc<Mutex<Option<AudioTapFn>>>,
    ) -> Self {
        Self {
            active: AtomicBool::new(false),
            out_sr: AtomicU32::new(AUDIO_FS_HZ),
            stream_error: AtomicBool::new(false),
            job: Mutex::new(None),
            tx_gain_bits,
            tx_abort,
            closed,
            tx_abort_cv,
            on_audio_tap,
        }
    }

    fn sample_rate(&self) -> u32 {
        let sr = self.out_sr.load(Ordering::Relaxed);
        if sr == 0 {
            AUDIO_FS_HZ
        } else {
            sr
        }
    }

    fn notify_waiters(&self) {
        let _g = self.tx_abort_cv.0.lock().unwrap_or_else(|e| e.into_inner());
        self.tx_abort_cv.1.notify_all();
    }

    fn start_oneshot(&self, buf: Arc<Vec<f32>>, done: Arc<AtomicBool>) {
        if buf.is_empty() {
            done.store(true, Ordering::SeqCst);
            self.notify_waiters();
            return;
        }
        let mut g = self.job.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(TxJob::OneShot { buf, pos: 0, done });
        self.active.store(true, Ordering::Release);
    }

    fn start_continuous(
        &self,
        base: Arc<Vec<f64>>,
        lead_left: usize,
        start_gain: f64,
        deadline: Instant,
        timed_out: Arc<AtomicBool>,
    ) {
        if base.is_empty() {
            timed_out.store(true, Ordering::SeqCst);
            self.notify_waiters();
            return;
        }
        let mut g = self.job.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(TxJob::Continuous {
            base,
            pos: 0,
            lead_left,
            prev_gain: start_gain,
            deadline,
            timed_out,
        });
        self.active.store(true, Ordering::Release);
    }

    fn clear_job(&self) {
        let mut g = self.job.lock().unwrap_or_else(|e| e.into_inner());
        *g = None;
        self.active.store(false, Ordering::Release);
    }

    fn render_mono_frames(&self, out_mono: &mut Vec<f32>, frames: usize, tap_buf: &mut Vec<f64>) {
        out_mono.clear();
        out_mono.resize(frames, 0.0);
        if frames == 0 || !self.active.load(Ordering::Acquire) {
            return;
        }

        let mut should_notify = false;
        let mut tap_cb_to_call: Option<AudioTapFn> = None;
        tap_buf.clear();

        {
            let mut guard = self.job.lock().unwrap_or_else(|e| e.into_inner());
            if self.tx_abort.load(Ordering::Relaxed) || self.closed.load(Ordering::Relaxed) {
                if let Some(TxJob::OneShot { done, .. }) = guard.take() {
                    if !done.swap(true, Ordering::SeqCst) {
                        should_notify = true;
                    }
                }
                self.active.store(false, Ordering::Release);
            } else {
                let mut clear_now = false;
                match guard.as_mut() {
                    None => {
                        self.active.store(false, Ordering::Release);
                    }
                    Some(TxJob::OneShot { buf, pos, done }) => {
                        let p0 = *pos;
                        let n = buf.len();
                        let avail = n.saturating_sub(p0).min(frames);
                        out_mono[..avail].copy_from_slice(&buf[p0..p0 + avail]);
                        let next = (p0 + frames).min(n);
                        *pos = next;
                        if next >= n {
                            if !done.swap(true, Ordering::SeqCst) {
                                should_notify = true;
                            }
                            clear_now = true;
                        }
                    }
                    Some(TxJob::Continuous {
                        base,
                        pos,
                        lead_left,
                        prev_gain,
                        deadline,
                        timed_out,
                    }) => {
                        if Instant::now() >= *deadline {
                            timed_out.store(true, Ordering::SeqCst);
                            should_notify = true;
                            clear_now = true;
                        } else if *lead_left >= frames {
                            *lead_left -= frames;
                        } else {
                            let ll = *lead_left;
                            *lead_left = 0;
                            let target_g = f64::from_bits(self.tx_gain_bits.load(Ordering::Relaxed));
                            let start_g = *prev_gain;
                            *prev_gain = target_g;
                            let denom =
                                (frames.saturating_sub(ll).saturating_sub(1)).max(1) as f64;
                            let base_len = base.len();
                            let mut p = *pos;
                            tap_buf.reserve(frames);
                            for (f, dst) in out_mono.iter_mut().enumerate().take(frames) {
                                let s = if f < ll {
                                    0.0
                                } else {
                                    let raw = base[p];
                                    p = (p + 1) % base_len;
                                    let frac = ((f - ll) as f64) / denom;
                                    let g = start_g + (target_g - start_g) * frac;
                                    (raw * g).clamp(-0.99, 0.99)
                                };
                                tap_buf.push(s);
                                *dst = s as f32;
                            }
                            *pos = p;
                            tap_cb_to_call = self
                                .on_audio_tap
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                        }
                    }
                }
                if clear_now {
                    *guard = None;
                    self.active.store(false, Ordering::Release);
                }
            }
        }

        if should_notify {
            self.notify_waiters();
        }
        if let Some(cb) = tap_cb_to_call {
            cb(tap_buf, true);
        }
    }

    fn fill_f32(
        &self,
        data: &mut [f32],
        out_ch: usize,
        mono: &mut Vec<f32>,
        tap_buf: &mut Vec<f64>,
    ) {
        let ch = out_ch.max(1);
        let frames = data.len() / ch;
        if !self.active.load(Ordering::Acquire) {
            data.fill(0.0);
            return;
        }
        self.render_mono_frames(mono, frames, tap_buf);
        if ch == 1 {
            data[..frames].copy_from_slice(&mono[..frames]);
        } else {
            for (f, &s) in mono.iter().enumerate().take(frames) {
                let base = f * ch;
                for c in 0..ch {
                    data[base + c] = s;
                }
            }
        }
    }

    fn fill_i16(
        &self,
        data: &mut [i16],
        out_ch: usize,
        mono: &mut Vec<f32>,
        tap_buf: &mut Vec<f64>,
    ) {
        let ch = out_ch.max(1);
        let frames = data.len() / ch;
        if !self.active.load(Ordering::Acquire) {
            data.fill(0);
            return;
        }
        self.render_mono_frames(mono, frames, tap_buf);
        for (f, &s) in mono.iter().enumerate().take(frames) {
            let q = ((s as f64) * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
            let base = f * ch;
            for c in 0..ch {
                data[base + c] = q;
            }
        }
    }

    fn fill_u16(
        &self,
        data: &mut [u16],
        out_ch: usize,
        mono: &mut Vec<f32>,
        tap_buf: &mut Vec<f64>,
    ) {
        let ch = out_ch.max(1);
        let frames = data.len() / ch;
        if !self.active.load(Ordering::Acquire) {
            data.fill(32768);
            return;
        }
        self.render_mono_frames(mono, frames, tap_buf);
        for (f, &s) in mono.iter().enumerate().take(frames) {
            let q = (((s as f64) * 32767.0) + 32768.0)
                .round()
                .clamp(0.0, 65535.0) as u16;
            let base = f * ch;
            for c in 0..ch {
                data[base + c] = q;
            }
        }
    }
}

fn build_cpal_output_stream(
    out_dev: &Device,
    tx_out: &Arc<TxOutputShared>,
) -> Result<(Stream, u32), AudioError> {
    let (out_cfg, out_fmt) = pick_stream_config(out_dev, false)?;
    let out_sr = out_cfg.sample_rate.0;
    let out_ch = out_cfg.channels as usize;
    tx_out.out_sr.store(out_sr, Ordering::Relaxed);

    let err_out = Arc::clone(tx_out);
    let err_cb = move |err: cpal::StreamError| {
        eprintln!("[ohf-tx] Persistent output stream error: {err}");
        err_out.stream_error.store(true, Ordering::SeqCst);
        err_out.notify_waiters();
    };

    let stream = match out_fmt {
        SampleFormat::F32 => {
            let out_c = Arc::clone(tx_out);
            let mut mono = Vec::new();
            let mut tap_buf = Vec::new();
            out_dev.build_output_stream(
                &out_cfg,
                move |data: &mut [f32], _| {
                    out_c.fill_f32(data, out_ch, &mut mono, &mut tap_buf);
                },
                err_cb,
                None,
            )
        }
        SampleFormat::I16 => {
            let out_c = Arc::clone(tx_out);
            let mut mono = Vec::new();
            let mut tap_buf = Vec::new();
            out_dev.build_output_stream(
                &out_cfg,
                move |data: &mut [i16], _| {
                    out_c.fill_i16(data, out_ch, &mut mono, &mut tap_buf);
                },
                err_cb,
                None,
            )
        }
        SampleFormat::U16 => {
            let out_c = Arc::clone(tx_out);
            let mut mono = Vec::new();
            let mut tap_buf = Vec::new();
            out_dev.build_output_stream(
                &out_cfg,
                move |data: &mut [u16], _| {
                    out_c.fill_u16(data, out_ch, &mut mono, &mut tap_buf);
                },
                err_cb,
                None,
            )
        }
        other => {
            return Err(AudioError::Config(format!(
                "unsupported output sample format: {other:?}"
            )));
        }
    }
    .map_err(|e| AudioError::Stream(e.to_string()))?;

    stream
        .play()
        .map_err(|e| AudioError::Stream(e.to_string()))?;
    tx_out.stream_error.store(false, Ordering::SeqCst);
    Ok((stream, out_sr))
}

#[cfg(target_os = "linux")]
struct AlsaStreamMeta {
    rate: u32,
    channels: usize,
    is_f32: bool,
    period_frames: usize,
}

#[cfg(target_os = "linux")]
fn open_alsa_pcm(
    pcm_name: &str,
    dir: alsa::Direction,
) -> Result<(alsa::PCM, AlsaStreamMeta), AudioError> {
    use alsa::pcm::{Access, Format, HwParams};
    use alsa::ValueOr;

    let pcm = alsa::PCM::new(pcm_name, dir, false)
        .map_err(|e| AudioError::Stream(format!("ALSA open {pcm_name}: {e}")))?;
    let hwp = HwParams::any(&pcm).map_err(|e| AudioError::Config(e.to_string()))?;
    hwp.set_access(Access::RWInterleaved)
        .map_err(|e| AudioError::Config(e.to_string()))?;
    let is_f32 = if hwp.set_format(Format::float()).is_ok() {
        true
    } else {
        hwp.set_format(Format::s16())
            .map_err(|e| AudioError::Config(e.to_string()))?;
        false
    };
    let channels = if hwp.set_channels(1).is_ok() {
        1usize
    } else {
        hwp.set_channels_near(1)
            .map_err(|e| AudioError::Config(e.to_string()))? as usize
    };
    let rate = hwp
        .set_rate_near(AUDIO_FS_HZ, ValueOr::Nearest)
        .map_err(|e| AudioError::Config(e.to_string()))?;
    let target_period = ((rate as i64) / 50).max(256); // ~20 ms
    let _ = hwp.set_period_size_near(target_period, ValueOr::Nearest);
    let _ = hwp.set_buffer_size_near(target_period * 4);
    pcm.hw_params(&hwp)
        .map_err(|e| AudioError::Config(e.to_string()))?;
    drop(hwp);

    let applied = pcm
        .hw_params_current()
        .map_err(|e| AudioError::Config(e.to_string()))?;
    let period_frames = applied
        .get_period_size()
        .ok()
        .and_then(|v| usize::try_from(v).ok())
        .filter(|&n| (64..=16_384).contains(&n))
        .unwrap_or(960);
    drop(applied);

    pcm.prepare()
        .map_err(|e| AudioError::Stream(format!("ALSA prepare {pcm_name}: {e}")))?;

    Ok((
        pcm,
        AlsaStreamMeta {
            rate,
            channels: channels.max(1),
            is_f32,
            period_frames,
        },
    ))
}

type RxSampleHandler = Box<dyn FnMut(&[f64]) + Send>;

#[cfg(target_os = "linux")]
fn run_alsa_capture_thread(
    pcm_name: String,
    closed: Arc<AtomicBool>,
    rx_health: Arc<RxHealthState>,
    init_tx: mpsc::SyncSender<Result<(), AudioError>>,
    mut make_handler: impl FnMut(u32) -> RxSampleHandler,
) {
    use alsa::pcm::State;

    let (mut pcm, mut meta) = match open_alsa_pcm(&pcm_name, alsa::Direction::Capture) {
        Ok(v) => v,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };
    if let Err(e) = pcm.start() {
        let _ = init_tx.send(Err(AudioError::Stream(format!(
            "ALSA capture start {pcm_name}: {e}"
        ))));
        return;
    }
    let _ = init_tx.send(Ok(()));

    let mut handle = make_handler(meta.rate);
    let mut raw_f32: Vec<f32> = Vec::new();
    let mut raw_i16: Vec<i16> = Vec::new();
    let mut mono: Vec<f64> = Vec::new();

    while !closed.load(Ordering::Relaxed) {
        match pcm.wait(Some(100)) {
            Ok(false) => continue,
            Ok(true) => {}
            Err(e) => {
                if e.errno() == libc::EPIPE {
                    rx_health.input_overflows.fetch_add(1, Ordering::Relaxed);
                }
                if pcm.try_recover(e, true).is_ok() {
                    if pcm.state() == State::Prepared {
                        let _ = pcm.start();
                    }
                    continue;
                }
                if !closed.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(250));
                    if let Ok((new_pcm, new_meta)) = open_alsa_pcm(&pcm_name, alsa::Direction::Capture)
                    {
                        if new_pcm.start().is_ok() {
                            if new_meta.rate != meta.rate {
                                handle = make_handler(new_meta.rate);
                            }
                            pcm = new_pcm;
                            meta = new_meta;
                        }
                    }
                }
                continue;
            }
        }

        let ch = meta.channels;
        let samples_needed = meta.period_frames * ch;
        let read_res = if meta.is_f32 {
            raw_f32.resize(samples_needed, 0.0);
            match pcm.io_f32() {
                Ok(io) => io.readi(&mut raw_f32).map(|frames| {
                    mono.clear();
                    let n = frames * ch;
                    if ch <= 1 {
                        mono.extend(raw_f32[..n].iter().map(|&s| s as f64));
                    } else {
                        let inv = 1.0 / (ch as f64);
                        for frame in raw_f32[..n].chunks_exact(ch) {
                            let sum: f64 = frame.iter().map(|&s| s as f64).sum();
                            mono.push(sum * inv);
                        }
                    }
                }),
                Err(e) => Err(e),
            }
        } else {
            raw_i16.resize(samples_needed, 0);
            match pcm.io_i16() {
                Ok(io) => io.readi(&mut raw_i16).map(|frames| {
                    mono.clear();
                    let n = frames * ch;
                    if ch <= 1 {
                        mono.extend(raw_i16[..n].iter().map(|&s| (s as f64) / 32768.0));
                    } else {
                        let inv = 1.0 / ((ch as f64) * 32768.0);
                        for frame in raw_i16[..n].chunks_exact(ch) {
                            let sum: f64 = frame.iter().map(|&s| s as f64).sum();
                            mono.push(sum * inv);
                        }
                    }
                }),
                Err(e) => Err(e),
            }
        };

        match read_res {
            Ok(()) => {
                if !mono.is_empty() {
                    handle(&mono);
                }
            }
            Err(e) => {
                if e.errno() == libc::EPIPE {
                    rx_health.input_overflows.fetch_add(1, Ordering::Relaxed);
                }
                if pcm.try_recover(e, true).is_ok() {
                    if pcm.state() == State::Prepared {
                        let _ = pcm.start();
                    }
                } else if !closed.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(250));
                    if let Ok((new_pcm, new_meta)) = open_alsa_pcm(&pcm_name, alsa::Direction::Capture)
                    {
                        if new_pcm.start().is_ok() {
                            if new_meta.rate != meta.rate {
                                handle = make_handler(new_meta.rate);
                            }
                            pcm = new_pcm;
                            meta = new_meta;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn run_alsa_playback_thread(
    pcm_name: String,
    closed: Arc<AtomicBool>,
    tx_out: Arc<TxOutputShared>,
    init_tx: mpsc::SyncSender<Result<(), AudioError>>,
) {
    use alsa::pcm::State;

    let (mut pcm, mut meta) = match open_alsa_pcm(&pcm_name, alsa::Direction::Playback) {
        Ok(v) => v,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };
    tx_out.out_sr.store(meta.rate, Ordering::Relaxed);
    tx_out.stream_error.store(false, Ordering::SeqCst);
    let _ = init_tx.send(Ok(()));

    let mut mono_buf: Vec<f32> = Vec::new();
    let mut tap_buf: Vec<f64> = Vec::new();
    let mut out_f32: Vec<f32> = Vec::new();
    let mut out_i16: Vec<i16> = Vec::new();

    while !closed.load(Ordering::Relaxed) {
        let ch = meta.channels;
        let frames = meta.period_frames;
        let total_samples = frames * ch;

        if meta.is_f32 {
            out_f32.resize(total_samples, 0.0);
            tx_out.fill_f32(&mut out_f32, ch, &mut mono_buf, &mut tap_buf);
        } else {
            out_i16.resize(total_samples, 0);
            tx_out.fill_i16(&mut out_i16, ch, &mut mono_buf, &mut tap_buf);
        }

        let mut written_frames = 0usize;
        let mut need_reopen = false;
        while written_frames < frames && !closed.load(Ordering::Relaxed) {
            if pcm.state() == State::Running {
                match pcm.wait(Some(100)) {
                    Ok(false) => continue,
                    Ok(true) => {}
                    Err(e) => {
                        if pcm.try_recover(e, true).is_err() {
                            need_reopen = true;
                            break;
                        }
                        continue;
                    }
                }
            }
            let sample_off = written_frames * ch;
            let write_res = if meta.is_f32 {
                pcm.io_f32().and_then(|io| io.writei(&out_f32[sample_off..]))
            } else {
                pcm.io_i16().and_then(|io| io.writei(&out_i16[sample_off..]))
            };
            match write_res {
                Ok(0) => thread::sleep(Duration::from_millis(5)),
                Ok(n) => written_frames += n,
                Err(e) => {
                    if pcm.try_recover(e, true).is_err() {
                        need_reopen = true;
                        break;
                    }
                }
            }
        }

        if need_reopen && !closed.load(Ordering::Relaxed) {
            tx_out.stream_error.store(true, Ordering::SeqCst);
            eprintln!("[ohf-tx] ALSA PipeWire output stream lost; attempting reopen...");
            thread::sleep(Duration::from_millis(250));
            if let Ok((new_pcm, new_meta)) = open_alsa_pcm(&pcm_name, alsa::Direction::Playback) {
                tx_out.out_sr.store(new_meta.rate, Ordering::Relaxed);
                tx_out.stream_error.store(false, Ordering::SeqCst);
                pcm = new_pcm;
                meta = new_meta;
            }
        }
    }
}

/// Cross-platform live 48 kHz soundcard backend powered by `cpal` (plus direct Linux `pipewire-alsa`
/// node routing via `alsa`).
pub struct SoundcardRigBackend {
    tx_out: Arc<TxOutputShared>,
    ptt: Arc<PttWatchdog>,
    cat: CatPoller,
    ptt_lead_ms: f64,
    ptt_tail_ms: f64,
    tx_gain_bits: Arc<AtomicU64>,
    manual_freq_hz: Mutex<Option<f64>>,
    narrow_slots_hz: Mutex<Vec<f32>>,

    closed: Arc<AtomicBool>,
    tx_active: Arc<AtomicBool>,
    tx_abort: Arc<AtomicBool>,
    tx_abort_cv: Arc<(Mutex<()>, Condvar)>,
    tx_inhibit: AtomicBool,
    tx_stopped: AtomicBool,
    last_tx_aborted: AtomicBool,
    last_tx_keyed: AtomicBool,
    tx_lock: Mutex<()>,
    /// `true` while the burst that owns the transmitter is an OHFD beacon, so
    /// [`Self::abort_long_beacon`] can never abort an engine (L2) frame by mistake.
    beacon_owns_tx: AtomicBool,

    detector: Arc<Mutex<MultiSlotBurstDetector>>,
    channel_busy_flag: Arc<AtomicBool>,
    burst_active_flag: Arc<AtomicBool>,
    /// `(center_hz, narrow)` of each burst being captured, published with `burst_active_flag` (#62).
    burst_spans: Arc<Mutex<Vec<(f64, bool)>>>,

    rx_q: Arc<RxBurstQueue>,
    raw_rx_depth: Arc<AtomicUsize>,
    rx_health: Arc<RxHealthState>,
    levels: Arc<Mutex<(VecDeque<f64>, VecDeque<f64>)>>,
    clip_probe_active: Arc<AtomicBool>,
    clip_probe_buf: Arc<Mutex<Vec<f64>>>,
    on_audio_tap: Arc<Mutex<Option<AudioTapFn>>>,
    on_audio_warning: Arc<Mutex<Option<AudioWarningFn>>>,

    in_stream_thread: Mutex<Option<JoinHandle<()>>>,
    out_stream_thread: Mutex<Option<JoinHandle<()>>>,
    proc_thread: Mutex<Option<JoinHandle<()>>>,
}

impl SoundcardRigBackend {
    pub fn open(cfg: SoundcardConfig) -> Result<Self, AudioError> {
        let (in_target, out_target) = if let Some(session) = &cfg.tci_audio {
            (AudioTarget::Tci(session.clone()), AudioTarget::Tci(session.clone()))
        } else {
            let host = cpal::default_host();
            (resolve_audio_target(&host, cfg.input_device.as_deref(), true)?,
             resolve_audio_target(&host, cfg.output_device.as_deref(), false)?)
        };

        let closed = Arc::new(AtomicBool::new(false));
        let tx_active = Arc::new(AtomicBool::new(false));
        let tx_abort = Arc::new(AtomicBool::new(false));
        let tx_abort_cv = Arc::new((Mutex::new(()), Condvar::new()));

        let abort_wd = Arc::clone(&tx_abort);
        let cv_wd = Arc::clone(&tx_abort_cv);
        // Streaming and PTT must share one TCI client; AetherSDR only accepts
        // TX audio from the connection that owns the TX_CHRONO session.
        let raw_ptt: Arc<dyn PttDriver> = if let Some(session) = cfg.tci_audio {
            session
        } else {
            cfg.ptt.unwrap_or_else(|| Arc::new(VoxPtt))
        };
        let ptt = Arc::new(
            PttWatchdog::new(
                raw_ptt,
                cfg.tx_timeout_sec,
                Some(Arc::new(move || {
                    abort_wd.store(true, Ordering::SeqCst);
                    let _g = cv_wd.0.lock().unwrap();
                    cv_wd.1.notify_all();
                })),
            )
            .map_err(|e| AudioError::Stream(format!("PTT watchdog could not start: {e}")))?,
        );
        let ptt_trait: Arc<dyn PttDriver> = ptt.clone();
        let cat = CatPoller::new(ptt_trait);

        let tx_gain = if cfg.tx_gain.is_finite() {
            cfg.tx_gain.clamp(0.05, 5.0)
        } else {
            0.5
        };
        let tx_gain_bits = Arc::new(AtomicU64::new(tx_gain.to_bits()));

        let detector = Arc::new(Mutex::new(MultiSlotBurstDetector::new(
            AUDIO_FS_HZ as f64,
            USB_CARRIER_HZ as f64,
            &cfg.narrow_slots_hz,
            true,
            if cfg.narrow_slots_hz.is_empty() {
                0.25
            } else {
                0.35
            },
            cfg.busy_sensitivity,
        )));
        let channel_busy_flag = Arc::new(AtomicBool::new(false));
        let burst_active_flag = Arc::new(AtomicBool::new(false));
        let burst_spans = Arc::new(Mutex::new(Vec::<(f64, bool)>::new()));

        let rx_q = Arc::new(RxBurstQueue::new());
        let (raw_tx, raw_rx) = mpsc::sync_channel::<Vec<f64>>(RX_QUEUE_CAPACITY);
        let raw_rx_depth = Arc::new(AtomicUsize::new(0));
        let rx_health = Arc::new(RxHealthState::new());
        let levels = Arc::new(Mutex::new((VecDeque::new(), VecDeque::new())));
        let clip_probe_active = Arc::new(AtomicBool::new(false));
        let clip_probe_buf = Arc::new(Mutex::new(Vec::new()));
        let on_audio_tap: Arc<Mutex<Option<AudioTapFn>>> = Arc::new(Mutex::new(None));
        let on_audio_warning: Arc<Mutex<Option<AudioWarningFn>>> = Arc::new(Mutex::new(None));

        let tx_out = Arc::new(TxOutputShared::new(
            Arc::clone(&tx_gain_bits),
            Arc::clone(&tx_abort),
            Arc::clone(&closed),
            Arc::clone(&tx_abort_cv),
            Arc::clone(&on_audio_tap),
        ));

        let closed_c = Arc::clone(&closed);
        let tx_act_c = Arc::clone(&tx_active);
        let raw_tx_c = raw_tx;
        let depth_c = Arc::clone(&raw_rx_depth);
        let health_c = Arc::clone(&rx_health);
        let levels_c = Arc::clone(&levels);
        let clip_act_c = Arc::clone(&clip_probe_active);
        let clip_buf_c = Arc::clone(&clip_probe_buf);
        let tap_c = Arc::clone(&on_audio_tap);

        let make_callback_handler = move |in_sr: u32| -> RxSampleHandler {
            let closed_h = Arc::clone(&closed_c);
            let tx_act_h = Arc::clone(&tx_act_c);
            let raw_tx_h = raw_tx_c.clone();
            let depth_h = Arc::clone(&depth_c);
            let health_h = Arc::clone(&health_c);
            let levels_h = Arc::clone(&levels_c);
            let clip_act_h = Arc::clone(&clip_act_c);
            let clip_buf_h = Arc::clone(&clip_buf_c);
            let tap_h = Arc::clone(&tap_c);
            let mut accum: Vec<f64> = Vec::with_capacity(RX_BLOCK_SAMPLES * 2);
            let mut resampler = if in_sr != AUDIO_FS_HZ {
                Some(SincResampler::new(in_sr, AUDIO_FS_HZ))
            } else {
                None
            };

            Box::new(move |mono_samples: &[f64]| {
                if closed_h.load(Ordering::Relaxed) || tx_act_h.load(Ordering::Relaxed) {
                    accum.clear();
                    return;
                }
                // Rail-clip probe reads the device's raw samples: the resampler's band limiting rings
                // around flat tops and hides upstream clipping (PR #92 review).
                if clip_act_h.load(Ordering::Acquire) {
                    let mut buf = clip_buf_h.lock().unwrap();
                    if buf.len() < (in_sr as usize) * 2 {
                        buf.extend_from_slice(mono_samples);
                    }
                }
                if let Some(ref mut rs) = resampler {
                    let converted = rs.process(mono_samples);
                    accum.extend_from_slice(&converted);
                } else {
                    accum.extend_from_slice(mono_samples);
                }
                while accum.len() >= RX_BLOCK_SAMPLES {
                    let blk: Vec<f64> = accum.drain(..RX_BLOCK_SAMPLES).collect();
                    if let Some(cb) = tap_h.lock().unwrap().clone() {
                        cb(&blk, false);
                    }
                    let mut pk = 0.0_f64;
                    let mut sum_sq = 0.0_f64;
                    for &s in &blk {
                        let a = s.abs();
                        if a > pk {
                            pk = a;
                        }
                        sum_sq += s * s;
                    }
                    let rm = (sum_sq / (blk.len() as f64)).sqrt();
                    {
                        let mut lv = levels_h.lock().unwrap();
                        lv.0.push_back(pk);
                        lv.1.push_back(rm);
                        if lv.0.len() > 12 {
                            lv.0.pop_front();
                            lv.1.pop_front();
                        }
                    }
                    match raw_tx_h.try_send(blk) {
                        Ok(()) => {
                            depth_h.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) => {
                            health_h.rx_queue_drops.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            })
        };

        // Own the input stream on its own dedicated thread so `Stream`/`PCM` is created, played,
        // and dropped on the exact same thread (satisfies WASAPI/CoreAudio/ALSA thread affinity
        // without needing any `unsafe impl Send/Sync`).
        let (in_init_tx, in_init_rx) = mpsc::sync_channel::<Result<(), AudioError>>(1);
        let closed_in = Arc::clone(&closed);
        let cv_in = Arc::clone(&tx_abort_cv);
        let health_in = Arc::clone(&rx_health);
        let in_stream_thread = thread::Builder::new()
            .name("ohf-rig-in".into())
            .spawn(move || {
                let make_handler = make_callback_handler;
                match in_target {
                    AudioTarget::Tci(session) => {
                        session.set_rx(Some(make_handler(AUDIO_FS_HZ)));
                        let _ = in_init_tx.send(Ok(()));
                        while !closed_in.load(Ordering::Acquire) && session.is_live() {
                            thread::sleep(Duration::from_millis(20));
                        }
                        session.set_rx(None);
                    }

                    AudioTarget::Cpal(in_dev) => {
                        let (in_cfg, in_fmt) = match pick_stream_config(&in_dev, true) {
                            Ok(v) => v,
                            Err(e) => {
                                let _ = in_init_tx.send(Err(e));
                                return;
                            }
                        };
                        let in_channels = in_cfg.channels as usize;
                        let in_sr = in_cfg.sample_rate.0;
                        let err_cb = move |_err: cpal::StreamError| {
                            health_in.input_overflows.fetch_add(1, Ordering::Relaxed);
                        };
                        let build_res = match in_fmt {
                            SampleFormat::F32 => {
                                let mut handle = make_handler(in_sr);
                                let mut mono = Vec::new();
                                in_dev.build_input_stream(
                                    &in_cfg,
                                    move |data: &[f32], _| {
                                        mono.clear();
                                        if in_channels <= 1 {
                                            mono.extend(data.iter().map(|&s| s as f64));
                                        } else {
                                            let inv = 1.0 / (in_channels as f64);
                                            for frame in data.chunks_exact(in_channels) {
                                                let sum: f64 = frame.iter().map(|&s| s as f64).sum();
                                                mono.push(sum * inv);
                                            }
                                        }
                                        handle(&mono);
                                    },
                                    err_cb,
                                    None,
                                )
                            }
                            SampleFormat::I16 => {
                                let mut handle = make_handler(in_sr);
                                let mut mono = Vec::new();
                                in_dev.build_input_stream(
                                    &in_cfg,
                                    move |data: &[i16], _| {
                                        mono.clear();
                                        if in_channels <= 1 {
                                            mono.extend(data.iter().map(|&s| (s as f64) / 32768.0));
                                        } else {
                                            let inv = 1.0 / ((in_channels as f64) * 32768.0);
                                            for frame in data.chunks_exact(in_channels) {
                                                let sum: f64 = frame.iter().map(|&s| s as f64).sum();
                                                mono.push(sum * inv);
                                            }
                                        }
                                        handle(&mono);
                                    },
                                    err_cb,
                                    None,
                                )
                            }
                            SampleFormat::U16 => {
                                let mut handle = make_handler(in_sr);
                                let mut mono = Vec::new();
                                in_dev.build_input_stream(
                                    &in_cfg,
                                    move |data: &[u16], _| {
                                        mono.clear();
                                        if in_channels <= 1 {
                                            mono.extend(data.iter().map(|&s| {
                                                ((s as f64) - 32768.0) / 32768.0
                                            }));
                                        } else {
                                            let inv = 1.0 / ((in_channels as f64) * 32768.0);
                                            for frame in data.chunks_exact(in_channels) {
                                                let sum: f64 = frame
                                                    .iter()
                                                    .map(|&s| (s as f64) - 32768.0)
                                                    .sum();
                                                mono.push(sum * inv);
                                            }
                                        }
                                        handle(&mono);
                                    },
                                    err_cb,
                                    None,
                                )
                            }
                            other => {
                                let _ = in_init_tx.send(Err(AudioError::Config(format!(
                                    "unsupported input sample format: {other:?}"
                                ))));
                                return;
                            }
                        };
                        let stream = match build_res {
                            Ok(s) => s,
                            Err(e) => {
                                let _ = in_init_tx.send(Err(AudioError::Stream(e.to_string())));
                                return;
                            }
                        };
                        if let Err(e) = stream.play() {
                            let _ = in_init_tx.send(Err(AudioError::Stream(e.to_string())));
                            return;
                        }
                        let _ = in_init_tx.send(Ok(()));
                        let mut g = cv_in.0.lock().unwrap();
                        while !closed_in.load(Ordering::Relaxed) {
                            let (ng, _) =
                                cv_in.1.wait_timeout(g, Duration::from_millis(200)).unwrap();
                            g = ng;
                        }
                        drop(stream);
                    }
                    #[cfg(target_os = "linux")]
                    AudioTarget::AlsaPipeWire { pcm_name } => {
                        run_alsa_capture_thread(
                            pcm_name,
                            closed_in,
                            health_in,
                            in_init_tx,
                            make_handler,
                        );
                    }
                }
            })
            .map_err(|e| AudioError::Stream(e.to_string()))?;

        match in_init_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                closed.store(true, Ordering::SeqCst);
                let _ = in_stream_thread.join();
                ptt.close();
                return Err(e);
            }
            Err(_) => {
                closed.store(true, Ordering::SeqCst);
                let _ = in_stream_thread.join();
                ptt.close();
                return Err(AudioError::Stream("input audio thread exited during init".into()));
            }
        }

        // Spawn persistent TX output stream thread (mirrors `in_stream_thread`).
        let (out_init_tx, out_init_rx) = mpsc::sync_channel::<Result<(), AudioError>>(1);
        let closed_out = Arc::clone(&closed);
        let cv_out = Arc::clone(&tx_abort_cv);
        let tx_out_thread = Arc::clone(&tx_out);
        let out_stream_thread = thread::Builder::new()
            .name("ohf-rig-out".into())
            .spawn(move || match out_target {
                AudioTarget::Tci(session) => {
                    let tx = tx_out_thread.clone();
                    let mut mono = Vec::new();
                    let mut tap = Vec::new();
                    session.set_tx(Some(Box::new(move |samples, channels| {
                        tx.fill_f32(samples, channels, &mut mono, &mut tap);
                    })));
                    let _ = out_init_tx.send(Ok(()));
                    while !closed_out.load(Ordering::Acquire) && session.is_live() {
                        thread::sleep(Duration::from_millis(20));
                    }
                    session.set_tx(None);
                    if !closed_out.load(Ordering::Acquire) {
                        eprintln!("[ohf-tci] {}", session.error());
                        tx_out_thread.stream_error.store(true, Ordering::SeqCst);
                        tx_out_thread.tx_abort.store(true, Ordering::SeqCst);
                        tx_out_thread.clear_job();
                        tx_out_thread.notify_waiters();
                    }
                }

                AudioTarget::Cpal(out_dev) => {
                    let mut stream_opt = match build_cpal_output_stream(&out_dev, &tx_out_thread) {
                        Ok((s, _)) => Some(s),
                        Err(e) => {
                            let _ = out_init_tx.send(Err(e));
                            return;
                        }
                    };
                    let _ = out_init_tx.send(Ok(()));
                    let mut g = cv_out.0.lock().unwrap();
                    while !closed_out.load(Ordering::Relaxed) {
                        let (ng, _) =
                            cv_out.1.wait_timeout(g, Duration::from_millis(200)).unwrap();
                        g = ng;
                        if closed_out.load(Ordering::Relaxed) {
                            break;
                        }
                        if tx_out_thread.stream_error.load(Ordering::SeqCst) {
                            drop(g);
                            stream_opt.take();
                            thread::sleep(Duration::from_millis(250));
                            if !closed_out.load(Ordering::Relaxed) {
                                if let Ok((new_stream, _)) =
                                    build_cpal_output_stream(&out_dev, &tx_out_thread)
                                {
                                    stream_opt = Some(new_stream);
                                }
                            }
                            g = cv_out.0.lock().unwrap();
                        }
                    }
                    drop(g);
                    drop(stream_opt);
                }
                #[cfg(target_os = "linux")]
                AudioTarget::AlsaPipeWire { pcm_name } => {
                    run_alsa_playback_thread(pcm_name, closed_out, tx_out_thread, out_init_tx);
                }
            })
            .map_err(|e| AudioError::Stream(e.to_string()))?;

        match out_init_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                closed.store(true, Ordering::SeqCst);
                {
                    let _g = tx_abort_cv.0.lock().unwrap();
                    tx_abort_cv.1.notify_all();
                }
                let _ = in_stream_thread.join();
                let _ = out_stream_thread.join();
                ptt.close();
                return Err(e);
            }
            Err(_) => {
                closed.store(true, Ordering::SeqCst);
                {
                    let _g = tx_abort_cv.0.lock().unwrap();
                    tx_abort_cv.1.notify_all();
                }
                let _ = in_stream_thread.join();
                let _ = out_stream_thread.join();
                ptt.close();
                return Err(AudioError::Stream(
                    "output audio thread exited during init".into(),
                ));
            }
        }

        // Spawn RX DSP worker thread
        let closed_w = Arc::clone(&closed);
        let tx_act_w = Arc::clone(&tx_active);
        let det_w = Arc::clone(&detector);
        let busy_w = Arc::clone(&channel_busy_flag);
        let burst_w = Arc::clone(&burst_active_flag);
        let spans_w = Arc::clone(&burst_spans);
        let rx_q_w = Arc::clone(&rx_q);
        let depth_w = Arc::clone(&raw_rx_depth);
        let health_w = Arc::clone(&rx_health);
        let warn_w = Arc::clone(&on_audio_warning);

        let proc_thread = thread::Builder::new()
            .name("ohf-rig-rx".into())
            .spawn(move || {
                while !closed_w.load(Ordering::Relaxed) {
                    let warn_cb = warn_w.lock().unwrap().clone();
                    health_w.report_events(&warn_cb);
                    let blk = match raw_rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(b) => {
                            let prev = depth_w.load(Ordering::Relaxed);
                            if prev > 0 {
                                depth_w.fetch_sub(1, Ordering::Relaxed);
                            }
                            b
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    if tx_act_w.load(Ordering::Relaxed) {
                        let mut d = det_w.lock().unwrap();
                        d.reset();
                        busy_w.store(false, Ordering::Relaxed);
                        burst_w.store(false, Ordering::Relaxed);
                        spans_w.lock().unwrap().clear();
                        continue;
                    }
                    let depth = depth_w.load(Ordering::Relaxed);
                    let shed = health_w.note_backlog(depth);
                    let pkts = {
                        let mut d = det_w.lock().unwrap();
                        let out = d.push(&blk, shed);
                        busy_w.store(d.is_channel_busy(), Ordering::Relaxed);
                        *spans_w.lock().unwrap() = d.active_burst_spans();
                        burst_w.store(d.is_burst_active(), Ordering::Relaxed);
                        out
                    };
                    for pkt in pkts {
                        rx_q_w.push(pkt);
                    }
                }
            })
            .map_err(|e| AudioError::Stream(e.to_string()))?;

        let narrow_slots_f32: Vec<f32> = detector
            .lock()
            .unwrap()
            .narrow_slots_hz
            .iter()
            .map(|&f| f as f32)
            .collect();

        Ok(Self {
            tx_out,
            ptt,
            cat,
            ptt_lead_ms: cfg.ptt_lead_ms,
            ptt_tail_ms: cfg.ptt_tail_ms,
            tx_gain_bits,
            manual_freq_hz: Mutex::new(cfg.manual_freq_hz.filter(|&f| f.is_finite() && f > 0.0)),
            narrow_slots_hz: Mutex::new(narrow_slots_f32),
            closed,
            tx_active,
            tx_abort,
            tx_abort_cv,
            tx_inhibit: AtomicBool::new(false),
            tx_stopped: AtomicBool::new(false),
            last_tx_aborted: AtomicBool::new(false),
            last_tx_keyed: AtomicBool::new(false),
            tx_lock: Mutex::new(()),
            beacon_owns_tx: AtomicBool::new(false),
            detector,
            channel_busy_flag,
            burst_active_flag,
            burst_spans,
            rx_q,
            raw_rx_depth,
            rx_health,
            levels,
            clip_probe_active,
            clip_probe_buf,
            on_audio_tap,
            on_audio_warning,
            in_stream_thread: Mutex::new(Some(in_stream_thread)),
            out_stream_thread: Mutex::new(Some(out_stream_thread)),
            proc_thread: Mutex::new(Some(proc_thread)),
        })
    }

    pub fn set_audio_tap(&self, tap: Option<AudioTapFn>) {
        *self.on_audio_tap.lock().unwrap() = tap;
    }

    pub fn set_audio_warning(&self, cb: Option<AudioWarningFn>) {
        *self.on_audio_warning.lock().unwrap() = cb;
    }

    fn wait_abortable(&self, dur: Duration) -> bool {
        if dur.is_zero() {
            return self.tx_abort.load(Ordering::SeqCst);
        }
        let deadline = Instant::now() + dur;
        let mut g = self.tx_abort_cv.0.lock().unwrap();
        while !self.tx_abort.load(Ordering::SeqCst) {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (ng, _) = self.tx_abort_cv.1.wait_timeout(g, rem).unwrap();
            g = ng;
        }
        self.tx_abort.load(Ordering::SeqCst)
    }

    fn wait_for_output_stream_ready(&self) -> Result<(), AudioError> {
        if !self.tx_out.stream_error.load(Ordering::SeqCst) {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        while self.tx_out.stream_error.load(Ordering::SeqCst) {
            if self.tx_abort.load(Ordering::SeqCst) || self.closed.load(Ordering::SeqCst) {
                return Err(AudioError::Stream("TX aborted while output stream recovering".into()));
            }
            if Instant::now() >= deadline {
                return Err(AudioError::Stream("persistent output stream unavailable".into()));
            }
            thread::sleep(Duration::from_millis(25));
        }
        Ok(())
    }

    fn play_oneshot_buffer(&self, samples_48k: &[f64]) -> Result<(), AudioError> {
        if samples_48k.is_empty()
            || self.tx_abort.load(Ordering::SeqCst)
            || self.closed.load(Ordering::SeqCst)
        {
            return Ok(());
        }
        self.wait_for_output_stream_ready()?;
        let out_sr = self.tx_out.sample_rate();
        let buf: Arc<Vec<f32>> = Arc::new(
            SincResampler::resample_buffer(samples_48k, AUDIO_FS_HZ, out_sr)
                .into_iter()
                .map(|v| v as f32)
                .collect(),
        );
        let done = Arc::new(AtomicBool::new(false));
        self.tx_out.start_oneshot(Arc::clone(&buf), Arc::clone(&done));

        let hard_deadline = Instant::now()
            + Duration::from_secs_f64((buf.len() as f64) / (out_sr as f64) + 3.0);
        let mut g = self.tx_abort_cv.0.lock().unwrap();
        while !done.load(Ordering::SeqCst)
            && !self.tx_abort.load(Ordering::SeqCst)
            && !self.closed.load(Ordering::SeqCst)
        {
            let Some(rem) = hard_deadline.checked_duration_since(Instant::now()) else {
                println!("[ohf-tx] WARNING: TX OutputStream wait timed out; forcing clean TX recovery.");
                break;
            };
            let (ng, _) = self
                .tx_abort_cv
                .1
                .wait_timeout(g, rem.min(Duration::from_millis(50)))
                .unwrap();
            g = ng;
        }
        drop(g);
        self.tx_out.clear_job();
        Ok(())
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.tx_stopped.store(true, Ordering::SeqCst);
        self.tx_abort.store(true, Ordering::SeqCst);
        self.tx_out.clear_job();
        {
            let _g = self.tx_abort_cv.0.lock().unwrap();
            self.tx_abort_cv.1.notify_all();
        }
        if self.tx_active.load(Ordering::SeqCst) {
            self.abort_tx();
        }
        if let Some(h) = self.in_stream_thread.lock().unwrap().take() {
            let _ = h.join();
        }
        if let Some(h) = self.out_stream_thread.lock().unwrap().take() {
            let _ = h.join();
        }
        self.ptt.close();
        if let Some(h) = self.proc_thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }

    /// Transmit a long constant-envelope deep-SNR beacon (`OHFD30`/`OHFD60`/`OHFD120`),
    /// temporarily extending the [`PttWatchdog`] TOT to `duration + 5 s` (max `125 s`) via an
    /// RAII guard so the safety watchdog always remains active and restores automatically.
    /// Returns `true` if this call actually keyed PTT, or `false` if skipped (busy/aborted/held).
    ///
    /// `abort` is the caller's own per-beacon abort request (PR #100 review): it is checked when
    /// this call claims the transmitter, so an operator abort that lands before keying is never
    /// wiped by the claim's reset of the shared `tx_abort` flag. Pair it with
    /// [`Self::abort_long_beacon`] to stop a beacon that is already on air.
    pub fn transmit_long_beacon(&self, usb_audio: &[f64], abort: &AtomicBool) -> bool {
        if usb_audio.is_empty()
            || abort.load(Ordering::SeqCst)
            || self.tx_active.load(Ordering::SeqCst)
            || self.tx_inhibit.load(Ordering::SeqCst)
            || self.tx_stopped.load(Ordering::SeqCst)
            || self.closed.load(Ordering::SeqCst)
        {
            return false;
        }
        let dur_sec = (usb_audio.len() as f64) / (AUDIO_FS_HZ as f64);
        let _guard = self.ptt.with_extended_timeout(dur_sec + 5.0);
        // Use this call's own outcome: the shared `last_tx_*` flags belong to the engine thread.
        let out = self.transmit_burst(usb_audio, Some(abort));
        out.started && out.keyed && !out.aborted
    }

    /// Stop the OHFD beacon currently on air (unkey PTT and wake the playback wait). Does nothing
    /// when the transmitter is idle or owned by an engine frame, and never touches the engine's
    /// `last_tx_*` status. Set the beacon's `abort` flag *before* calling this: together with the
    /// check in `transmit_burst` that guarantees a beacon about to key sees the request.
    ///
    /// Serialized under `tx_lock` against `transmit_burst()`'s ownership claim, keying, and
    /// release so an abort racing with beacon completion can never touch a subsequent L2 frame.
    pub fn abort_long_beacon(&self) {
        let _g = self.tx_lock.lock().unwrap();
        if !self.beacon_owns_tx.load(Ordering::SeqCst) {
            return;
        }
        self.tx_abort.store(true, Ordering::SeqCst);
        {
            let _cv = self.tx_abort_cv.0.lock().unwrap();
            self.tx_abort_cv.1.notify_all();
        }
        let _ = self.ptt.set_ptt(false);
    }

    /// One-shot burst playback shared by the engine's `transmit()` and `transmit_long_beacon()`.
    ///
    /// Returns this call's own outcome. With `beacon_abort = Some(..)` (OHFD beacons running on
    /// their own thread) the shared `last_tx_keyed` / `last_tx_aborted` flags the engine reads
    /// after its own `transmit()` are left untouched, so a beacon can never overwrite an engine
    /// frame's status.
    fn transmit_burst(&self, usb_audio: &[f64], beacon_abort: Option<&AtomicBool>) -> BurstOutcome {
        let publish = beacon_abort.is_none();
        let mut keyed = false;
        let mut aborted;
        {
            let _g = self.tx_lock.lock().unwrap();
            if self
                .tx_active
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                // Refuse overlapping TX rather than clobbering `tx_out` or unkeying an active TX.
                // The refused caller must see "not keyed, aborted" so it retries instead of
                // counting a frame that never went out (another burst owns the shared flags).
                return BurstOutcome { started: false, keyed: false, aborted: true };
            }
            aborted = self.tx_stopped.load(Ordering::SeqCst) || self.tx_out.stream_error.load(Ordering::SeqCst);
            self.tx_abort.store(aborted, Ordering::SeqCst);
            if let Some(req) = beacon_abort {
                // Publish ownership, then re-check the beacon's own abort request (both SeqCst).
                // `abort_long_beacon` sets the request first and checks ownership second, so
                // either it sees this burst and sets `tx_abort`, or this load sees its request.
                self.beacon_owns_tx.store(true, Ordering::SeqCst);
                if req.load(Ordering::SeqCst) {
                    aborted = true;
                    self.tx_abort.store(true, Ordering::SeqCst);
                }
            }
            if publish {
                self.last_tx_aborted.store(aborted, Ordering::SeqCst);
            }
        }
        let wd_before = self.ptt.trip_count();
        let mut ptt_attempted = false;
        if publish {
            self.last_tx_keyed.store(false, Ordering::SeqCst);
        }

        {
            self.detector.lock().unwrap().reset();
            self.channel_busy_flag.store(false, Ordering::Relaxed);
            self.burst_active_flag.store(false, Ordering::Relaxed);
        }

        let gain = self.get_tx_gain();
        let lead_n = (0.10 * (AUDIO_FS_HZ as f64)) as usize;
        let tail_n = (0.25 * (AUDIO_FS_HZ as f64)) as usize;
        let mut out = Vec::with_capacity(lead_n + usb_audio.len() + tail_n);
        out.resize(lead_n, 0.0);
        for &s in usb_audio {
            out.push((s * gain).clamp(-0.99, 0.99));
        }
        out.resize(out.len() + tail_n, 0.0);

        let can_key = {
            let _g = self.tx_lock.lock().unwrap();
            if self.tx_abort.load(Ordering::SeqCst)
                || self.tx_inhibit.load(Ordering::SeqCst)
                || self.closed.load(Ordering::SeqCst)
                || self.tx_stopped.load(Ordering::SeqCst)
            {
                aborted = true;
                if publish {
                    self.last_tx_aborted.store(true, Ordering::SeqCst);
                }
                false
            } else {
                ptt_attempted = true;
                keyed = self.ptt.set_ptt(true).unwrap_or(false);
                if publish {
                    self.last_tx_keyed.store(keyed, Ordering::SeqCst);
                }
                if !keyed {
                    aborted = true;
                    self.tx_abort.store(true, Ordering::SeqCst);
                }
                keyed
            }
        };

        if can_key {
            if self.ptt_lead_ms > 0.0 {
                self.wait_abortable(Duration::from_secs_f64(self.ptt_lead_ms / 1000.0));
            }
            if !self.tx_abort.load(Ordering::SeqCst) {
                if let Some(cb) = self.on_audio_tap.lock().unwrap().clone() {
                    cb(&out, true);
                }
                if let Err(e) = self.play_oneshot_buffer(&out) {
                    eprintln!("[ohf-tx] Output audio error: {e}");
                }
            }
            if !self.tx_abort.load(Ordering::SeqCst) {
                let tail_ms = self.ptt_tail_ms.max(180.0);
                self.wait_abortable(Duration::from_secs_f64(tail_ms / 1000.0));
            }
        }

        if self.tx_abort.load(Ordering::SeqCst) || self.ptt.trip_count() > wd_before {
            aborted = true;
            if publish {
                self.last_tx_aborted.store(true, Ordering::SeqCst);
            }
        }
        if ptt_attempted {
            let _ = self.ptt.set_ptt(false);
            thread::sleep(Duration::from_millis(80));
        }
        {
            self.detector.lock().unwrap().reset();
            self.channel_busy_flag.store(false, Ordering::Relaxed);
            self.burst_active_flag.store(false, Ordering::Relaxed);
        }
        {
            let _g = self.tx_lock.lock().unwrap();
            self.beacon_owns_tx.store(false, Ordering::SeqCst);
            self.tx_active.store(false, Ordering::SeqCst);
        }
        BurstOutcome { started: true, keyed, aborted }
    }

}

/// Per-call result of [`SoundcardRigBackend::transmit_burst`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BurstOutcome {
    /// `false` when refused because another burst already owned the transmitter.
    started: bool,
    keyed: bool,
    aborted: bool,
}

impl Drop for SoundcardRigBackend {
    fn drop(&mut self) {
        self.close();
    }
}

impl L2RigBackend for SoundcardRigBackend {
    fn rx_turnaround_guard(&self) -> Duration {
        // Peer rigs hold PTT + RX-mute for 250 ms tail_n + 180 ms ptt_tail + 80 ms post-PTT
        // (~510 ms + OS buffer drain). Waiting 380 ms from burst-end (+ 120 ms ptt_lead +
        // 100 ms lead_n = 600 ms total, overlapping with LDPC encode) ensures reply preambles
        // never clip into the peer's unkeying window.
        Duration::from_millis(380)
    }

    fn post_sack_yield(&self) -> Duration {
        // After SACKing a non-FIN DATA_BURST or sending a HARQ NACK, yield briefly so the peer's
        // next burst starts cleanly and engages BUSY LBT rather than colliding head-on with our
        // own queued chat/data.
        Duration::from_millis(1800)
    }

    fn transmit(&self, _baseband_iq: &[Complex64], usb_audio: &[f64]) {
        let out = self.transmit_burst(usb_audio, None);
        if !out.started {
            // Refused because an OHFD beacon (or another burst) owns the transmitter: report this
            // call as not keyed / aborted so `account_tx` retries rather than counting a lost frame.
            self.last_tx_keyed.store(false, Ordering::SeqCst);
            self.last_tx_aborted.store(true, Ordering::SeqCst);
        }
    }

    fn transmit_continuous(&self, loop_audio: &[f64], max_sec: f64) -> ContinuousTxResult {
        if loop_audio.is_empty() {
            return ContinuousTxResult {
                keyed: false,
                aborted: true,
                elapsed_sec: 0.0,
                timed_out: false,
            };
        }
        let limit = max_sec.min(self.get_tx_timeout_sec()).max(0.2);
        {
            let _g = self.tx_lock.lock().unwrap();
            self.tx_active.store(true, Ordering::SeqCst);
            if self.tx_stopped.load(Ordering::SeqCst) {
                self.tx_abort.store(true, Ordering::SeqCst);
                self.last_tx_aborted.store(true, Ordering::SeqCst);
            } else {
                self.tx_abort.store(false, Ordering::SeqCst);
                self.last_tx_aborted.store(false, Ordering::SeqCst);
            }
        }
        let wd_before = self.ptt.trip_count();
        self.last_tx_keyed.store(false, Ordering::SeqCst);
        self.detector.lock().unwrap().reset();

        let ptt_attempted = {
            let _g = self.tx_lock.lock().unwrap();
            if self.tx_abort.load(Ordering::SeqCst)
                || self.tx_inhibit.load(Ordering::SeqCst)
                || self.closed.load(Ordering::SeqCst)
                || self.tx_stopped.load(Ordering::SeqCst)
            {
                self.last_tx_aborted.store(true, Ordering::SeqCst);
                false
            } else {
                let keyed = self.ptt.set_ptt(true).unwrap_or(false);
                self.last_tx_keyed.store(keyed, Ordering::SeqCst);
                if !keyed {
                    self.tx_abort.store(true, Ordering::SeqCst);
                    self.last_tx_aborted.store(true, Ordering::SeqCst);
                }
                keyed
            }
        };

        if !ptt_attempted {
            self.tx_active.store(false, Ordering::SeqCst);
            return ContinuousTxResult {
                keyed: false,
                aborted: true,
                elapsed_sec: 0.0,
                timed_out: false,
            };
        }

        let t0 = Instant::now();
        let mut timed_out = false;
        if self.ptt_lead_ms > 0.0 {
            self.wait_abortable(Duration::from_secs_f64(self.ptt_lead_ms / 1000.0));
        }

        if !self.tx_abort.load(Ordering::SeqCst) {
            if let Err(e) = self.wait_for_output_stream_ready() {
                eprintln!("[ohf-tx] Continuous output audio error: {e}");
            } else {
                let out_sr = self.tx_out.sample_rate();
                let base = Arc::new(SincResampler::resample_buffer(
                    loop_audio,
                    AUDIO_FS_HZ,
                    out_sr,
                ));
                let lead_left = (0.04 * (out_sr as f64)) as usize;
                let deadline = t0 + Duration::from_secs_f64(limit);
                let timed_out_flag = Arc::new(AtomicBool::new(false));
                self.tx_out.start_continuous(
                    base,
                    lead_left,
                    self.get_tx_gain(),
                    deadline,
                    Arc::clone(&timed_out_flag),
                );

                let mut g = self.tx_abort_cv.0.lock().unwrap();
                while !self.tx_abort.load(Ordering::SeqCst)
                    && !self.closed.load(Ordering::SeqCst)
                    && !timed_out_flag.load(Ordering::SeqCst)
                {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        timed_out_flag.store(true, Ordering::SeqCst);
                        break;
                    };
                    let (ng, _) = self
                        .tx_abort_cv
                        .1
                        .wait_timeout(g, rem.min(Duration::from_millis(50)))
                        .unwrap();
                    g = ng;
                }
                drop(g);
                self.tx_out.clear_job();
                timed_out = timed_out_flag.load(Ordering::SeqCst);
            }
        }

        let aborted = self.tx_abort.load(Ordering::SeqCst) || self.ptt.trip_count() > wd_before;
        if aborted {
            self.last_tx_aborted.store(true, Ordering::SeqCst);
        }
        let _ = self.ptt.set_ptt(false);
        thread::sleep(Duration::from_millis(80));
        self.detector.lock().unwrap().reset();
        self.channel_busy_flag.store(false, Ordering::Relaxed);
        self.burst_active_flag.store(false, Ordering::Relaxed);
        self.tx_active.store(false, Ordering::SeqCst);

        ContinuousTxResult {
            keyed: true,
            aborted,
            elapsed_sec: ((t0.elapsed().as_secs_f64() * 1000.0).round()) / 1000.0,
            timed_out,
        }
    }

    fn receive(&self, timeout: Duration) -> Option<RxBurstPacket> {
        self.rx_q.pop_timeout(timeout)
    }

    fn is_channel_busy(&self) -> bool {
        self.channel_busy_flag.load(Ordering::Relaxed)
    }

    fn is_burst_active(&self) -> bool {
        self.burst_active_flag.load(Ordering::Relaxed)
    }

    fn is_burst_active_near(&self, carrier_hz: f64, narrow: bool) -> bool {
        if !self.burst_active_flag.load(Ordering::Relaxed) {
            return false;
        }
        let spans = self.burst_spans.lock().unwrap();
        // Flag set but no span published yet: unknown position, so treat it as overlapping.
        spans.is_empty()
            || spans
                .iter()
                .any(|&(hz, n)| burst_overlaps_session(hz, n, carrier_hz, narrow))
    }

    fn is_tx_active(&self) -> bool {
        self.tx_active.load(Ordering::SeqCst)
    }

    fn was_tx_aborted(&self) -> bool {
        self.last_tx_aborted.load(Ordering::SeqCst)
    }

    fn was_tx_keyed(&self) -> bool {
        self.last_tx_keyed.load(Ordering::SeqCst)
    }

    fn abort_tx(&self) {
        self.last_tx_aborted.store(true, Ordering::SeqCst);
        self.tx_abort.store(true, Ordering::SeqCst);
        {
            let _g = self.tx_abort_cv.0.lock().unwrap();
            self.tx_abort_cv.1.notify_all();
        }
        let _ = self.ptt.set_ptt(false);
    }

    fn stop_tx(&self) {
        self.tx_stopped.store(true, Ordering::SeqCst);
        self.abort_tx();
    }

    fn clear_tx_stop(&self) {
        self.tx_stopped.store(false, Ordering::SeqCst);
        self.last_tx_aborted.store(false, Ordering::SeqCst);
        self.tx_abort.store(false, Ordering::SeqCst);
    }

    fn set_tx_inhibit(&self, enabled: bool) {
        self.tx_inhibit.store(enabled, Ordering::SeqCst);
        if enabled {
            self.tx_abort.store(true, Ordering::SeqCst);
            let _g = self.tx_abort_cv.0.lock().unwrap();
            self.tx_abort_cv.1.notify_all();
        }
    }

    fn notify_peer_frame_decoded(&self) {
        let mut d = self.detector.lock().unwrap();
        d.clear_busy_hang();
        self.channel_busy_flag.store(false, Ordering::Relaxed);
    }

    fn get_dial_freq_hz(&self) -> Option<f64> {
        let cat_f = self.cat.refresh(self.tx_active.load(Ordering::Relaxed));
        cat_f.or_else(|| *self.manual_freq_hz.lock().unwrap())
    }

    fn cached_dial_freq_hz(&self) -> Option<f64> {
        self.cat
            .cached_freq_hz()
            .or_else(|| *self.manual_freq_hz.lock().unwrap())
    }

    fn set_manual_freq_hz(&self, freq_hz: Option<f64>) {
        let valid = freq_hz.filter(|&f| f.is_finite() && f > 0.0);
        *self.manual_freq_hz.lock().unwrap() = valid;
    }

    fn set_dial_freq_hz(&self, freq_hz: f64) -> (bool, String) {
        if !freq_hz.is_finite() || !(100_000.0..=1_500_000_000.0).contains(&freq_hz) {
            return (
                false,
                format!("Frequency {freq_hz} Hz is outside valid 0.1-1500 MHz range"),
            );
        }
        if self.tx_active.load(Ordering::SeqCst) {
            return (false, "Cannot QSY while transmitting".to_owned());
        }
        if self.ptt.supports_cat() {
            if self.cat.set_freq(freq_hz, false) {
                return (true, "cat".to_owned());
            }
            return (
                false,
                "CAT QSY failed (check transceiver CAT connection)".to_owned(),
            );
        }
        *self.manual_freq_hz.lock().unwrap() = Some(freq_hz);
        (true, "manual".to_owned())
    }

    fn has_live_cat_freq(&self) -> bool {
        self.cat.refresh(self.tx_active.load(Ordering::Relaxed)).is_some()
    }

    fn get_tx_gain(&self) -> f64 {
        f64::from_bits(self.tx_gain_bits.load(Ordering::Relaxed))
    }

    fn set_tx_gain(&self, gain: f64) -> f64 {
        if !gain.is_finite() {
            return self.get_tx_gain();
        }
        let clamped = gain.clamp(0.05, 5.0);
        self.tx_gain_bits.store(clamped.to_bits(), Ordering::Relaxed);
        clamped
    }

    fn get_tx_timeout_sec(&self) -> f64 {
        self.ptt.max_tx_sec()
    }

    fn reset_busy_baseline(&self, band: Option<&str>) {
        let mut d = self.detector.lock().unwrap();
        let b = band.unwrap_or(UNKNOWN_BAND);
        d.busy_detector.request_band_context(Some(b), false);
        d.busy_detector.request_adaptive_reset();
    }

    fn request_busy_band_context(&self, band: &str, initial: bool) {
        let mut d = self.detector.lock().unwrap();
        d.busy_detector.request_band_context(Some(band), initial);
    }

    fn request_busy_sensitivity(
        &self,
        offset_db: f64,
        votes_needed: usize,
        votes_window: usize,
    ) -> bool {
        let mut d = self.detector.lock().unwrap();
        d.busy_detector
            .request_sensitivity(offset_db, votes_needed, votes_window);
        true
    }

    fn get_narrow_slots_hz(&self) -> Vec<f32> {
        self.narrow_slots_hz.lock().unwrap().clone()
    }

    fn set_narrow_slots_hz(&self, slots_hz: &[f64]) -> Option<Vec<f32>> {
        Some(apply_narrow_slots(
            &self.detector,
            &self.narrow_slots_hz,
            &self.burst_active_flag,
            slots_hz,
        ))
    }

    fn set_busy_exclude_band_hz(&self, band_hz: Option<(f64, f64)>) {
        let mut d = self.detector.lock().unwrap();
        d.busy_detector.set_exclude_band_hz(band_hz);
    }

    fn cat_status(&self) -> CatStatusSnapshot {
        self.cat.status()
    }

    fn rx_health(&self) -> RxHealthSnapshot {
        let mut snap = self.rx_health.snapshot();
        snap.rx_queue_depth = self.raw_rx_depth.load(Ordering::Relaxed) as u32;
        snap
    }

    fn busy_levels(&self) -> BusyLevelsSnapshot {
        let d = self.detector.lock().unwrap();
        d.busy_detector.busy_levels_snapshot()
    }

    fn take_busy_period_stats(&self) -> Option<JsonValue> {
        let mut d = self.detector.lock().unwrap();
        Some(d.busy_detector.take_period_stats())
    }

    fn test_ptt(&self, duration_ms: u16) -> bool {
        if self.tx_active.load(Ordering::SeqCst)
            || self.tx_inhibit.load(Ordering::SeqCst)
            || self.closed.load(Ordering::SeqCst)
            || self.tx_stopped.load(Ordering::SeqCst)
        {
            return false;
        }
        let dur = Duration::from_millis((duration_ms as u64).clamp(100, 1000));
        self.tx_abort.store(false, Ordering::SeqCst);
        self.tx_active.store(true, Ordering::SeqCst);
        let keyed = {
            let _g = self.tx_lock.lock().unwrap();
            if self.tx_abort.load(Ordering::SeqCst)
                || self.tx_inhibit.load(Ordering::SeqCst)
                || self.closed.load(Ordering::SeqCst)
                || self.tx_stopped.load(Ordering::SeqCst)
            {
                false
            } else {
                self.ptt.set_ptt(true).unwrap_or(false)
            }
        };
        if keyed {
            self.wait_abortable(dur);
        }
        let _ = self.ptt.set_ptt(false);
        self.tx_active.store(false, Ordering::SeqCst);
        keyed && !self.tx_abort.load(Ordering::SeqCst)
    }

    fn probe_rx_level(&self, duration: Duration) -> Option<(f64, f64)> {
        thread::sleep(duration.max(Duration::from_millis(150)));
        let lv = self.levels.lock().unwrap();
        if lv.0.is_empty() {
            return Some((0.0, 0.0));
        }
        let pk = lv
            .0
            .iter()
            .copied()
            .fold(0.0_f64, |acc, v| acc.max(v));
        let rm = lv.1.iter().sum::<f64>() / (lv.1.len() as f64);
        Some((pk, rm))
    }

    fn probe_rx_audio(&self, duration: Duration) -> Option<ohf_l2::RxAudioProbe> {
        {
            let mut buf = self.clip_probe_buf.lock().unwrap();
            buf.clear();
        }
        self.clip_probe_active.store(true, Ordering::SeqCst);
        let level = self.probe_rx_level(duration);
        self.clip_probe_active.store(false, Ordering::SeqCst);
        let samples = {
            let mut buf = self.clip_probe_buf.lock().unwrap();
            std::mem::take(&mut *buf)
        };
        let (peak, rms) = level?;
        let rail_clip = if samples.len() >= 256 {
            Some(crate::rail_clip::detect_upstream_rail_clipping(&samples))
        } else {
            None
        };
        Some(ohf_l2::RxAudioProbe {
            peak,
            rms,
            rail_clip,
        })
    }
}

/// Rebuild the slot detectors and update the reported slot list as one step: the copy is written while
/// the detector lock is still held, so concurrent `SET_NARROW_SLOTS` requests can never leave status
/// reporting different slots from the ones the detector is running.
fn apply_narrow_slots(
    detector: &Mutex<MultiSlotBurstDetector>,
    reported: &Mutex<Vec<f32>>,
    burst_active_flag: &AtomicBool,
    slots_hz: &[f64],
) -> Vec<f32> {
    let mut d = detector.lock().unwrap();
    let applied: Vec<f32> = d.set_narrow_slots(slots_hz).into_iter().map(|f| f as f32).collect();
    burst_active_flag.store(d.is_burst_active(), Ordering::Relaxed);
    *reported.lock().unwrap() = applied.clone();
    applied
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    #[test]
    fn supported_output_survives_failed_default_query() {
        let range = cpal::SupportedStreamConfigRange::new(
            2, SampleRate(44100), SampleRate(48000),
            cpal::SupportedBufferSize::Unknown, SampleFormat::F32,
        );
        let (cfg, fmt) = select_stream_config(
            Err(cpal::DefaultStreamConfigError::StreamTypeNotSupported), Ok(vec![range]),
        ).unwrap();
        assert_eq!(cfg.sample_rate.0, 48000);
        assert_eq!(cfg.channels, 2);
        assert_eq!(fmt, SampleFormat::F32);
    }

    #[test]
    fn absent_direction_is_not_invented() {
        assert!(select_stream_config(
            Err(cpal::DefaultStreamConfigError::StreamTypeNotSupported), Ok(vec![]),
        ).is_err());
    }

    #[test]
    fn default_configuration_is_fallback_when_ranges_fail() {
        let default = cpal::SupportedStreamConfig::new(
            1, SampleRate(44100), cpal::SupportedBufferSize::Unknown, SampleFormat::I16,
        );
        let (cfg, fmt) = select_stream_config(
            Ok(default), Err(cpal::SupportedStreamConfigsError::InvalidArgument),
        ).unwrap();
        assert_eq!(cfg.sample_rate.0, 44100);
        assert_eq!(fmt, SampleFormat::I16);
    }

    /// Opens a backend on ALSA's `null` PCM (real-time sink, no hardware); `None` when unavailable.
    fn open_null_backend() -> Option<SoundcardRigBackend> {
        open_null_backend_with_lead(0.0)
    }

    /// As [`open_null_backend`], with a PTT lead time. The `null` sink drains faster than real
    /// time, so tests that need a burst to stay "on air" use the (abortable) lead wait instead.
    fn open_null_backend_with_lead(ptt_lead_ms: f64) -> Option<SoundcardRigBackend> {
        let cfg = SoundcardConfig {
            input_device: Some("alsa-pcm:null".into()),
            output_device: Some("alsa-pcm:null".into()),
            ptt_lead_ms,
            ptt_tail_ms: 0.0,
            ..Default::default()
        };
        match SoundcardRigBackend::open(cfg) {
            Ok(b) => Some(b),
            Err(e) => {
                eprintln!("skipping: ALSA null device unavailable ({e})");
                None
            }
        }
    }

    /// Deep-SNR review: an engine `transmit()` refused because an OHFD beacon owns the
    /// transmitter must report "not keyed, aborted" so `account_tx` retries it, and must not
    /// change the beacon's own outcome.
    #[test]
    fn refused_engine_tx_during_ohfd_beacon_reports_aborted_and_beacon_keeps_status() {
        let Some(be) = open_null_backend() else { return };
        let be = Arc::new(be);
        // Previous engine TX left "keyed, not aborted" behind.
        be.last_tx_keyed.store(true, Ordering::SeqCst);
        be.last_tx_aborted.store(false, Ordering::SeqCst);

        let tone = sine_wave(AUDIO_FS_HZ, 1000.0, AUDIO_FS_HZ as usize * 2);
        let b2 = Arc::clone(&be);
        let beacon = thread::spawn(move || b2.transmit_long_beacon(&tone, &AtomicBool::new(false)));
        let t0 = Instant::now();
        while !be.tx_active.load(Ordering::SeqCst) {
            assert!(t0.elapsed() < Duration::from_secs(3), "beacon never started");
            thread::sleep(Duration::from_millis(5));
        }

        L2RigBackend::transmit(&*be, &[], &[0.1; 4800]);
        assert!(!be.was_tx_keyed(), "refused engine TX must not report the beacon's keyed state");
        assert!(be.was_tx_aborted(), "refused engine TX must report aborted so it is retried");

        assert!(beacon.join().unwrap(), "beacon completed and must report itself as sent");
        assert!(be.was_tx_aborted(), "beacon must not overwrite the engine's refused-TX status");

        // A beacon on its own must leave the engine's last frame status exactly as it was.
        let tone = sine_wave(AUDIO_FS_HZ, 1000.0, AUDIO_FS_HZ as usize);
        assert!(be.transmit_long_beacon(&tone, &AtomicBool::new(false)));
        assert!(
            !be.was_tx_keyed() && be.was_tx_aborted(),
            "beacon must not publish its keyed/aborted state into the engine's flags"
        );
    }

    /// PR #100 review: an OHFD abort requested before the beacon claims the transmitter must not
    /// be wiped by the claim (beacon never keys), an abort on air must stop the beacon early, and
    /// `abort_long_beacon` must never abort an engine frame that owns the transmitter.
    #[test]
    fn ohfd_abort_is_scoped_to_the_beacon_and_never_lost_before_keying_pr100() {
        // 2 s PTT lead: a keyed burst sits in an abortable wait, i.e. "on air", for 2 s.
        let Some(be) = open_null_backend_with_lead(2_000.0) else { return };
        let be = Arc::new(be);
        let tone = sine_wave(AUDIO_FS_HZ, 1000.0, AUDIO_FS_HZ as usize / 10);

        // (1) Abort requested before keying: the beacon must not key.
        let pre = AtomicBool::new(true);
        assert!(!be.transmit_long_beacon(&tone, &pre), "pre-aborted beacon must not report sent");
        // Same request arriving after the early check but before the claim: exercise the claim's
        // own re-check directly.
        let t0 = Instant::now();
        let out = be.transmit_burst(&tone, Some(&pre));
        assert!(out.started && !out.keyed && out.aborted, "claim must honour the beacon's abort: {out:?}");
        assert!(t0.elapsed() < Duration::from_secs(1), "an aborted claim must not sit in the lead wait");
        assert!(!be.beacon_owns_tx.load(Ordering::SeqCst));

        // (2) Abort while the beacon is keyed stops it well before its 2 s lead even ends.
        let flag = Arc::new(AtomicBool::new(false));
        let (b2, f2, t2) = (Arc::clone(&be), Arc::clone(&flag), tone.clone());
        let t0 = Instant::now();
        let beacon = thread::spawn(move || b2.transmit_long_beacon(&t2, &f2));
        while !be.beacon_owns_tx.load(Ordering::SeqCst) {
            assert!(t0.elapsed() < Duration::from_secs(3), "beacon never started");
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(100));
        flag.store(true, Ordering::SeqCst);
        be.abort_long_beacon();
        assert!(!beacon.join().unwrap(), "aborted beacon must not report sent");
        assert!(t0.elapsed() < Duration::from_millis(1_500), "abort must cut the beacon short");
        assert!(!be.beacon_owns_tx.load(Ordering::SeqCst));

        // (3) An engine frame owning the transmitter is untouched by an OHFD abort.
        let (b3, frame) = (Arc::clone(&be), tone.clone());
        let t0 = Instant::now();
        let engine_tx = thread::spawn(move || L2RigBackend::transmit(&*b3, &[], &frame));
        while !be.tx_active.load(Ordering::SeqCst) {
            assert!(t0.elapsed() < Duration::from_secs(3), "engine frame never started");
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(100));
        be.abort_long_beacon();
        engine_tx.join().unwrap();
        assert!(t0.elapsed() >= Duration::from_millis(1_900), "engine frame must run its full lead");
        assert!(
            be.was_tx_keyed() && !be.was_tx_aborted(),
            "OHFD abort must not abort an engine frame"
        );
    }

    #[test]
    fn apply_narrow_slots_updates_reported_list_under_detector_lock_issue_69() {
        let detector = Arc::new(Mutex::new(MultiSlotBurstDetector::new(
            AUDIO_FS_HZ as f64,
            USB_CARRIER_HZ as f64,
            &[],
            true,
            0.25,
            None,
        )));
        let reported = Arc::new(Mutex::new(Vec::<f32>::new()));
        let flag = Arc::new(AtomicBool::new(false));

        // Hold the reported list so the update must wait for it: it must still hold the detector
        // lock while it waits, so no other request can rebuild the detector in between.
        let held = reported.lock().unwrap();
        let (d2, r2, f2) = (Arc::clone(&detector), Arc::clone(&reported), Arc::clone(&flag));
        let h = thread::spawn(move || apply_narrow_slots(&d2, &r2, &f2, &[600.0, 1150.0]));
        thread::sleep(Duration::from_millis(300));
        assert!(
            detector.try_lock().is_err(),
            "detector lock must be held until the reported slot list is written"
        );
        drop(held);
        assert_eq!(h.join().unwrap(), vec![600.0, 1150.0]);
        assert_eq!(*reported.lock().unwrap(), vec![600.0, 1150.0]);
        assert_eq!(detector.lock().unwrap().narrow_slots_hz, vec![600.0, 1150.0]);
    }

    fn sine_wave(fs: u32, freq_hz: f64, n_samples: usize) -> Vec<f64> {
        (0..n_samples)
            .map(|i| (TAU * freq_hz * (i as f64) / (fs as f64)).sin())
            .collect()
    }

    fn measure_tone_hz(samples: &[f64], fs: u32) -> f64 {
        // Rising zero-crossing count over interior steady-state region
        let skip = samples.len() / 5;
        let slice = &samples[skip..samples.len() - skip];
        let mut crossings = Vec::new();
        for i in 1..slice.len() {
            if slice[i - 1] <= 0.0 && slice[i] > 0.0 {
                let frac = -slice[i - 1] / (slice[i] - slice[i - 1]);
                crossings.push((i - 1) as f64 + frac);
            }
        }
        assert!(crossings.len() >= 10, "too few zero crossings: {}", crossings.len());
        let span = crossings.last().unwrap() - crossings.first().unwrap();
        let cycles = (crossings.len() - 1) as f64;
        (cycles / span) * (fs as f64)
    }

    fn steady_rms(samples: &[f64]) -> f64 {
        let skip = samples.len() / 5;
        let slice = &samples[skip..samples.len() - skip];
        let mean_sq = slice.iter().map(|&x| x * x).sum::<f64>() / (slice.len() as f64);
        mean_sq.sqrt()
    }

    #[test]
    fn sinc_resampler_identity_empty_upsample_downsample_and_streaming() {
        // 1. Identity (48k -> 48k) returns exact input
        let mut id = SincResampler::new(48_000, 48_000);
        let inp = vec![0.1, -0.25, 0.5, -0.75];
        assert_eq!(id.process(&inp), inp);
        assert!(id.process(&[]).is_empty());

        // 2. Upsample 44.1 kHz -> 48 kHz preserves 1 kHz sine tone frequency and RMS
        let tone_44k = sine_wave(44_100, 1000.0, 4410); // 100 ms
        let mut up = SincResampler::new(44_100, 48_000);
        assert!(up.process(&[]).is_empty());
        let out_up = up.process(&tone_44k);
        assert!(
            (out_up.len() as isize - 4800).abs() < 40,
            "unexpected upsampled length: {}",
            out_up.len()
        );
        let freq_up = measure_tone_hz(&out_up, 48_000);
        assert!(
            (freq_up - 1000.0).abs() < 2.0,
            "upsampled tone freq {freq_up:.2} Hz != 1000 Hz"
        );
        let rms_up = steady_rms(&out_up);
        assert!(
            (rms_up - std::f64::consts::FRAC_1_SQRT_2).abs() < 0.02,
            "upsampled RMS {rms_up:.4} drifted from 1/sqrt(2)"
        );

        // 3. Streaming chunk-by-chunk matches single-shot bit-for-bit
        let mut up_stream = SincResampler::new(44_100, 48_000);
        let mut out_stream = Vec::new();
        for chunk in tone_44k.chunks(257) {
            out_stream.extend(up_stream.process(chunk));
        }
        assert_eq!(out_stream.len(), out_up.len());
        let max_diff = out_stream
            .iter()
            .zip(&out_up)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f64, f64::max);
        assert!(max_diff < 1e-12, "streaming diverged from single-shot by {max_diff}");

        // 4. Downsample 96 kHz -> 48 kHz preserves 1.5 kHz sine tone frequency and RMS
        let tone_96k = sine_wave(96_000, 1500.0, 9600); // 100 ms
        let mut down = SincResampler::new(96_000, 48_000);
        let out_down = down.process(&tone_96k);
        assert!(
            (out_down.len() as isize - 4800).abs() < 40,
            "unexpected downsampled length: {}",
            out_down.len()
        );
        let freq_down = measure_tone_hz(&out_down, 48_000);
        assert!(
            (freq_down - 1500.0).abs() < 2.0,
            "downsampled tone freq {freq_down:.2} Hz != 1500 Hz"
        );
        let rms_down = steady_rms(&out_down);
        assert!(
            (rms_down - std::f64::consts::FRAC_1_SQRT_2).abs() < 0.02,
            "downsampled RMS {rms_down:.4} drifted from 1/sqrt(2)"
        );
    }

    fn make_tx_out(gain: f64) -> TxOutputShared {
        TxOutputShared::new(
            Arc::new(AtomicU64::new(gain.to_bits())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new((Mutex::new(()), Condvar::new())),
            Arc::new(Mutex::new(None)),
        )
    }

    #[test]
    fn persistent_tx_outputs_exact_silence_while_idle_across_all_sample_formats() {
        let tx = make_tx_out(0.5);
        let mut mono = Vec::new();
        let mut tap = Vec::new();

        let mut f32_buf = vec![0.42_f32; 16];
        tx.fill_f32(&mut f32_buf, 2, &mut mono, &mut tap);
        assert!(f32_buf.iter().all(|&s| s == 0.0));

        let mut i16_buf = vec![1234_i16; 16];
        tx.fill_i16(&mut i16_buf, 2, &mut mono, &mut tap);
        assert!(i16_buf.iter().all(|&s| s == 0));

        let mut u16_buf = vec![99_u16; 16];
        tx.fill_u16(&mut u16_buf, 2, &mut mono, &mut tap);
        assert!(u16_buf.iter().all(|&s| s == 32768));
    }

    #[test]
    fn persistent_tx_oneshot_streams_burst_signals_done_and_returns_to_silence() {
        let tx = make_tx_out(0.5);
        let done = Arc::new(AtomicBool::new(false));
        let burst = Arc::new(vec![0.1_f32, 0.2, 0.3, 0.4, 0.5]);
        tx.start_oneshot(burst, Arc::clone(&done));

        let mut mono = Vec::new();
        let mut tap = Vec::new();

        // First callback reads 3 stereo frames -> [0.1, 0.1, 0.2, 0.2, 0.3, 0.3]
        let mut buf = vec![-1.0_f32; 6];
        tx.fill_f32(&mut buf, 2, &mut mono, &mut tap);
        assert_eq!(buf, vec![0.1, 0.1, 0.2, 0.2, 0.3, 0.3]);
        assert!(!done.load(Ordering::SeqCst));

        // Second callback finishes remaining 2 frames and pads trailing frame with exact 0.0.
        let mut buf2 = vec![-1.0_f32; 6];
        tx.fill_f32(&mut buf2, 2, &mut mono, &mut tap);
        assert_eq!(buf2, vec![0.4, 0.4, 0.5, 0.5, 0.0, 0.0]);
        assert!(done.load(Ordering::SeqCst));
        assert!(!tx.active.load(Ordering::Acquire));

        // Subsequent idle callbacks remain exact silence.
        let mut idle = vec![9.0_f32; 4];
        tx.fill_f32(&mut idle, 1, &mut mono, &mut tap);
        assert_eq!(idle, vec![0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn persistent_tx_abort_immediately_mutes_to_exact_silence() {
        let tx = make_tx_out(0.5);
        let done = Arc::new(AtomicBool::new(false));
        tx.start_oneshot(Arc::new(vec![0.8_f32; 100]), Arc::clone(&done));

        let mut mono = Vec::new();
        let mut tap = Vec::new();
        let mut first = vec![0.0_f32; 4];
        tx.fill_f32(&mut first, 1, &mut mono, &mut tap);
        assert_eq!(first, vec![0.8; 4]);

        tx.tx_abort.store(true, Ordering::SeqCst);
        let mut after_abort = vec![0.5_f32; 4];
        tx.fill_f32(&mut after_abort, 1, &mut mono, &mut tap);
        assert_eq!(after_abort, vec![0.0; 4]);
        assert!(done.load(Ordering::SeqCst));
        assert!(!tx.active.load(Ordering::Acquire));
    }

    #[test]
    fn persistent_tx_continuous_ramps_gain_calls_tap_and_expires_cleanly() {
        let tx = make_tx_out(0.25);
        let tapped: Arc<Mutex<Vec<f64>>> = Arc::new(Mutex::new(Vec::new()));
        let tap_c = Arc::clone(&tapped);
        *tx.on_audio_tap.lock().unwrap() = Some(Arc::new(move |s: &[f64], is_tx: bool| {
            assert!(is_tx);
            tap_c.lock().unwrap().extend_from_slice(s);
        }));

        let timed_out = Arc::new(AtomicBool::new(false));
        let base = Arc::new(vec![1.0_f64; 4]);
        tx.start_continuous(
            base,
            2, // 2 lead-zero frames
            0.25,
            Instant::now() + Duration::from_secs(5),
            Arc::clone(&timed_out),
        );

        // Ramp gain to 0.75 before first callback; first 2 frames are lead zeros, next 3 ramp 0.25 -> 0.50 -> 0.75.
        tx.tx_gain_bits.store(0.75_f64.to_bits(), Ordering::Relaxed);
        let mut mono = Vec::new();
        let mut tap = Vec::new();
        let mut out = vec![0.0_f32; 5];
        tx.fill_f32(&mut out, 1, &mut mono, &mut tap);
        assert_eq!(out[0], 0.0);
        assert_eq!(out[1], 0.0);
        assert!((out[2] - 0.25).abs() < 1e-6);
        assert!((out[3] - 0.50).abs() < 1e-6);
        assert!((out[4] - 0.75).abs() < 1e-6);
        assert_eq!(tapped.lock().unwrap().len(), 5);
        assert!(!timed_out.load(Ordering::SeqCst));

        // Expired continuous job stops cleanly and writes exact zeros.
        let timed_out2 = Arc::new(AtomicBool::new(false));
        tx.start_continuous(
            Arc::new(vec![1.0_f64; 4]),
            0,
            0.5,
            Instant::now() - Duration::from_millis(1),
            Arc::clone(&timed_out2),
        );
        let mut expired = vec![0.5_f32; 4];
        tx.fill_f32(&mut expired, 1, &mut mono, &mut tap);
        assert_eq!(expired, vec![0.0; 4]);
        assert!(timed_out2.load(Ordering::SeqCst));
        assert!(!tx.active.load(Ordering::Acquire));
    }

    #[test]
    fn sinc_resampler_polyphase_matches_dynamic_reference() {
        for &(fs_in, fs_out) in &[
            (44_100u32, 48_000u32),
            (48_000u32, 44_100u32),
            (96_000u32, 48_000u32),
        ] {
            let mut fast = SincResampler::new(fs_in, fs_out);
            assert!(fast.polyphase_taps.is_some());
            let mut dynamic = SincResampler::new(fs_in, fs_out);
            dynamic.polyphase_taps = None;

            let input: Vec<f64> = (0..4096)
                .map(|i| (0.17 * (i as f64)).sin() + 0.4 * (0.63 * (i as f64)).cos())
                .collect();
            let mut out_fast = Vec::new();
            let mut out_dyn = Vec::new();
            for chunk in input.chunks(513) {
                out_fast.extend_from_slice(&fast.process(chunk));
                out_dyn.extend_from_slice(&dynamic.process(chunk));
            }
            assert_eq!(out_fast.len(), out_dyn.len());
            assert!(out_fast.len() > 1800);
            for (i, (&a, &b)) in out_fast.iter().zip(out_dyn.iter()).enumerate() {
                assert!(
                    (a - b).abs() < 1e-13,
                    "{fs_in}->{fs_out} sample {i} mismatch: fast={a} dyn={b}"
                );
            }
        }
        // Prime ratio exceeding n_phases=512 falls back cleanly to dynamic evaluation.
        let mut prime = SincResampler::new(44_101, 48_000);
        assert!(prime.polyphase_taps.is_none());
        let out_p = prime.process(&vec![0.25_f64; 512]);
        assert!(out_p.len() > 400);
    }
}
