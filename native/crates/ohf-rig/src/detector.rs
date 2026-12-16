//! Continuous sliding-window ZC preamble RX burst segmenter (single-carrier and multi-slot 500 Hz).
//!
//! Direct Rust port of `StreamingBurstDetector` and `MultiSlotBurstDetector` from
//! `modem/open_hf_l2/rig_io.py`, driven by `ohf_phy` preamble acquisition + early header decode
//! so bursts are framed to their exact symbol length with zero mid-burst cutoff or hang latency.

use std::f64::consts::PI;

use num_complex::Complex64;
use ohf_l2::{BusySensitivitySettings, RxBurstPacket};
use ohf_phy::equalizer::equalize_and_decode_blocks;
use ohf_phy::filters::{fast_matched_filter_bb, usb_audio_to_baseband};
use ohf_phy::{
    acquire_preamble, bits_to_bytes, mode_geom, refine_earliest_path_from_uws,
    sample_symbols_fractional, track_fine_cfo_and_sro_from_uws, unpack_header, CodeRate,
    ConstellationId, DecodeMode,
};
use ohf_proto::{AUDIO_FS_HZ, BASEBAND_FS_HZ, USB_CARRIER_HZ};

use crate::busy::{BusyDetectorConfig, ChannelBusyDetector};

const NARROW_MAX_CADENCE_SEC: f64 = 0.75;
const RRC_SPAN_SYM: usize = 24;
const ZC_ROOT: usize = 5;
const LDPC_MAX_ITER: usize = 25;

/// Internal burst packet emitted by [`StreamingBurstDetector`] / [`MultiSlotBurstDetector`]
/// carrying the `header_precheck_ok` flag used for multi-slot crosstalk filtering.
#[derive(Debug, Clone)]
pub struct DetectedBurst {
    pub packet: RxBurstPacket,
    pub header_precheck_ok: bool,
}

#[derive(Debug, Clone)]
pub struct StreamingDetectorConfig {
    pub fs_audio: f64,
    pub carrier_hz: f64,
    pub max_cfo_hz: f64,
    pub scan_interval_sec: f64,
    pub check_narrow_every: usize,
    pub enable_wide: bool,
    pub enable_narrow: bool,
    pub enable_busy_detector: bool,
    pub busy_sensitivity: Option<BusySensitivitySettings>,
}

impl Default for StreamingDetectorConfig {
    fn default() -> Self {
        Self {
            fs_audio: AUDIO_FS_HZ as f64,
            carrier_hz: USB_CARRIER_HZ as f64,
            max_cfo_hz: 250.0,
            scan_interval_sec: 0.25,
            check_narrow_every: 2,
            enable_wide: true,
            enable_narrow: true,
            enable_busy_detector: true,
            busy_sensitivity: None,
        }
    }
}

/// Continuous 48 kHz audio burst detector driven by ZC preamble correlation + header length.
pub struct StreamingBurstDetector {
    pub fs_audio: f64,
    pub carrier_hz: f64,
    pub max_cfo_hz: f64,
    pub scan_step_samples: usize,
    pub check_narrow_every: usize,
    pub enable_wide: bool,
    pub enable_narrow: bool,
    pub busy_detector: Option<ChannelBusyDetector>,

    buf: Vec<f64>,
    buf_start_abs: usize,
    samples_since_scan: usize,
    scan_count: usize,

    active: bool,
    burst_start_abs: usize,
    payload_start_abs: usize,
    active_narrow: bool,
    active_cfo: f64,
    header_parsed: bool,
    header_ok: bool,
    target_end_abs: usize,
    ignore_before_abs: usize,
}

