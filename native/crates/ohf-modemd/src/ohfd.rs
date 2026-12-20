//! Parallel Deep-SNR (`OHFD30` / `OHFD60` / `OHFD120`) RX worker, durable JSONL decode logger,
//! rolling `800 Hz` IQ debug capture dumper, and TX frame builder for `ohf-modemd`.
//!
//! Attached non-blockingly to `on_audio_tap` so the real-time soundcard thread never runs DSP.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use num_complex::Complex64;
use ohf_l2::FieldTrialLogger;
use ohf_phy::{
    decode_ohfd_baseband, encode_ohfd_symbols, modulate_ohfd_audio, pack_ohfd_frame,
    OhfdDecodeResult, OhfdDecoderStage, OhfdFrame, OhfdPayload, OhfdRxConfig,
    OhfdStreamingDecimator, OhfdTier, OHFD_BASEBAND_FS_HZ,
};
use ohf_proto::{dbfs_to_u8, ServerEvent};
use serde_json::{json, Map, Value};

const RX_QUEUE_CAP: usize = 256; // ~12.8 s of 50 ms blocks
const RING_SECONDS: usize = 130; // Covers full 110.08 s OHFD120 + async margin
const RING_CAP_SAMPLES: usize = RING_SECONDS * (OHFD_BASEBAND_FS_HZ as usize);
const SCAN_INTERVAL_SEC: f64 = 15.0;
const DEDUP_TTL_SEC: f64 = 180.0;
/// Rescans of the same frame jitter by a few tenths of a Hz; distinct stations sharing a call,
/// seq and tier inside one TTL window are far rarer than that jitter crossing a fixed bucket edge.
const DEDUP_FREQ_TOL_HZ: f64 = 3.0;
const MAX_DEBUG_CAPTURES: usize = 3;
const OHFD_WF_FFT_SIZE: usize = 1024;
const OHFD_WF_OUT_BINS: usize = 256; // [-100 Hz, +99.22 Hz] @ 0.78125 Hz/bin

/// Half-width (Hz) around `ohfd_center_hz` excluded from BUSY detection in Narrow QSO mode
/// (±100 Hz 8-FSK span plus ±20 Hz filter skirt margin → `2480..=2720 Hz` at default `2600 Hz`).
pub const OHFD_GUARD_HALF_BW_HZ: f64 = 120.0;

/// Compute the audio sub-band to exclude from BUSY detection in Narrow QSO mode.
pub fn ohfd_guard_band_hz(enabled: bool, center_hz: f64) -> Option<(f64, f64)> {
    if enabled && center_hz.is_finite() {
        let c = center_hz.clamp(400.0, 3_200.0);
        Some((c - OHFD_GUARD_HALF_BW_HZ, c + OHFD_GUARD_HALF_BW_HZ))
    } else {
        None
    }
}

/// Iterative radix-2 Cooley-Tukey complex FFT in-place (`buf.len()` must be a power of 2).
fn fft_radix2_inplace(buf: &mut [Complex64]) {
    let n = buf.len();
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            buf.swap(i, j);
        }
    }
    let mut len = 2usize;
    while len <= n {
        let ang = -2.0 * std::f64::consts::PI / (len as f64);
        let wlen = Complex64::new(ang.cos(), ang.sin());
        let half = len >> 1;
        for start in (0..n).step_by(len) {
            let mut w = Complex64::new(1.0, 0.0);
            for k in 0..half {
                let u = buf[start + k];
                let v = buf[start + k + half] * w;
                buf[start + k] = u + v;
                buf[start + k + half] = u - v;
                w *= wlen;
            }
        }
        len <<= 1;
    }
}

/// Compute a 256-bin (`±100 Hz`, `0.78125 Hz/bin`) quantized `u8` spectrum row from the tail of `ring`.
fn compute_ohfd_waterfall_row(ring: &VecDeque<Complex64>) -> Vec<u8> {
    let mut buf = vec![Complex64::new(0.0, 0.0); OHFD_WF_FFT_SIZE];
    let avail = ring.len().min(OHFD_WF_FFT_SIZE);
    let offset = OHFD_WF_FFT_SIZE - avail;
    let start = ring.len() - avail;
    let mut win_sum = 0.0_f64;
    for i in 0..avail {
        let w = if avail > 1 {
            0.5 - 0.5 * (2.0 * std::f64::consts::PI * (i as f64) / ((avail - 1) as f64)).cos()
        } else {
            1.0
        };
        buf[offset + i] = ring[start + i] * w;
        win_sum += w;
    }
    let norm = (win_sum * 0.5).max(1.0);
    fft_radix2_inplace(&mut buf);

    let half_out = OHFD_WF_OUT_BINS / 2; // 128 bins each side of DC = ±100 Hz
    let mut out = Vec::with_capacity(OHFD_WF_OUT_BINS);
    for bin in buf.iter().skip(OHFD_WF_FFT_SIZE - half_out) {
        let mag = bin.norm() / norm;
        let db = 20.0 * (mag.max(1e-6)).log10();
        out.push(dbfs_to_u8(db as f32));
    }
    for bin in buf.iter().take(half_out) {
        let mag = bin.norm() / norm;
        let db = 20.0 * (mag.max(1e-6)).log10();
        out.push(dbfs_to_u8(db as f32));
    }
    out
}

/// Howard Hinnant's civil-from-days conversion: returns `(year, month 1..=12, day 1..=31)`.
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

fn now_utc_parts() -> (i32, u32, u32, u32, u32, u32, u32, u32) {
    utc_parts_at(SystemTime::now())
}

fn utc_parts_at(t: SystemTime) -> (i32, u32, u32, u32, u32, u32, u32, u32) {
    let dur = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = dur.as_secs() as i64;
    let days = total_secs.div_euclid(86_400);
    let sod = total_secs.rem_euclid(86_400) as u32;
    let (y, mo, d) = civil_from_days(days);
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;
    (y, mo, d, hh, mm, ss, dur.subsec_millis(), dur.subsec_nanos())
}

fn utc_rfc3339_ms() -> String {
    let (y, mo, d, hh, mm, ss, ms, _) = now_utc_parts();
    format!("{y:04}-{mo:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{ms:03}Z")
}

/// Estimated UTC start of a frame found at `start_sec` in a scan window of `window_sec` whose
/// last sample arrived at `window_end`, rounded to the whole second (RFC 3339, no fraction).
fn frame_start_utc(window_end: SystemTime, window_sec: f64, start_sec: f64) -> Option<String> {
    let back = window_sec - start_sec;
    if !back.is_finite() || back < 0.0 {
        return None;
    }
    let t = window_end.checked_sub(Duration::from_secs_f64(back))?;
    let rounded = t.checked_add(Duration::from_millis(500))?;
    let (y, mo, d, hh, mm, ss, _, _) = utc_parts_at(rounded);
    Some(format!("{y:04}-{mo:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z"))
}

fn utc_day_string() -> String {
    let (y, mo, d, _, _, _, _, _) = now_utc_parts();
    format!("{y:04}-{mo:02}-{d:02}")
}