impl StreamingBurstDetector {
    pub fn new(cfg: StreamingDetectorConfig) -> Self {
        let fs_audio = cfg.fs_audio;
        let scan_step_samples = ((cfg.scan_interval_sec * fs_audio).round() as usize).max(1);
        let mut check_narrow_every = cfg.check_narrow_every.max(1);
        if cfg.enable_narrow {
            let interval_sec = (scan_step_samples as f64) / fs_audio;
            let max_every = ((NARROW_MAX_CADENCE_SEC / interval_sec + 1e-9).floor() as usize).max(1);
            check_narrow_every = check_narrow_every.min(max_every);
        }
        let busy_detector = if cfg.enable_busy_detector {
            let mut bcfg = BusyDetectorConfig {
                fs_audio,
                ..BusyDetectorConfig::default()
            };
            if let Some(bs) = cfg.busy_sensitivity {
                bcfg.threshold_offset_db = bs.offset_db;
                bcfg.votes_needed = bs.votes_needed;
                bcfg.votes_window = bs.votes_window;
            }
            Some(ChannelBusyDetector::new(bcfg))
        } else {
            None
        };

        Self {
            fs_audio,
            carrier_hz: cfg.carrier_hz,
            max_cfo_hz: cfg.max_cfo_hz,
            scan_step_samples,
            check_narrow_every,
            enable_wide: cfg.enable_wide,
            enable_narrow: cfg.enable_narrow,
            busy_detector,
            buf: Vec::new(),
            buf_start_abs: 0,
            samples_since_scan: 0,
            scan_count: 0,
            active: false,
            burst_start_abs: 0,
            payload_start_abs: 0,
            active_narrow: false,
            active_cfo: 0.0,
            header_parsed: false,
            header_ok: false,
            target_end_abs: 0,
            ignore_before_abs: 0,
        }
    }

    pub fn is_channel_busy(&self) -> bool {
        self.busy_detector.as_ref().is_some_and(|b| b.is_busy())
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn is_busy(&self) -> bool {
        self.active || self.is_channel_busy()
    }

    pub fn clear_busy_hang(&mut self) {
        if let Some(ref mut bd) = self.busy_detector {
            bd.clear_busy_hang();
        }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.buf_start_abs = self.buf_start_abs.max(self.ignore_before_abs);
        self.ignore_before_abs = self.buf_start_abs;
        self.samples_since_scan = 0;
        self.active = false;
        self.header_parsed = false;
        if let Some(ref mut bd) = self.busy_detector {
            bd.reset_transient();
        }
    }

    fn try_parse_header_end(&mut self) {
        let geom = mode_geom(self.active_narrow);
        let n_block = geom.n_block();
        let hdr_dur_sec = ((geom.n_uw + geom.hdr_blocks * n_block + 32) as f64) / geom.baud;
        let hdr_end_abs = self.payload_start_abs + (hdr_dur_sec * self.fs_audio).ceil() as usize;
        let cur_end_abs = self.buf_start_abs + self.buf.len();
        if cur_end_abs < hdr_end_abs {
            return;
        }

        let seg_start = self.burst_start_abs.saturating_sub(self.buf_start_abs);
        let seg_end = hdr_end_abs.saturating_sub(self.buf_start_abs).min(self.buf.len());
        if seg_end <= seg_start {
            self.header_parsed = true;
            self.header_ok = false;
            self.target_end_abs = hdr_end_abs;
            return;
        }
        let seg = &self.buf[seg_start..seg_end];
        let pad_n = (0.05 * self.fs_audio) as usize;
        let mut seg_pad = vec![0.0_f64; pad_n + seg.len() + pad_n];
        seg_pad[pad_n..pad_n + seg.len()].copy_from_slice(seg);
        let bb = usb_audio_to_baseband(&seg_pad, self.fs_audio, self.carrier_hz);

        let fs_bb = BASEBAND_FS_HZ as f64;
        let pay_rel_audio =
            (self.payload_start_abs as isize - (self.buf_start_abs + seg_start) as isize)
                + pad_n as isize;
        let mut pay_rel_bb = (pay_rel_audio as f64) * (fs_bb / self.fs_audio);

        let decode_header = |bb_ref: &[Complex64], pay_start_bb: f64, coarse_cfo: f64| {
            let bb_c1: Vec<Complex64> = bb_ref
                .iter()
                .enumerate()
                .map(|(i, &s)| {
                    let ang = -2.0 * PI * coarse_cfo * (i as f64) / fs_bb;
                    let (si, co) = ang.sin_cos();
                    s * Complex64::new(co, si)
                })
                .collect();
            let mut mf = fast_matched_filter_bb(&bb_c1, geom.sps, geom.alpha, RRC_SPAN_SYM);
            let start_bb = refine_earliest_path_from_uws(
                &mf,
                pay_start_bb,
                geom.hdr_blocks,
                geom.n_data,
                geom.n_uw,
                geom.sps,
                geom.l_pre,
                geom.l_post,
                ZC_ROOT,
            );
            let trk = track_fine_cfo_and_sro_from_uws(
                &bb_c1,
                start_bb,
                geom.hdr_blocks,
                geom.n_data,
                geom.n_uw,
                geom.baud,
                geom.alpha,
                fs_bb,
                ZC_ROOT,
            );
            if trk.uw_coherence >= 0.70 || trk.fine_cfo_hz.abs() < 1.2 {
                let bb_c2: Vec<Complex64> = bb_c1
                    .iter()
                    .enumerate()
                    .map(|(i, &s)| {
                        let ang = -2.0 * PI * trk.fine_cfo_hz * (i as f64) / fs_bb;
                        let (si, co) = ang.sin_cos();
                        s * Complex64::new(co, si)
                    })
                    .collect();
                mf = fast_matched_filter_bb(&bb_c2, geom.sps, geom.alpha, RRC_SPAN_SYM);
            }
            let hdr_syms =
                sample_symbols_fractional(&mf, start_bb, geom.n_uw + geom.hdr_blocks * n_block, geom.sps);
            let dec = equalize_and_decode_blocks(
                &hdr_syms,
                geom.hdr_blocks,
                geom.n_data,
                geom.n_uw,
                geom.l_pre,
                geom.l_post,
                ConstellationId::Pi2Bpsk,
                CodeRate::R1_4,
                1,
                0,
                2,
                LDPC_MAX_ITER,
                20.0,
            );
            let raw = bits_to_bytes(&dec.info_bits);
            unpack_header(&raw)
        };

        let mut hdr = decode_header(&bb, pay_rel_bb, self.active_cfo);
        if hdr.is_none() {
            let resync = acquire_preamble(&bb, fs_bb, self.active_narrow, self.max_cfo_hz, 24.0);
            if resync.detected {
                pay_rel_bb = resync.payload_start_sample_bb;
                let offset_audio = (pay_rel_bb * (self.fs_audio / fs_bb)).round() as isize - pad_n as isize;
                self.payload_start_abs =
                    ((self.buf_start_abs + seg_start) as isize + offset_audio).max(0) as usize;
                self.active_cfo = resync.cfo_hz;
                hdr = decode_header(&bb, pay_rel_bb, self.active_cfo);
            }
        }

        self.header_parsed = true;
        if let Some(h) = hdr {
            self.header_ok = true;
            let n_tot_blk = geom.hdr_blocks + (h.n_payload_blocks as usize);
            let total_dur_sec =
                ((geom.n_uw + n_tot_blk * n_block + 36) as f64) / geom.baud + 0.08;
            self.target_end_abs =
                self.payload_start_abs + (total_dur_sec * self.fs_audio).ceil() as usize;
        } else {
            self.header_ok = false;
            self.target_end_abs = hdr_end_abs;
        }
    }

    pub fn push(
        &mut self,
        chunk: &[f64],
        shared_bb_1500: Option<&[Complex64]>,
        shared_carrier_hz: f64,
        skip_idle_scan: bool,
    ) -> Vec<DetectedBurst> {
        if chunk.is_empty() {
            return Vec::new();
        }
        if let Some(ref mut bd) = self.busy_detector {
            bd.push(chunk);
        }
        self.buf.extend_from_slice(chunk);
        self.samples_since_scan += chunk.len();
        let mut emitted = Vec::new();

        if !self.active {
            let max_idle = (1.85 * self.fs_audio) as usize;
            if self.buf.len() > max_idle {
                let drop = self.buf.len() - max_idle;
                self.buf.drain(..drop);
                self.buf_start_abs += drop;
            }
        }

        if self.active {
            if !self.header_parsed {
                self.try_parse_header_end();
            }
            let cur_end_abs = self.buf_start_abs + self.buf.len();
            if cur_end_abs >= self.target_end_abs {
                let s0 = self.burst_start_abs.saturating_sub(self.buf_start_abs);
                let s1 = self
                    .target_end_abs
                    .saturating_sub(self.buf_start_abs)
                    .min(self.buf.len());
                let pad_n = (0.10 * self.fs_audio) as usize;
                let mut padded = vec![0.0_f64; pad_n + s1.saturating_sub(s0) + pad_n];
                if s1 > s0 {
                    padded[pad_n..pad_n + (s1 - s0)].copy_from_slice(&self.buf[s0..s1]);
                }
                let mode_hint = if self.active_narrow {
                    DecodeMode::Narrow
                } else {
                    DecodeMode::Wide
                };
                emitted.push(DetectedBurst {
                    packet: RxBurstPacket::from_audio(padded, self.fs_audio, self.carrier_hz, mode_hint),
                    header_precheck_ok: self.header_ok,
                });
                let margin = (0.05 * self.fs_audio) as usize;
                self.ignore_before_abs = self.target_end_abs.saturating_sub(margin);
                let keep_from = s1.saturating_sub((0.15 * self.fs_audio) as usize);
                self.buf.drain(..keep_from);
                self.buf_start_abs += keep_from;
                self.active = false;
                self.header_parsed = false;
                self.samples_since_scan = 0;
            }
            return emitted;
        }

        if skip_idle_scan {
            if self.samples_since_scan >= self.scan_step_samples {
                self.samples_since_scan = 0;
            }
            return emitted;
        }

        let min_scan_samples = (0.45 * self.fs_audio) as usize;
        if self.samples_since_scan < self.scan_step_samples || self.buf.len() < min_scan_samples {
            return emitted;
        }

        self.samples_since_scan = 0;
        self.scan_count += 1;
        let do_narrow =
            self.enable_narrow && self.scan_count.is_multiple_of(self.check_narrow_every);
        if !self.enable_wide && !do_narrow {
            return emitted;
        }

        let wide_only_tick = self.enable_wide && !do_narrow;
        let target_sec = if wide_only_tick { 0.75 } else { 1.55 };
        let fs_bb = BASEBAND_FS_HZ as f64;

        let (bb, mut scan_start_abs, seg_len_audio) = if let Some(shared) = shared_bb_1500 {
            if !shared.is_empty() {
                let bb_src = if wide_only_tick {
                    let max_bb = (target_sec * fs_bb).round() as usize;
                    if shared.len() > max_bb {
                        &shared[shared.len() - max_bb..]
                    } else {
                        shared
                    }
                } else {
                    shared
                };
                let shift_hz = self.carrier_hz - shared_carrier_hz;
                let bb_vec = if shift_hz.abs() < 1e-6 {
                    bb_src.to_vec()
                } else {
                    bb_src
                        .iter()
                        .enumerate()
                        .map(|(i, &s)| {
                            let ang = -2.0 * PI * shift_hz * (i as f64) / fs_bb;
                            let (si, co) = ang.sin_cos();
                            s * Complex64::new(co, si)
                        })
                        .collect()
                };
                let seg_len = ((bb_vec.len() as f64) * (self.fs_audio / fs_bb)).round() as usize;
                let start_abs = (self.buf_start_abs + self.buf.len()).saturating_sub(seg_len);
                (bb_vec, start_abs, seg_len)
            } else {
                let scan_len = self.buf.len().min((target_sec * self.fs_audio) as usize);
                let scan_off = self.buf.len() - scan_len;
                let bb_vec =
                    usb_audio_to_baseband(&self.buf[scan_off..], self.fs_audio, self.carrier_hz);
                (bb_vec, self.buf_start_abs + scan_off, scan_len)
            }
        } else {
            let scan_len = self.buf.len().min((target_sec * self.fs_audio) as usize);
            let scan_off = self.buf.len() - scan_len;
            let bb_vec =
                usb_audio_to_baseband(&self.buf[scan_off..], self.fs_audio, self.carrier_hz);
            (bb_vec, self.buf_start_abs + scan_off, scan_len)
        };

        let mut sync = None;
        if self.enable_wide {
            let max_w_bb = (0.75 * fs_bb).round() as usize;
            let (bb_w, w_trim_audio) = if bb.len() > max_w_bb {
                let trim_bb = bb.len() - max_w_bb;
                (
                    &bb[trim_bb..],
                    ((trim_bb as f64) * (self.fs_audio / fs_bb)).round() as usize,
                )
            } else {
                (bb.as_slice(), 0usize)
            };
            let sync_w = acquire_preamble(bb_w, fs_bb, false, self.max_cfo_hz, 28.0);
            if sync_w.detected {
                scan_start_abs += w_trim_audio;
                sync = Some(sync_w);
            }
        }
        if sync.is_none() && do_narrow && seg_len_audio >= (1.1 * self.fs_audio) as usize {
            let sync_n = acquire_preamble(&bb, fs_bb, true, self.max_cfo_hz, 28.0);
            if sync_n.detected {
                sync = Some(sync_n);
            }
        }

        if let Some(s) = sync {
            let scale = self.fs_audio / fs_bb;
            let sps_mode = if s.narrow_mode { 48.0 } else { 8.0 };
            let pre_start_bb = s.payload_start_sample_bb - 256.0 * sps_mode;
            let pre_start_abs =
                (scan_start_abs as isize + (pre_start_bb * scale).round() as isize).max(0) as usize;
            let pay_start_abs = (scan_start_abs as isize
                + (s.payload_start_sample_bb * scale).round() as isize)
                .max(0) as usize;
            let cur_end_abs = self.buf_start_abs + self.buf.len();
            let edge_margin =
                ((if s.narrow_mode { 0.08 } else { 0.03 }) * self.fs_audio) as usize;
            if pay_start_abs > cur_end_abs.saturating_sub(edge_margin) {
                if s.narrow_mode && self.check_narrow_every > 1 {
                    self.scan_count = self.scan_count.saturating_sub(1);
                }
                return emitted;
            }
            if pre_start_abs >= self.ignore_before_abs {
                self.active = true;
                self.header_parsed = false;
                self.active_narrow = s.narrow_mode;
                self.active_cfo = s.cfo_hz;
                self.burst_start_abs = self
                    .buf_start_abs
                    .max(pre_start_abs.saturating_sub((0.10 * self.fs_audio) as usize));
                self.payload_start_abs = pay_start_abs;
                let fallback_sec = if s.narrow_mode { 5.5 } else { 2.2 };
                self.target_end_abs =
                    pay_start_abs + (fallback_sec * self.fs_audio).round() as usize;
                self.try_parse_header_end();
            }
        }
        emitted
    }
}

/// Simultaneous Wide (1500 Hz) + optional Multi-Slot 500 Hz Narrowband RX detector sharing a single
/// 48 kHz -> 19.2 kHz analytic Hilbert baseband and a single [`ChannelBusyDetector`].
pub struct MultiSlotBurstDetector {
    pub fs_audio: f64,
    pub wide_carrier_hz: f64,
    pub narrow_slots_hz: Vec<f64>,
    enable_wide: bool,
    pub busy_detector: ChannelBusyDetector,
    shared_buf: Vec<f64>,
    detectors: Vec<StreamingBurstDetector>,
}

impl MultiSlotBurstDetector {
    fn sanitize_slots(narrow_slots_hz: &[f64]) -> Vec<f64> {
        let mut clean = Vec::new();
        for &f in narrow_slots_hz {
            if !f.is_finite() || !(250.0..=2800.0).contains(&f) {
                continue;
            }
            if clean.iter().any(|&x: &f64| (x - f).abs() < 1.0) {
                continue;
            }
            clean.push(f);
            if clean.len() >= 8 {
                break;
            }
        }
        clean
    }