fn utc_stamp_compact() -> String {
    let (y, mo, d, hh, mm, ss, ms, _) = now_utc_parts();
    format!("{y:04}{mo:02}{d:02}_{hh:02}{mm:02}{ss:02}_{ms:03}Z")
}

/// Convert a typed [`OhfdPayload`] into a self-describing JSON object for IPC & JSONL logs.
pub fn ohfd_payload_to_json(payload: &OhfdPayload) -> (u8, Value) {
    match payload {
        OhfdPayload::Beacon { caps, tag } => (
            0,
            json!({ "kind": "beacon", "caps": caps, "tag": tag }),
        ),
        OhfdPayload::Balloon {
            grid8_suffix,
            altitude_m,
            temp_c,
            voltage_mv,
            speed_kt,
            gps_live,
            status_bits,
        } => (
            1,
            json!({
                "kind": "balloon",
                "grid8_suffix": grid8_suffix,
                "altitude_m": altitude_m,
                "temp_c": temp_c,
                "voltage_mv": voltage_mv,
                "speed_kt": speed_kt,
                "gps_live": gps_live,
                "status_bits": status_bits,
            }),
        ),
        OhfdPayload::Weather {
            voltage_dv,
            temp_c,
            pressure_hpa,
            humidity_pct,
            wind_kt,
            alarm_flags,
        } => (
            2,
            json!({
                "kind": "weather",
                "voltage_v": voltage_dv.map(|d| (d as f64) * 0.1),
                "temp_c": temp_c,
                "pressure_hpa": pressure_hpa,
                "humidity_pct": humidity_pct,
                "wind_kt": wind_kt,
                "alarm_flags": alarm_flags,
            }),
        ),
        OhfdPayload::AprsTelemetry { ch, digital_bits } => (
            3,
            json!({ "kind": "aprs_telemetry", "ch": ch, "digital_bits": digital_bits }),
        ),
        OhfdPayload::ShortText { category, text } => (
            4,
            json!({ "kind": "short_text", "category": category, "text": text }),
        ),
        OhfdPayload::ExtendedCall {
            call_suffix,
            caps,
            aux14,
        } => (
            5,
            json!({
                "kind": "extended_call",
                "call_suffix": call_suffix,
                "caps": caps,
                "aux14": aux14,
            }),
        ),
        OhfdPayload::PrecisionPos {
            lat_sub7,
            lon_sub7,
            course_deg6,
            speed_kt,
            voltage_mv,
            temp_c,
        } => (
            6,
            json!({
                "kind": "precision_pos",
                "lat_sub7": lat_sub7,
                "lon_sub7": lon_sub7,
                "course_deg6": course_deg6,
                "speed_kt": speed_kt,
                "voltage_mv": voltage_mv,
                "temp_c": temp_c,
            }),
        ),
        OhfdPayload::Raw { bits38 } => (
            7,
            json!({ "kind": "raw", "bits38_hex": format!("0x{bits38:010X}") }),
        ),
    }
}

/// Parse an [`OhfdPayload`] from `(schema, json_object)` for `OHFD_TX`.
///
/// Strict: a missing (or `null`) field takes its documented default, but a field of the wrong
/// type or outside the range the frame can carry is an error rather than being silently clamped,
/// so a malformed request never goes on air with different telemetry than the client asked for.
pub fn ohfd_payload_from_json(schema: u8, v: &Value) -> Result<OhfdPayload, String> {
    let field = |k: &str| v.get(k).filter(|x| !x.is_null());
    let opt_u = |k: &str, max: u64| -> Result<Option<u64>, String> {
        match field(k) {
            None => Ok(None),
            Some(x) => match x.as_u64() {
                Some(n) if n <= max => Ok(Some(n)),
                _ => Err(format!("'{k}' must be an integer in 0..={max}, got {x}")),
            },
        }
    };
    let opt_u_in = |k: &str, min: u64, max: u64| -> Result<Option<u64>, String> {
        match field(k) {
            None => Ok(None),
            Some(x) => match x.as_u64() {
                Some(n) if (min..=max).contains(&n) => Ok(Some(n)),
                _ => Err(format!("'{k}' must be an integer in {min}..={max}, got {x}")),
            },
        }
    };
    let opt_i = |k: &str, min: i64, max: i64| -> Result<Option<i64>, String> {
        match field(k) {
            None => Ok(None),
            Some(x) => match x.as_i64() {
                Some(n) if (min..=max).contains(&n) => Ok(Some(n)),
                _ => Err(format!("'{k}' must be an integer in {min}..={max}, got {x}")),
            },
        }
    };
    let opt_str = |k: &str| -> Result<String, String> {
        match field(k) {
            None => Ok(String::new()),
            Some(Value::String(s)) => Ok(s.clone()),
            Some(x) => Err(format!("'{k}' must be a string, got {x}")),
        }
    };
    let opt_bool = |k: &str| -> Result<bool, String> {
        match field(k) {
            None => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(x) => Err(format!("'{k}' must be a boolean, got {x}")),
        }
    };

    match schema {
        0 => Ok(OhfdPayload::Beacon {
            caps: opt_u("caps", 255)?.unwrap_or(0) as u8,
            tag: opt_str("tag")?,
        }),
        1 => Ok(OhfdPayload::Balloon {
            grid8_suffix: opt_u("grid8_suffix", 99)?.map(|x| x as u8),
            altitude_m: opt_u("altitude_m", 30_660)?.map(|x| x as u16),
            temp_c: opt_i("temp_c", -64, 62)?.map(|x| x as i8),
            voltage_mv: opt_u("voltage_mv", 5_520)?.map(|x| x as u16),
            speed_kt: opt_u("speed_kt", 150)?.map(|x| x as u8),
            gps_live: opt_bool("gps_live")?,
            status_bits: opt_u("status_bits", 3)?.unwrap_or(0) as u8,
        }),
        2 => {
            let voltage_dv = match field("voltage_v") {
                None => opt_u("voltage_dv", 252)?.map(|x| x as u8),
                Some(x) => match x.as_f64() {
                    Some(fv) if fv.is_finite() && (0.0..=25.2).contains(&fv) => {
                        Some((fv * 10.0).round() as u8)
                    }
                    _ => return Err(format!("'voltage_v' must be a number in 0..=25.2, got {x}")),
                },
            };
            Ok(OhfdPayload::Weather {
                voltage_dv,
                temp_c: opt_i("temp_c", -45, 81)?.map(|x| x as i8),
                pressure_hpa: opt_u_in("pressure_hpa", 920, 1046)?.map(|x| x as u16),
                humidity_pct: opt_u("humidity_pct", 100)?.map(|x| x as u8),
                wind_kt: opt_u("wind_kt", 60)?.map(|x| x as u8),
                alarm_flags: opt_u("alarm_flags", 63)?.unwrap_or(0) as u8,
            })
        }
        3 => {
            let mut ch = [0u8; 4];
            match field("ch") {
                None => {}
                Some(Value::Array(arr)) if arr.len() <= 4 => {
                    for (slot, x) in ch.iter_mut().zip(arr) {
                        *slot = match x.as_u64() {
                            Some(n) if n <= 255 => n as u8,
                            _ => return Err(format!("'ch' values must be integers in 0..=255, got {x}")),
                        };
                    }
                }
                Some(x) => return Err(format!("'ch' must be an array of at most 4 integers, got {x}")),
            }
            Ok(OhfdPayload::AprsTelemetry {
                ch,
                digital_bits: opt_u("digital_bits", 63)?.unwrap_or(0) as u8,
            })
        }
        4 => Ok(OhfdPayload::ShortText {
            category: opt_u("category", 3)?.unwrap_or(0) as u8,
            text: opt_str("text")?,
        }),
        5 => Ok(OhfdPayload::ExtendedCall {
            call_suffix: opt_str("call_suffix")?,
            caps: opt_u("caps", 255)?.unwrap_or(0) as u8,
            aux14: opt_u("aux14", 0x3FFF)?.unwrap_or(0) as u16,
        }),
        6 => Ok(OhfdPayload::PrecisionPos {
            lat_sub7: opt_u("lat_sub7", 127)?.unwrap_or(0) as u8,
            lon_sub7: opt_u("lon_sub7", 127)?.unwrap_or(0) as u8,
            course_deg6: opt_u("course_deg6", 63)?.unwrap_or(0) as u8,
            speed_kt: opt_u("speed_kt", 63)?.unwrap_or(0) as u8,
            voltage_mv: opt_u_in("voltage_mv", 1800, 5580)?.unwrap_or(3300) as u16,
            temp_c: opt_i("temp_c", -64, 62)?.unwrap_or(0) as i8,
        }),
        7 => {
            const MAX38: u64 = (1u64 << 38) - 1;
            let bits38 = match field("bits38_hex") {
                Some(Value::String(s)) => {
                    let stripped = s
                        .strip_prefix("0x")
                        .or_else(|| s.strip_prefix("0X"))
                        .unwrap_or(s);
                    u64::from_str_radix(stripped, 16)
                        .map_err(|e| format!("invalid bits38_hex: {e}"))?
                }
                Some(x) => return Err(format!("'bits38_hex' must be a hex string, got {x}")),
                None => opt_u("bits38", MAX38)?.unwrap_or(0),
            };
            if bits38 > MAX38 {
                return Err(format!("raw payload 0x{bits38:X} does not fit in 38 bits"));
            }
            Ok(OhfdPayload::Raw { bits38 })
        }
        other => Err(format!("unsupported OHFD schema {other} (expected 0..=7)")),
    }
}