    fn build_detectors(
        fs_audio: f64,
        wide_carrier_hz: f64,
        narrow_slots_hz: &[f64],
        enable_wide: bool,
        scan_interval_sec: f64,
    ) -> Vec<StreamingBurstDetector> {
        let mut detectors = Vec::new();
        if narrow_slots_hz.is_empty() {
            detectors.push(StreamingBurstDetector::new(StreamingDetectorConfig {
                fs_audio,
                carrier_hz: wide_carrier_hz,
                max_cfo_hz: 250.0,
                scan_interval_sec,
                check_narrow_every: 2,
                enable_wide,
                enable_narrow: true,
                enable_busy_detector: false,
                busy_sensitivity: None,
            }));
        } else {
            if enable_wide {
                detectors.push(StreamingBurstDetector::new(StreamingDetectorConfig {
                    fs_audio,
                    carrier_hz: wide_carrier_hz,
                    max_cfo_hz: 250.0,
                    scan_interval_sec,
                    check_narrow_every: 1,
                    enable_wide: true,
                    enable_narrow: false,
                    enable_busy_detector: false,
                    busy_sensitivity: None,
                }));
            }
            let mut narrow_idx = 0usize;
            for &slot_hz in narrow_slots_hz {
                let mut nd = StreamingBurstDetector::new(StreamingDetectorConfig {
                    fs_audio,
                    carrier_hz: slot_hz,
                    max_cfo_hz: 120.0,
                    scan_interval_sec,
                    check_narrow_every: 2,
                    enable_wide: false,
                    enable_narrow: true,
                    enable_busy_detector: false,
                    busy_sensitivity: None,
                });
                nd.scan_count = narrow_idx % nd.check_narrow_every;
                narrow_idx += 1;
                detectors.push(nd);
            }
            if !narrow_slots_hz
                .iter()
                .any(|&s| (s - wide_carrier_hz).abs() <= 50.0)
            {
                let mut nd = StreamingBurstDetector::new(StreamingDetectorConfig {
                    fs_audio,
                    carrier_hz: wide_carrier_hz,
                    max_cfo_hz: 120.0,
                    scan_interval_sec,
                    check_narrow_every: 2,
                    enable_wide: false,
                    enable_narrow: true,
                    enable_busy_detector: false,
                    busy_sensitivity: None,
                });
                nd.scan_count = narrow_idx % nd.check_narrow_every;
                detectors.push(nd);
            }
        }
        detectors
    }

    pub fn new(
        fs_audio: f64,
        wide_carrier_hz: f64,
        narrow_slots_hz: &[f64],
        enable_wide: bool,
        scan_interval_sec: f64,
        busy_sensitivity: Option<BusySensitivitySettings>,
    ) -> Self {
        let mut bcfg = BusyDetectorConfig {
            fs_audio,
            ..BusyDetectorConfig::default()
        };
        if let Some(bs) = busy_sensitivity {
            bcfg.threshold_offset_db = bs.offset_db;
            bcfg.votes_needed = bs.votes_needed;
            bcfg.votes_window = bs.votes_window;
        }
        let busy_detector = ChannelBusyDetector::new(bcfg);
        let clean_slots = Self::sanitize_slots(narrow_slots_hz);
        let detectors = Self::build_detectors(
            fs_audio,
            wide_carrier_hz,
            &clean_slots,
            enable_wide,
            scan_interval_sec,
        );

        Self {
            fs_audio,
            wide_carrier_hz,
            narrow_slots_hz: clean_slots,
            enable_wide,
            busy_detector,
            shared_buf: Vec::new(),
            detectors,
        }
    }

    /// Reconfigure monitored 500 Hz narrowband slots live without disturbing the
    /// [`ChannelBusyDetector`]'s learned noise floor or sensitivity settings.
    pub fn set_narrow_slots(&mut self, narrow_slots_hz: &[f64]) -> Vec<f64> {
        let clean_slots = Self::sanitize_slots(narrow_slots_hz);
        let scan_interval_sec = if clean_slots.is_empty() { 0.25 } else { 0.35 };
        self.detectors = Self::build_detectors(
            self.fs_audio,
            self.wide_carrier_hz,
            &clean_slots,
            self.enable_wide,
            scan_interval_sec,
        );
        self.narrow_slots_hz = clean_slots.clone();
        self.shared_buf.clear();
        clean_slots
    }