pub fn parse_ohfd_tier(s: &str) -> Result<OhfdTier, String> {
    match s.trim().to_ascii_uppercase().as_str() {
        "OHFD30" | "D30" | "30" => Ok(OhfdTier::Ohfd30),
        "OHFD60" | "D60" | "60" => Ok(OhfdTier::Ohfd60),
        "OHFD120" | "D120" | "120" => Ok(OhfdTier::Ohfd120),
        other => Err(format!("invalid OHFD tier '{other}' (expected OHFD30, OHFD60, or OHFD120)")),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn stage_label(stage: OhfdDecoderStage) -> String {
    match stage {
        OhfdDecoderStage::Bp => "BP".to_owned(),
        OhfdDecoderStage::Osd(ord) => format!("OSD{ord}"),
    }
}

/// Snapshot of runtime `OHFD` health/stats for `LinkStatus` and diagnostic ZIP bundles.
#[derive(Debug, Clone)]
pub struct OhfdStatusSnapshot {
    pub enabled: bool,
    pub center_hz: f32,
    pub rx_count: u64,
    pub tx_count: u64,
    pub tx_active: bool,
    pub last_scan_ms: Option<f32>,
    pub last_error: Option<String>,
    pub log_path: Option<String>,
}

struct SharedState {
    enabled: bool,
    center_hz: f64,
    save_captures: bool,
    last_scan_ms: Option<f32>,
    last_error: Option<String>,
    last_log_path: Option<String>,
    ring_snapshot: Vec<Complex64>,
    last_dial_hz: Option<f64>,
    tx_seq: u8,
    scan_interval_sec: f64,
    pause_scans_fn: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

/// Effective cooldown (seconds) before the next `OHFD` scan starts after the previous scan ends.
///
/// Caps CPU share around ~28% of one core on slower machines (e.g. a 7.9 s scan waits ~19.7 s)
/// while leaving fast machines at `base_interval_sec` (default 15 s).
pub fn ohfd_scan_cooldown_sec(base_interval_sec: f64, last_scan_ms: Option<f32>) -> f64 {
    if base_interval_sec <= 0.0 {
        return 0.0;
    }
    let adaptive = last_scan_ms
        .filter(|ms| ms.is_finite() && *ms > 0.0)
        .map(|ms| ((ms as f64) / 1000.0) * 2.5)
        .unwrap_or(0.0);
    base_interval_sec.max(adaptive).min(60.0)
}

/// Suppresses repeat reports of one frame across overlapping rescans of the RX ring.
///
/// Matches on (callsign, seq, tier) plus a carrier within [`DEDUP_FREQ_TOL_HZ`], rather than a
/// rounded frequency bucket, so estimate jitter straddling a bucket edge cannot re-report it.
#[derive(Default)]
struct OhfdDedup {
    seen: Vec<(String, u8, OhfdTier, f64, Instant)>,
}

impl OhfdDedup {
    /// Returns `true` (and remembers it) the first time a frame is heard inside the TTL window.
    fn is_new(&mut self, call: &str, seq: u8, tier: OhfdTier, carrier_hz: f64, now: Instant) -> bool {
        self.seen
            .retain(|e| now.saturating_duration_since(e.4).as_secs_f64() < DEDUP_TTL_SEC);
        let dup = self.seen.iter().any(|(c, sq, t, f, _)| {
            c == call && *sq == seq && *t == tier && (f - carrier_hz).abs() <= DEDUP_FREQ_TOL_HZ
        });
        if !dup {
            self.seen.push((call.to_owned(), seq, tier, carrier_hz, now));
        }
        !dup
    }
}

/// Write an 800 Hz complex-float32 capture plus its JSON metadata to `<log_dir>/ohfd_debug/`,
/// keeping only the newest [`MAX_DEBUG_CAPTURES`].
fn write_ohfd_capture(log_dir: &Path, buf: &[Complex64], meta: Value) -> Result<PathBuf, String> {
    let dbg_dir = log_dir.join("ohfd_debug");
    fs::create_dir_all(&dbg_dir).map_err(|e| format!("create ohfd_debug dir: {e}"))?;
    let stamp = utc_stamp_compact();
    let cf32_path = dbg_dir.join(format!("ohfd_window_800hz_{stamp}.cf32"));
    let meta_path = dbg_dir.join(format!("ohfd_window_800hz_{stamp}.json"));

    let mut bytes = Vec::with_capacity(buf.len() * 8);
    for s in buf {
        bytes.extend_from_slice(&(s.re as f32).to_le_bytes());
        bytes.extend_from_slice(&(s.im as f32).to_le_bytes());
    }
    fs::write(&cf32_path, &bytes).map_err(|e| format!("write cf32 capture: {e}"))?;
    let _ = fs::write(&meta_path, serde_json::to_vec_pretty(&meta).unwrap_or_default());

    prune_old_captures(&dbg_dir);
    Ok(cf32_path)
}

pub type OhfdEventSink = Arc<dyn Fn(ServerEvent) + Send + Sync>;

/// Parallel `OHFD30/60/120` RX worker + durable JSONL logger + rolling `800 Hz` debug capture.
pub struct OhfdService {
    shared: Arc<Mutex<SharedState>>,
    tx_audio: mpsc::SyncSender<Vec<f64>>,
    enabled_flag: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    rx_count: Arc<AtomicU64>,
    tx_count: Arc<AtomicU64>,
    tx_running: Arc<AtomicBool>,
    /// Per-transmission abort flag held while an OHFD TX is active (mutex-guarded so
    /// `try_begin_tx` and `request_tx_abort` never race across a slot transition).
    active_tx_abort: Mutex<Option<Arc<AtomicBool>>>,
    rx_drops: Arc<AtomicU64>,
    log_dir: PathBuf,
    worker: Mutex<Option<JoinHandle<()>>>,
    tx_thread: Mutex<Option<JoinHandle<()>>>,
}

impl OhfdService {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        enabled: bool,
        center_hz: f64,
        save_captures: bool,
        log_dir: impl AsRef<Path>,
        reporter_callsign: String,
        reporter_grid: String,
        dial_freq_fn: Arc<dyn Fn() -> Option<f64> + Send + Sync>,
        event_sink: OhfdEventSink,
        logger: Option<Arc<FieldTrialLogger>>,
    ) -> std::io::Result<Self> {
        let log_dir = log_dir.as_ref().to_path_buf();
        let center_clamped = center_hz.clamp(400.0, 3_200.0);
        let shared = Arc::new(Mutex::new(SharedState {
            enabled,
            center_hz: center_clamped,
            save_captures,
            last_scan_ms: None,
            last_error: None,
            last_log_path: None,
            ring_snapshot: Vec::new(),
            last_dial_hz: None,
            tx_seq: 0,
            scan_interval_sec: SCAN_INTERVAL_SEC,
            pause_scans_fn: None,
        }));
        let (tx_audio, rx_audio) = mpsc::sync_channel::<Vec<f64>>(RX_QUEUE_CAP);
        let enabled_flag = Arc::new(AtomicBool::new(enabled));
        let closed = Arc::new(AtomicBool::new(false));
        let rx_count = Arc::new(AtomicU64::new(0));
        let tx_count = Arc::new(AtomicU64::new(0));
        let rx_drops = Arc::new(AtomicU64::new(0));

        let shared_bg = Arc::clone(&shared);
        let closed_bg = Arc::clone(&closed);
        let rx_cnt_bg = Arc::clone(&rx_count);
        let log_dir_bg = log_dir.clone();

        let worker = thread::Builder::new()
            .name("ohfd-rx".into())
            .spawn(move || {
                let mut ring: VecDeque<Complex64> = VecDeque::with_capacity(RING_CAP_SAMPLES);
                let mut audio_accum: Vec<f64> = Vec::with_capacity(48_000 * 2);
                let mut decim = OhfdStreamingDecimator::new(center_clamped);
                let mut last_scan = Instant::now();
                let mut dedup = OhfdDedup::default();
                let mut last_center = center_clamped;

                while !closed_bg.load(Ordering::Relaxed) {
                    let blk = match rx_audio.recv_timeout(Duration::from_millis(250)) {
                        Ok(b) => b,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };

                    let (en, cur_center, save_captures, scan_interval, last_scan_ms, pause_fn) = {
                        let st = shared_bg.lock().unwrap();
                        (
                            st.enabled,
                            st.center_hz,
                            st.save_captures,
                            st.scan_interval_sec,
                            st.last_scan_ms,
                            st.pause_scans_fn.clone(),
                        )
                    };
                    if !en {
                        audio_accum.clear();
                        ring.clear();
                        decim.reset(cur_center);
                        continue;
                    }
                    if (cur_center - last_center).abs() > 0.5 {
                        audio_accum.clear();
                        ring.clear();
                        decim.reset(cur_center);
                        last_center = cur_center;
                    }

                    audio_accum.extend_from_slice(&blk);
                    // Feed stateful streaming decimator in ~1 s chunks (persistent NCO + FIR delay lines).
                    if audio_accum.len() >= 48_000 {
                        let chunk: Vec<f64> = audio_accum.drain(..48_000).collect();
                        let bb = decim.push_chunk(&chunk);
                        if ring.len() + bb.len() > RING_CAP_SAMPLES {
                            let drop_n = (ring.len() + bb.len()) - RING_CAP_SAMPLES;
                            ring.drain(..drop_n.min(ring.len()));
                        }
                        ring.extend(bb);
                        // Emit a fine 0.78 Hz/bin zoomed waterfall row (1 s/row) for the Deep-SNR tab.
                        let bins_u8 = compute_ohfd_waterfall_row(&ring);
                        event_sink(ServerEvent::OhfdWaterfallRow {
                            center_hz: cur_center as f32,
                            span_hz: 200.0,
                            row_sec: 1.0,
                            bins_u8,
                        });
                    }

                    let min_samples = (OhfdTier::Ohfd30.frame_samples_800hz()) + 800;
                    let cooldown = ohfd_scan_cooldown_sec(scan_interval, last_scan_ms);
                    if ring.len() < min_samples
                        || last_scan.elapsed().as_secs_f64() < cooldown
                        || pause_fn.as_ref().is_some_and(|f| f())
                    {
                        continue;
                    }

                    let buf: Vec<Complex64> = ring.iter().copied().collect();
                    // Wall time of the newest sample in `buf` (the ring is fed in real time).
                    let window_end = SystemTime::now();
                    let window_sec = buf.len() as f64 / OHFD_BASEBAND_FS_HZ;
                    let dial_hz = dial_freq_fn();
                    {
                        let mut st = shared_bg.lock().unwrap();
                        st.ring_snapshot.clone_from(&buf);
                        st.last_dial_hz = dial_hz;
                    }

                    let mut tiers = vec![OhfdTier::Ohfd30];
                    if buf.len() >= OhfdTier::Ohfd60.frame_samples_800hz() + 800 {
                        tiers.push(OhfdTier::Ohfd60);
                    }
                    if buf.len() >= OhfdTier::Ohfd120.frame_samples_800hz() + 800 {
                        tiers.push(OhfdTier::Ohfd120);
                    }

                    let cfg = OhfdRxConfig {
                        tiers,
                        search_bw_hz: 200.0,
                        max_drift_hz_per_min: 4.0,
                        time_window_sec: None,
                        osd_order: 3,
                        max_candidates_per_tier: 32,
                        ..OhfdRxConfig::default()
                    };

                    let t0 = Instant::now();
                    let results = decode_ohfd_baseband(&buf, &cfg);
                    let scan_ms = t0.elapsed().as_secs_f32() * 1000.0;
                    // Stamp cooldown *after* decode finishes so slow laptops don't re-enter
                    // immediately back-to-back.
                    last_scan = Instant::now();
                    {
                        let mut st = shared_bg.lock().unwrap();
                        st.last_scan_ms = Some(scan_ms);
                    }

                    let now_inst = Instant::now();
                    let n_results = results.len();

                    // `--ohfd-save-captures`: keep a rolling copy of each scanned window (pruned to
                    // the newest MAX_DEBUG_CAPTURES) for offline analysis of missed decodes.
                    if save_captures {
                        let meta = json!({
                            "ts_utc": utc_rfc3339_ms(),
                            "fs_hz": OHFD_BASEBAND_FS_HZ,
                            "samples": buf.len(),
                            "duration_sec": (buf.len() as f64) / OHFD_BASEBAND_FS_HZ,
                            "center_hz": cur_center,
                            "dial_freq_hz": dial_hz,
                            "last_scan_ms": scan_ms,
                            "decodes_in_scan": n_results,
                            "auto": true,
                        });
                        if let Err(e) = write_ohfd_capture(&log_dir_bg, &buf, meta) {
                            shared_bg.lock().unwrap().last_error = Some(e);
                        }
                    }

                    for res in results {
                        let carrier_hz = cur_center + res.carrier_offset_hz;
                        if !dedup.is_new(
                            &res.frame.full_callsign(),
                            res.frame.seq,
                            res.tier,
                            carrier_hz,
                            now_inst,
                        ) {
                            continue;
                        }
                        rx_cnt_bg.fetch_add(1, Ordering::Relaxed);

                        let ts_utc = utc_rfc3339_ms();
                        let rf_freq_hz = dial_hz.map(|d| d + carrier_hz);
                        let (schema, payload_json) = ohfd_payload_to_json(&res.frame.payload);
                        let raw_hex = pack_ohfd_frame(&res.frame)
                            .map(|b| hex_encode(&b))
                            .unwrap_or_default();
                        let dec_stage = stage_label(res.decoder_stage);

                        // 1. Durable UTC date-rolled JSONL decode file
                        if let Some(path) = append_ohfd_decode_jsonl(
                            &log_dir_bg,
                            &reporter_callsign,
                            &reporter_grid,
                            &ts_utc,
                            rf_freq_hz,
                            carrier_hz,
                            &res,
                            schema,
                            &payload_json,
                            &raw_hex,
                            &dec_stage,
                        ) {
                            let mut st = shared_bg.lock().unwrap();
                            st.last_log_path = Some(path.display().to_string());
                        }

                        // 2. Main session JSONL telemetry log
                        if let Some(ref l) = logger {
                            let mut m = Map::new();
                            m.insert("tier".into(), json!(res.tier.mode_name()));
                            m.insert("src".into(), json!(res.frame.full_callsign()));
                            m.insert("grid".into(), json!(res.frame.grid));
                            m.insert("power_dbm".into(), json!(res.frame.power_dbm));
                            m.insert("seq".into(), json!(res.frame.seq));
                            m.insert("schema".into(), json!(schema));
                            m.insert("payload".into(), payload_json.clone());
                            m.insert("carrier_hz".into(), json!(carrier_hz));
                            m.insert("rf_freq_hz".into(), json!(rf_freq_hz));
                            m.insert("snr_2500_db".into(), json!(res.snr_2500_db));
                            m.insert("drift_hz_per_min".into(), json!(res.drift_hz_per_min));
                            m.insert("decoder_stage".into(), json!(dec_stage));
                            m.insert("raw_hex".into(), json!(raw_hex));
                            l.log_event("ohfd_rx", m);
                        }

                        // 3. Push live ServerEvent::OhfdRx to connected GUI/TUI clients
                        event_sink(ServerEvent::OhfdRx {
                            ts_utc,
                            frame_start_utc: frame_start_utc(window_end, window_sec, res.start_sec),
                            tier: res.tier.mode_name().to_owned(),
                            src: res.frame.callsign.clone(),
                            ssid: res.frame.ssid,
                            full_callsign: res.frame.full_callsign(),
                            grid: res.frame.grid.clone(),
                            power_dbm: res.frame.power_dbm,
                            seq: res.frame.seq,
                            schema,
                            payload: payload_json,
                            carrier_hz: carrier_hz as f32,
                            rf_freq_hz,
                            snr_2500_db: res.snr_2500_db as f32,
                            drift_hz_per_min: res.drift_hz_per_min as f32,
                            decoder_stage: dec_stage,
                            raw_hex,
                        });
                    }
                }
            })?;

        Ok(Self {
            shared,
            tx_audio,
            enabled_flag,
            closed,
            rx_count,
            tx_count,
            tx_running: Arc::new(AtomicBool::new(false)),
            active_tx_abort: Mutex::new(None),
            rx_drops,
            log_dir,
            worker: Mutex::new(Some(worker)),
            tx_thread: Mutex::new(None),
        })
    }

    /// Non-blocking audio tap called from the real-time soundcard callback.
    /// Returns immediately without allocating when OHFD RX is disabled or closed.
    #[inline]
    pub fn push_audio(&self, samples: &[f64], is_tx: bool) {
        if is_tx
            || self.closed.load(Ordering::Relaxed)
            || !self.enabled_flag.load(Ordering::Relaxed)
        {
            return;
        }
        if self.tx_audio.try_send(samples.to_vec()).is_err() {
            self.rx_drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn set_config(&self, enabled: Option<bool>, center_hz: Option<f32>, save_captures: Option<bool>) {
        let mut st = self.shared.lock().unwrap();
        if let Some(e) = enabled {
            if !e && st.enabled {
                st.ring_snapshot.clear();
            }
            st.enabled = e;
            self.enabled_flag.store(e, Ordering::Relaxed);
        }
        if let Some(hz) = center_hz {
            if hz.is_finite() {
                let clamped = (hz as f64).clamp(400.0, 3_200.0);
                if (clamped - st.center_hz).abs() > 0.5 {
                    st.ring_snapshot.clear();
                }
                st.center_hz = clamped;
            }
        }
        if let Some(sc) = save_captures {
            st.save_captures = sc;
        }
        st.last_error = None;
    }

    pub fn center_hz(&self) -> f64 {
        self.shared.lock().unwrap().center_hz
    }

    pub fn set_pause_scans_fn(
        &self,
        f: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) {
        self.shared.lock().unwrap().pause_scans_fn = f;
    }

    pub fn next_tx_seq(&self) -> u8 {
        let mut st = self.shared.lock().unwrap();
        let s = st.tx_seq;
        st.tx_seq = (st.tx_seq + 1) & 0x07;
        s
    }

    pub fn record_tx(&self) {
        self.tx_count.fetch_add(1, Ordering::Relaxed);
        self.shared.lock().unwrap().last_error = None;
    }

    pub fn record_error(&self, err: String) {
        self.shared.lock().unwrap().last_error = Some(err);
    }

    pub fn set_tx_thread(&self, handle: JoinHandle<()>) {
        let prev = self.tx_thread.lock().unwrap().replace(handle);
        if let Some(h) = prev {
            if h.is_finished() {
                let _ = h.join();
            }
        }
    }

    /// Atomically claim the single OHFD TX slot and return its dedicated abort flag.
    /// Returns `None` if a transmission is already active.
    pub fn try_begin_tx(&self) -> Option<Arc<AtomicBool>> {
        let mut slot = self.active_tx_abort.lock().unwrap();
        if slot.is_some() {
            return None;
        }
        let flag = Arc::new(AtomicBool::new(false));
        *slot = Some(Arc::clone(&flag));
        self.tx_running.store(true, Ordering::SeqCst);
        Some(flag)
    }

    /// Release the OHFD TX slot when the TX thread completes (or if spawning fails).
    pub fn finish_tx(&self) {
        let mut slot = self.active_tx_abort.lock().unwrap();
        *slot = None;
        self.tx_running.store(false, Ordering::SeqCst);
    }

    /// Mark that the operator explicitly requested an abort of the currently active OHFD TX.
    /// Returns `false` if no OHFD transmission is active.
    pub fn request_tx_abort(&self) -> bool {
        let slot = self.active_tx_abort.lock().unwrap();
        if let Some(ref flag) = *slot {
            flag.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    pub fn is_tx_running(&self) -> bool {
        self.tx_running.load(Ordering::SeqCst)
            || self
                .tx_thread
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|h| !h.is_finished())
    }

    pub fn status(&self) -> OhfdStatusSnapshot {
        let st = self.shared.lock().unwrap();
        OhfdStatusSnapshot {
            enabled: st.enabled,
            center_hz: st.center_hz as f32,
            rx_count: self.rx_count.load(Ordering::Relaxed),
            tx_count: self.tx_count.load(Ordering::Relaxed),
            tx_active: self.is_tx_running(),
            last_scan_ms: st.last_scan_ms,
            last_error: st.last_error.clone(),
            log_path: st.last_log_path.clone(),
        }
    }

    /// Dump the latest rolling `800 Hz` complex baseband window as `.cf32` + `.json` metadata
    /// inside `<log_dir>/ohfd_debug/` for diagnostic ZIP inspection.
    pub fn dump_capture(&self) -> Result<PathBuf, String> {
        let (buf, center_hz, dial_hz, last_scan_ms) = {
            let st = self.shared.lock().unwrap();
            (st.ring_snapshot.clone(), st.center_hz, st.last_dial_hz, st.last_scan_ms)
        };
        if buf.is_empty() {
            return Err("no OHFD RX audio buffered yet".to_owned());
        }
        let meta = json!({
            "ts_utc": utc_rfc3339_ms(),
            "fs_hz": OHFD_BASEBAND_FS_HZ,
            "samples": buf.len(),
            "duration_sec": (buf.len() as f64) / OHFD_BASEBAND_FS_HZ,
            "center_hz": center_hz,
            "dial_freq_hz": dial_hz,
            "last_scan_ms": last_scan_ms,
            "rx_drops": self.rx_drops.load(Ordering::Relaxed),
            "rx_count": self.rx_count.load(Ordering::Relaxed),
            "tx_count": self.tx_count.load(Ordering::Relaxed),
        });
        write_ohfd_capture(&self.log_dir, &buf, meta)
    }

    /// Encode an `OHFD` frame into 48 kHz real USB audio with optional offset inside `±80 Hz`
    /// and optional OHFD-only TX audio backoff in dB (`0.0..=30.0`).
    pub fn build_tx_audio(
        frame: &OhfdFrame,
        tier: OhfdTier,
        center_hz: f64,
        offset_hz: Option<f32>,
        tx_backoff_db: f64,
    ) -> Result<(Vec<f64>, f64, f64), String> {
        let syms = encode_ohfd_symbols(frame, tier).map_err(|e| e.to_string())?;
        let bw = tier.bandwidth_hz();
        let off = match offset_hz {
            Some(o) => (o as f64).clamp(-90.0, 90.0 - bw),
            None => {
                // Deterministic-free pseudo-random spread inside [-80, +80 - bw]
                let nanos = now_utc_parts().7 as u64;
                let u = ((nanos.wrapping_mul(6364136223846793005)) >> 33) as f64 / ((1u64 << 31) as f64);
                -80.0 + u * (160.0 - bw).max(10.0)
            }
        };
        let tone0_hz = (center_hz + off).clamp(300.0, 3_400.0 - bw);
        let mut audio = modulate_ohfd_audio(&syms, tier, tone0_hz, None);
        let backoff = if tx_backoff_db.is_finite() {
            tx_backoff_db.clamp(0.0, ohf_proto::OHFD_MAX_TX_BACKOFF_DB as f64)
        } else {
            0.0
        };
        if backoff > 0.0 {
            let scale = 10.0_f64.powf(-backoff / 20.0);
            for s in &mut audio {
                *s *= scale;
            }
        }
        Ok((audio, tone0_hz, tier.frame_duration_sec()))
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.enabled_flag.store(false, Ordering::SeqCst);
        if let Some(h) = self.worker.lock().unwrap().take() {
            let _ = h.join();
        }
        if let Some(h) = self.tx_thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}

impl Drop for OhfdService {
    fn drop(&mut self) {
        self.close();
    }
}

#[allow(clippy::too_many_arguments)]
fn append_ohfd_decode_jsonl(
    log_dir: &Path,
    reporter_callsign: &str,
    reporter_grid: &str,
    ts_utc: &str,
    rf_freq_hz: Option<f64>,
    carrier_hz: f64,
    res: &OhfdDecodeResult,
    schema: u8,
    payload_json: &Value,
    raw_hex: &str,
    decoder_stage: &str,
) -> Option<PathBuf> {
    fs::create_dir_all(log_dir).ok()?;
    let day = utc_day_string();
    let path = log_dir.join(format!("ohfd_decodes_{day}.jsonl"));
    let row = json!({
        "ts_utc": ts_utc,
        "reporter_callsign": reporter_callsign,
        "reporter_grid": reporter_grid,
        "mode": res.tier.mode_name(),
        "rf_freq_hz": rf_freq_hz,
        "carrier_hz": carrier_hz,
        "snr_2500_db": res.snr_2500_db,
        "drift_hz_per_min": res.drift_hz_per_min,
        "start_sec": res.start_sec,
        "decoder_stage": decoder_stage,
        "src": res.frame.callsign,
        "ssid": res.frame.ssid,
        "full_callsign": res.frame.full_callsign(),
        "grid": res.frame.grid,
        "power_dbm": res.frame.power_dbm,
        "seq": res.frame.seq,
        "schema": schema,
        "payload": payload_json,
        "raw_hex": raw_hex,
    });
    let mut line = serde_json::to_string(&row).ok()?;
    line.push('\n');
    let mut f = OpenOptions::new().create(true).append(true).open(&path).ok()?;
    f.write_all(line.as_bytes()).ok()?;
    let _ = f.flush();
    Some(path)
}

fn prune_old_captures(dbg_dir: &Path) {
    let Ok(rd) = fs::read_dir(dbg_dir) else {
        return;
    };
    let mut cf32s: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) == Some("cf32") {
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            cf32s.push((mtime, p));
        }
    }
    cf32s.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, old_p) in cf32s.into_iter().skip(MAX_DEBUG_CAPTURES) {
        let _ = fs::remove_file(&old_p);
        let meta_p = old_p.with_extension("json");
        let _ = fs::remove_file(meta_p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_phy::deep_snr::decode_ohfd_audio;

    #[test]
    fn ohfd_payload_json_roundtrip_all_schemas() {
        let cases = vec![
            OhfdPayload::Beacon {
                caps: 0xA5,
                tag: "POTA".to_owned(),
            },
            OhfdPayload::Balloon {
                grid8_suffix: Some(42),
                altitude_m: Some(12_340),
                temp_c: Some(-35),
                voltage_mv: Some(3_900),
                speed_kt: Some(25),
                gps_live: true,
                status_bits: 2,
            },
            OhfdPayload::Weather {
                voltage_dv: Some(128),
                temp_c: Some(18),
                pressure_hpa: Some(1_013),
                humidity_pct: Some(64),
                wind_kt: Some(12),
                alarm_flags: 3,
            },
            OhfdPayload::AprsTelemetry {
                ch: [10, 20, 30, 40],
                digital_bits: 0b10_1101,
            },
            OhfdPayload::ShortText {
                category: 1,
                text: "HI".to_owned(),
            },
            OhfdPayload::ExtendedCall {
                call_suffix: "/P".to_owned(),
                caps: 7,
                aux14: 0x1234,
            },
            OhfdPayload::PrecisionPos {
                lat_sub7: 77,
                lon_sub7: 88,
                course_deg6: 31,
                speed_kt: 19,
                voltage_mv: 4_020,
                temp_c: 12,
            },
            OhfdPayload::Raw {
                bits38: 0x2A_1234_5678,
            },
        ];
        for p in cases {
            let (schema, val) = ohfd_payload_to_json(&p);
            let decoded = ohfd_payload_from_json(schema, &val).expect("roundtrip");
            assert_eq!(decoded, p, "schema {schema} mismatch");
        }
        assert!(ohfd_payload_from_json(9, &json!({})).is_err());
        assert!(ohfd_payload_from_json(7, &json!({"bits38_hex": "0x0X123"})).is_err());
    }

    /// Deep-SNR review: OHFD_TX must reject out-of-range or mistyped payload fields instead of
    /// silently transmitting clamped / defaulted telemetry.
    #[test]
    fn ohfd_payload_from_json_rejects_out_of_range_and_mistyped_fields() {
        for (schema, bad) in [
            (1u8, json!({"altitude_m": 32_000})),
            (1, json!({"temp_c": -100})),
            (1, json!({"gps_live": "yes"})),
            (2, json!({"pressure_hpa": 900})),
            (2, json!({"voltage_v": 30.0})),
            (0, json!({"caps": "7"})),
            (0, json!({"caps": 256})),
            (0, json!({"tag": 5})),
            (3, json!({"ch": [1, 2, 3, 4, 5]})),
            (3, json!({"ch": [300]})),
            (4, json!({"category": 9})),
            (6, json!({"voltage_mv": 100})),
            (7, json!({"bits38_hex": "0x7FFFFFFFFFF"})),
            (7, json!({"bits38": 1u64 << 40})),
        ] {
            assert!(
                ohfd_payload_from_json(schema, &bad).is_err(),
                "schema {schema} must reject {bad}"
            );
        }
        // Missing / null fields still take their documented defaults.
        assert_eq!(
            ohfd_payload_from_json(0, &json!({"kind": "beacon", "caps": null})).unwrap(),
            OhfdPayload::Beacon { caps: 0, tag: String::new() }
        );
        assert_eq!(
            ohfd_payload_from_json(1, &json!({"altitude_m": 30_660})).unwrap(),
            OhfdPayload::Balloon {
                grid8_suffix: None,
                altitude_m: Some(30_660),
                temp_c: None,
                voltage_mv: None,
                speed_kt: None,
                gps_live: false,
                status_bits: 0,
            }
        );
    }

    /// Deep-SNR review: the same frame re-decoded on the next 15 s rescan with its carrier
    /// estimate straddling the old 2 Hz bucket edge (2600.9 -> 2601.1 Hz) must be reported once.
    #[test]
    fn dedup_suppresses_rescan_jitter_across_bucket_edges_but_keeps_distinct_frames() {
        let mut d = OhfdDedup::default();
        let t0 = Instant::now();
        assert!(d.is_new("NT7S", 3, OhfdTier::Ohfd30, 2600.9, t0));
        assert!(!d.is_new("NT7S", 3, OhfdTier::Ohfd30, 2601.1, t0 + Duration::from_secs(15)));
        assert!(!d.is_new("NT7S", 3, OhfdTier::Ohfd30, 2598.5, t0 + Duration::from_secs(30)));
        // Different seq, tier, call, or a clearly different carrier are separate frames.
        assert!(d.is_new("NT7S", 4, OhfdTier::Ohfd30, 2600.9, t0));
        assert!(d.is_new("NT7S", 3, OhfdTier::Ohfd60, 2600.9, t0));
        assert!(d.is_new("W1AW", 3, OhfdTier::Ohfd30, 2600.9, t0));
        assert!(d.is_new("NT7S", 3, OhfdTier::Ohfd30, 2640.0, t0));
        // After the TTL the same frame counts again (a new transmission reusing the seq).
        let later = t0 + Duration::from_secs_f64(DEDUP_TTL_SEC + 1.0);
        assert!(d.is_new("NT7S", 3, OhfdTier::Ohfd30, 2600.9, later));
    }

    /// Deep-SNR review: `--ohfd-save-captures` / `save_captures` must actually write rolling
    /// captures of each scanned window into `<log_dir>/ohfd_debug/`.
    #[test]
    fn save_captures_writes_rolling_scan_windows() {
        let dir = std::env::temp_dir().join(format!("ohfd_save_cap_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let svc = OhfdService::start(
            true,
            2600.0,
            true,
            &dir,
            "N0UNIT".into(),
            String::new(),
            Arc::new(|| None),
            Arc::new(|_ev| {}),
            None,
        )
        .expect("start");
        svc.shared.lock().unwrap().scan_interval_sec = 0.0;

        // ~32 s of low-level noise-like audio: just over one OHFD30 frame, enough for a scan.
        let mut x: u32 = 12_345;
        let block: Vec<f64> = (0..4_800)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                ((x >> 16) as f64 / 32_768.0 - 1.0) * 0.01
            })
            .collect();
        for _ in 0..330 {
            svc.push_audio(&block, false);
            thread::sleep(Duration::from_millis(2));
        }

        let dbg = dir.join("ohfd_debug");
        let t0 = Instant::now();
        let found = loop {
            let n = fs::read_dir(&dbg)
                .map(|rd| {
                    rd.flatten()
                        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("cf32"))
                        .count()
                })
                .unwrap_or(0);
            if n > 0 || t0.elapsed() > Duration::from_secs(90) {
                break n;
            }
            thread::sleep(Duration::from_millis(100));
        };
        svc.close();
        let _ = fs::remove_dir_all(&dir);
        assert!(found > 0, "save_captures produced no capture in ohfd_debug/");
    }

    /// PR #87 review: SondeHub needs the frame's own start time (shared by all receivers), not
    /// the moment this station's scan decoded it.
    #[test]
    fn frame_start_utc_backs_off_from_window_end_and_rounds_to_second() {
        // 2026-12-18T20:00:00Z = 1_797_624_000 s since the epoch.
        let end = UNIX_EPOCH + Duration::from_secs(1_797_624_000);
        // 130 s window, frame found 40.6 s in -> started 89.4 s before the window end.
        assert_eq!(
            frame_start_utc(end, 130.0, 40.6).as_deref(),
            Some("2026-12-18T19:58:31Z")
        );
        assert_eq!(frame_start_utc(end, 30.0, 30.0).as_deref(), Some("2026-12-18T20:00:00Z"));
        assert!(frame_start_utc(end, 30.0, 31.0).is_none(), "start after window end");
        assert!(frame_start_utc(end, f64::NAN, 1.0).is_none());
    }

    #[test]
    fn ohfd_tier_parser_accepts_aliases_and_rejects_bad() {
        assert_eq!(parse_ohfd_tier("OHFD30").unwrap(), OhfdTier::Ohfd30);
        assert_eq!(parse_ohfd_tier("d60").unwrap(), OhfdTier::Ohfd60);
        assert_eq!(parse_ohfd_tier("120").unwrap(), OhfdTier::Ohfd120);
        assert!(parse_ohfd_tier("OHFD99").is_err());
    }

    #[test]
    fn ohfd_waterfall_fft_places_tone_at_expected_bin() {
        let mut ring = VecDeque::with_capacity(1024);
        let f_hz = 25.0_f64;
        for n in 0..1024 {
            let ph = 2.0 * std::f64::consts::PI * f_hz * (n as f64) / OHFD_BASEBAND_FS_HZ;
            ring.push_back(Complex64::new(ph.cos() * 0.5, ph.sin() * 0.5));
        }
        let bins = compute_ohfd_waterfall_row(&ring);
        assert_eq!(bins.len(), 256);
        let (peak_idx, _) = bins
            .iter()
            .enumerate()
            .max_by_key(|(_, &v)| v)
            .expect("non-empty bins");
        // 128 = 0 Hz, +25 Hz / (800/1024 Hz/bin) = +32 bins -> bin 160
        assert!(
            (peak_idx as isize - 160).abs() <= 1,
            "expected peak near bin 160 (+25 Hz), got {peak_idx}"
        );
    }

    #[test]
    fn ohfd_jsonl_writer_and_tx_rx_loopback() {
        let frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 7,
            grid: Some("CN85KB".to_owned()),
            power_dbm: Some(20),
            seq: 3,
            payload: OhfdPayload::Beacon {
                caps: 0x05,
                tag: "TEST".to_owned(),
            },
        };
        let (audio, tone0_hz, _dur) =
            OhfdService::build_tx_audio(&frame, OhfdTier::Ohfd30, 2600.0, Some(-10.0), 0.0).unwrap();
        // Add 0.5 s lead-in and 1.0 s tail silence so the frame sits cleanly inside the window.
        let mut full = Vec::with_capacity(24_000 + audio.len() + 48_000);
        full.resize(24_000, 0.0_f64);
        full.extend_from_slice(&audio);
        full.resize(full.len() + 48_000, 0.0_f64);
        let hits = decode_ohfd_audio(&full, 2600.0, &OhfdRxConfig::default());
        let found = hits
            .iter()
            .find(|h| h.frame.callsign == "NT7S" && h.frame.ssid == 7)
            .expect("expected loopback decode");
        assert_eq!(found.frame.grid.as_deref(), Some("CN85kb"));
        assert_eq!(found.frame.power_dbm, Some(20));

        let tmp = std::env::temp_dir().join(format!(
            "ohfd_jsonl_test_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let (schema, pjson) = ohfd_payload_to_json(&found.frame.payload);
        let raw = pack_ohfd_frame(&found.frame).unwrap();
        let raw_hex = hex_encode(&raw);
        let stage = stage_label(found.decoder_stage);
        let path = append_ohfd_decode_jsonl(
            &tmp,
            "K7ABC",
            "CN85",
            "2026-12-18T18:00:00Z",
            Some(7_074_000.0),
            tone0_hz,
            found,
            schema,
            &pjson,
            &raw_hex,
            &stage,
        )
        .expect("jsonl path");
        let text = fs::read_to_string(&path).expect("read jsonl");
        let row: Value = serde_json::from_str(text.trim()).expect("valid json line");
        assert_eq!(row["full_callsign"], "NT7S-7");
        assert_eq!(row["mode"], "OHFD30");
        assert_eq!(row["raw_hex"], raw_hex);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ohfd_scan_cooldown_adapts_for_slow_scans_without_slowing_fast_hosts() {
        // Test override stays immediate.
        assert_eq!(ohfd_scan_cooldown_sec(0.0, Some(8_000.0)), 0.0);
        // Fast host (3 s scan, Vega 10) keeps default 15 s interval.
        assert_eq!(ohfd_scan_cooldown_sec(15.0, None), 15.0);
        assert_eq!(ohfd_scan_cooldown_sec(15.0, Some(3_000.0)), 15.0);
        // Slow host (7.9 s scan, Skylake HD 530) backs off to 2.5x (~19.75 s).
        let cd = ohfd_scan_cooldown_sec(15.0, Some(7_900.0));
        assert!((cd - 19.75).abs() < 1e-6, "got {cd}");
        // Very slow scan caps at 60 s.
        assert_eq!(ohfd_scan_cooldown_sec(15.0, Some(40_000.0)), 60.0);
    }

    #[test]
    fn build_tx_audio_scales_amplitude_by_tx_backoff_db() {
        let frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 0,
            grid: Some("CN85KB".to_owned()),
            power_dbm: Some(37),
            seq: 1,
            payload: OhfdPayload::Beacon {
                caps: 0,
                tag: "QRP".to_owned(),
            },
        };
        let (a0, _, _) =
            OhfdService::build_tx_audio(&frame, OhfdTier::Ohfd30, 2600.0, Some(0.0), 0.0).unwrap();
        let (a6, _, _) =
            OhfdService::build_tx_audio(&frame, OhfdTier::Ohfd30, 2600.0, Some(0.0), 6.0).unwrap();
        let (a20, _, _) =
            OhfdService::build_tx_audio(&frame, OhfdTier::Ohfd30, 2600.0, Some(0.0), 20.0).unwrap();

        let peak = |xs: &[f64]| xs.iter().fold(0.0_f64, |m, &x| m.max(x.abs()));
        let p0 = peak(&a0);
        let p6 = peak(&a6);
        let p20 = peak(&a20);
        assert!((p0 - 1.0).abs() < 1e-3, "expected ~1.0 at 0 dB, got {p0}");
        let exp6 = 10.0_f64.powf(-6.0 / 20.0);
        assert!(
            (p6 / p0 - exp6).abs() < 1e-4,
            "expected ratio {exp6:.5} at -6 dB, got {:.5}",
            p6 / p0
        );
        assert!(
            (p20 / p0 - 0.1).abs() < 1e-4,
            "expected ratio 0.1 at -20 dB, got {:.5}",
            p20 / p0
        );
    }
}