    pub fn is_burst_active(&self) -> bool {
        self.detectors.iter().any(|d| d.is_active())
    }

    /// `(center_hz, narrow)` of every burst currently being captured (center includes acquired CFO),
    /// so the engine can tell a burst on its own session slot from one on another slot (#62).
    pub fn active_burst_spans(&self) -> Vec<(f64, bool)> {
        self.detectors
            .iter()
            .filter(|d| d.is_active())
            .map(|d| (d.carrier_hz + d.active_cfo, d.active_narrow))
            .collect()
    }

    pub fn is_channel_busy(&self) -> bool {
        self.busy_detector.is_busy()
    }

    pub fn is_busy(&self) -> bool {
        self.is_burst_active() || self.is_channel_busy()
    }

    pub fn clear_busy_hang(&mut self) {
        self.busy_detector.clear_busy_hang();
    }

    pub fn reset(&mut self) {
        self.shared_buf.clear();
        self.busy_detector.reset_transient();
        for d in &mut self.detectors {
            d.reset();
            d.buf_start_abs = 0;
            d.ignore_before_abs = 0;
        }
    }

    pub fn push(&mut self, chunk: &[f64], skip_idle_scan: bool) -> Vec<RxBurstPacket> {
        if chunk.is_empty() {
            return Vec::new();
        }
        self.busy_detector.push(chunk);
        self.shared_buf.extend_from_slice(chunk);
        let max_keep = (1.85 * self.fs_audio) as usize;
        if self.shared_buf.len() > max_keep {
            let drop = self.shared_buf.len() - max_keep;
            self.shared_buf.drain(..drop);
        }

        let wide_active = self.detectors.iter().any(|d| d.active && d.enable_wide);

        let mut shared_bb: Option<Vec<Complex64>> = None;
        if !skip_idle_scan && self.shared_buf.len() >= (0.45 * self.fs_audio) as usize {
            let mut any_narrow_due = false;
            let mut any_wide_due = false;
            for d in &self.detectors {
                if d.active || (d.samples_since_scan + chunk.len() < d.scan_step_samples) {
                    continue;
                }
                if d.enable_wide {
                    any_wide_due = true;
                }
                if d.enable_narrow && !wide_active {
                    if (d.scan_count + 1) % d.check_narrow_every != 0 {
                        continue;
                    }
                    any_narrow_due = true;
                }
            }
            if any_wide_due || any_narrow_due {
                let target_sec = if any_narrow_due { 1.55 } else { 0.75 };
                let scan_len = self
                    .shared_buf
                    .len()
                    .min((target_sec * self.fs_audio) as usize);
                let scan_off = self.shared_buf.len() - scan_len;
                shared_bb = Some(usb_audio_to_baseband(
                    &self.shared_buf[scan_off..],
                    self.fs_audio,
                    self.wide_carrier_hz,
                ));
            }
        }

        let mut out = Vec::new();
        for d in &mut self.detectors {
            let d_skip = skip_idle_scan || (wide_active && !d.enable_wide);
            out.extend(d.push(chunk, shared_bb.as_deref(), self.wide_carrier_hz, d_skip));
        }

        if !self.narrow_slots_hz.is_empty() && !out.is_empty() {
            let mut valid_narrow_freqs: Vec<f64> = out
                .iter()
                .filter(|p| p.packet.mode_hint == DecodeMode::Narrow && p.header_precheck_ok)
                .map(|p| p.packet.carrier_hz)
                .collect();
            for d in &self.detectors {
                if d.active
                    && d.enable_narrow
                    && !d.enable_wide
                    && (!d.header_parsed || d.header_ok)
                {
                    valid_narrow_freqs.push(d.carrier_hz);
                }
            }
            let narrow_busy = !valid_narrow_freqs.is_empty()
                || self
                    .detectors
                    .iter()
                    .any(|d| d.active && d.enable_narrow && !d.enable_wide);
            out.retain(|p| {
                if narrow_busy
                    && p.packet.mode_hint == DecodeMode::Wide
                    && !p.header_precheck_ok
                {
                    return false;
                }
                if p.packet.mode_hint == DecodeMode::Narrow
                    && !p.header_precheck_ok
                    && valid_narrow_freqs
                        .iter()
                        .any(|&f| (f - p.packet.carrier_hz).abs() > 1.0)
                {
                    return false;
                }
                true
            });
        }

        out.into_iter().map(|d| d.packet).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_proto::{AUDIO_FS_HZ, DEFAULT_NARROW_SLOTS_HZ, USB_CARRIER_HZ};

    #[test]
    fn set_narrow_slots_rebuilds_detectors_while_preserving_busy_baseline() {
        let mut det = MultiSlotBurstDetector::new(
            AUDIO_FS_HZ as f64,
            USB_CARRIER_HZ as f64,
            &[],
            true,
            0.25,
            None,
        );
        assert!(det.narrow_slots_hz.is_empty());
        assert_eq!(det.detectors.len(), 1);

        // Warm up the busy detector with deterministic low-level noise so its adaptive state is populated.
        let mut lcg: u64 = 0x1234_5678_9abc_def0;
        let noise: Vec<f64> = (0..(AUDIO_FS_HZ as usize))
            .map(|_| {
                lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let u = ((lcg >> 33) as f64) / (u32::MAX as f64) - 0.5;
                u * 0.01
            })
            .collect();
        for blk in noise.chunks(2400) {
            let _ = det.push(blk, true);
        }
        let levels_before = det.busy_detector.busy_levels_snapshot();

        // Enable 4-slot 500 Hz RX live: 1 wide + 4 narrow slots + 1 fallback 1500 Hz narrow slot = 6.
        let slots: Vec<f64> = DEFAULT_NARROW_SLOTS_HZ.iter().map(|&f| f as f64).collect();
        let applied = det.set_narrow_slots(&slots);
        assert_eq!(applied, slots);
        assert_eq!(det.narrow_slots_hz, slots);
        assert_eq!(det.detectors.len(), 6);
        assert!(det.shared_buf.is_empty());
        assert_eq!(
            det.busy_detector.busy_levels_snapshot().fields,
            levels_before.fields,
            "busy detector adaptive state must remain untouched across slot switches"
        );

        // Disable live: back to single-carrier Wide + Narrow detector at 1500 Hz.
        let cleared = det.set_narrow_slots(&[]);
        assert!(cleared.is_empty());
        assert!(det.narrow_slots_hz.is_empty());
        assert_eq!(det.detectors.len(), 1);
    }
}
