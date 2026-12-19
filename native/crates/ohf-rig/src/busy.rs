//! Mode-independent HF channel-busy detector (`fix10` + `fix11`) and offline WAV replay.
//!
//! Direct Rust port of `ChannelBusyDetector` (`modem/open_hf_l2/rig_io.py`) and
//! `modem/open_hf_l2/busy_replay.py`:
//! - Per-subband (~70 Hz) adaptive rolling median baseline & automatic active-passband discovery
//! - Adaptive tonal/peak noise modeling (`_StatBaseline`, two-way guardrails, hold-on-lapse)
//! - Slow per-frequency contrast branch (~16 Hz bins, 0.3 s EMA, `median + 7·MAD`, crash freeze,
//!   spur exclusion, 5-hop confirmation)
//! - Impulse-robust 5 ms block-energy crest gate (`>= 8 dB`) with 50 ms sustained-energy exemption
//!   and short `0.4 s` hold on impulsive wideband-only stretches
//! - Per-band learned noise memory (up to 12 bands, 2 h TTL, floor restart on band change)
//! - Signed per-branch margins (`inputs`, `assert_inputs`, `release_inputs`) and 30 s period stats

use std::collections::BTreeMap;
use std::f64::consts::PI;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use ohf_l2::BusyLevelsSnapshot;
use ohf_proto::AUDIO_FS_HZ;
use realfft::{RealFftPlanner, RealToComplex};
use serde_json::{json, Map as JsonMap, Value as JsonValue};

/// Band key used when the dial is outside any amateur band (never stored in per-band memory).
pub const UNKNOWN_BAND: &str = "?";

/// Configuration knobs for [`ChannelBusyDetector`] (defaults match Python `fix11`).
#[derive(Debug, Clone)]
pub struct BusyDetectorConfig {
    pub fs_audio: f64,
    pub n_fft: usize,
    pub f_lo_hz: f64,
    pub f_hi_hz: f64,
    pub subband_bins: usize,
    pub wideband_thresh_db: f64,
    pub slow_contrast: bool,
    pub slow_avg_sec: f64,
    pub slow_min_db: f64,
    pub slow_max_db: f64,
    pub slow_k_mad: f64,
    pub slow_dwell_sec: f64,
    pub slow_confirm_db: f64,
    pub static_crest_db: f64,
    pub tonal_thresh_db: f64,
    pub startup_tonal_thresh_db: f64,
    pub peak_thresh_db: f64,
    pub min_signal_db: f64,
    pub hang_sec: f64,
    pub floor_window_sec: f64,
    pub birdie_adapt_sec: f64,
    pub stopband_db: f64,
    pub background_sec: f64,
    pub agc_settle_sec: f64,
    pub threshold_offset_db: f64,
    pub votes_needed: usize,
    pub votes_window: usize,
    pub adaptive: bool,
    pub adapt_margin_db: f64,
    pub adapt_min_sec: f64,
    pub adapt_spread_sec: f64,
    pub adapt_window_sec: f64,
    pub tonal_k_spread: f64,
    pub peak_k_spread: f64,
    pub tonal_min_db: f64,
    pub peak_min_db: f64,
    pub max_rise_db: f64,
    pub evidence_sec: f64,
    pub evidence_share: f64,
    pub evidence_below_base_db: f64,
    pub evidence_holdoff_sec: f64,
    pub adapt_tail_pct: f64,
    pub adapt_tail_margin_db: f64,
    pub hold_learned_on_lapse: bool,
    pub max_over_median_db: f64,
    pub evidence_trip: bool,
    pub assert_dwell_sec: f64,
    pub strong_margin_db: f64,
}

impl Default for BusyDetectorConfig {
    fn default() -> Self {
        Self {
            fs_audio: AUDIO_FS_HZ as f64,
            n_fft: 2048,
            f_lo_hz: 300.0,
            f_hi_hz: 2700.0,
            subband_bins: 3,
            wideband_thresh_db: 6.0,
            slow_contrast: true,
            slow_avg_sec: 0.3,
            slow_min_db: 5.0,
            slow_max_db: 14.0,
            slow_k_mad: 7.0,
            slow_dwell_sec: 0.1,
            slow_confirm_db: 3.0,
            static_crest_db: 8.0,
            tonal_thresh_db: 9.0,
            startup_tonal_thresh_db: 10.5,
            peak_thresh_db: 8.0,
            min_signal_db: -95.0,
            hang_sec: 1.50,
            floor_window_sec: 35.0,
            birdie_adapt_sec: 15.0,
            stopband_db: 25.0,
            background_sec: 240.0,
            agc_settle_sec: 2.50,
            threshold_offset_db: 0.0,
            votes_needed: 5,
            votes_window: 7,
            adaptive: true,
            adapt_margin_db: 0.5,
            adapt_min_sec: 30.0,
            adapt_spread_sec: 60.0,
            adapt_window_sec: 240.0,
            tonal_k_spread: 2.6,
            peak_k_spread: 4.3,
            tonal_min_db: 6.0,
            peak_min_db: 4.0,
            max_rise_db: 10.0,
            evidence_sec: 2.0,
            evidence_share: 0.5,
            evidence_below_base_db: 2.0,
            evidence_holdoff_sec: 4.0,
            adapt_tail_pct: 99.0,
            adapt_tail_margin_db: 1.5,
            hold_learned_on_lapse: true,
            max_over_median_db: 8.0,
            evidence_trip: true,
            assert_dwell_sec: 0.17,
            strong_margin_db: 3.0,
        }
    }
}

/// Exact `numpy.percentile`-equivalent linear interpolation on a mutable slice (sorts in place).
fn percentile_sorted(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let p = pct.clamp(0.0, 100.0) / 100.0;
    let pos = p * ((sorted.len() - 1) as f64);
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = pos - (lo as f64);
    sorted[lo] * (1.0 - frac) + sorted[hi] * frac
}

fn percentile_slice(vals: &[f64], pct: f64) -> f64 {
    let mut tmp: Vec<f64> = vals.iter().copied().filter(|v| v.is_finite()).collect();
    if tmp.is_empty() {
        return f64::NAN;
    }
    tmp.sort_by(|a, b| a.total_cmp(b));
    percentile_sorted(&tmp, pct)
}

fn median_slice(vals: &[f64]) -> f64 {
    percentile_slice(vals, 50.0)
}

fn hanning_window(n: usize) -> Vec<f64> {
    if n <= 1 {
        return vec![1.0; n];
    }
    let denom = (n - 1) as f64;
    (0..n)
        .map(|i| 0.5 - 0.5 * (2.0 * PI * (i as f64) / denom).cos())
        .collect()
}

#[inline]
fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

#[inline]
fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[inline]
fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

#[inline]
fn round4(v: f64) -> f64 {
    (v * 10000.0).round() / 10000.0
}

#[inline]
fn opt_round1(v: Option<f64>) -> JsonValue {
    match v {
        Some(x) if x.is_finite() => json!(round1(x)),
        _ => JsonValue::Null,
    }
}

/// Rolling noise baseline for one detector statistic (`p50 + k * (p50 - p10)` plus measured upper tail).
#[derive(Debug, Clone)]
pub struct StatBaseline {
    ring: Vec<f32>,
    n: usize,
    pos: usize,
    pub min_samples: usize,
    pub k_spread: f64,
    pub tail_pct: f64,
    pub baseline_db: Option<f64>,
    pub p50_db: Option<f64>,
    pub spread_db: Option<f64>,
    pub tail_db: Option<f64>,
}

impl StatBaseline {
    pub fn new(maxlen: usize, min_samples: usize, k_spread: f64, tail_pct: f64) -> Self {
        Self {
            ring: vec![0.0; maxlen.max(16)],
            n: 0,
            pos: 0,
            min_samples: min_samples.max(8),
            k_spread,
            tail_pct: tail_pct.clamp(50.0, 100.0),
            baseline_db: None,
            p50_db: None,
            spread_db: None,
            tail_db: None,
        }
    }

    pub fn count(&self) -> usize {
        self.n
    }

    pub fn add(&mut self, v: f64) {
        if !v.is_finite() {
            return;
        }
        self.ring[self.pos] = v as f32;
        self.pos = (self.pos + 1) % self.ring.len();
        if self.n < self.ring.len() {
            self.n += 1;
        }
    }

    pub fn recompute(&mut self) -> Option<f64> {
        if self.n < self.min_samples {
            self.baseline_db = None;
            return None;
        }
        let mut sorted: Vec<f64> = self.ring[..self.n].iter().map(|&v| v as f64).collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let p10 = percentile_sorted(&sorted, 10.0);
        let p50 = percentile_sorted(&sorted, 50.0);
        let tail = percentile_sorted(&sorted, self.tail_pct);
        let spread = (p50 - p10).max(0.05);
        self.baseline_db = Some(p50 + self.k_spread * spread);
        self.p50_db = Some(p50);
        self.spread_db = Some(spread);
        self.tail_db = Some(tail);
        self.baseline_db
    }

    pub fn reset(&mut self) {
        self.n = 0;
        self.pos = 0;
        self.baseline_db = None;
        self.p50_db = None;
        self.spread_db = None;
        self.tail_db = None;
    }

    fn snapshot(&self) -> (Vec<f32>, usize, usize) {
        (self.ring.clone(), self.n, self.pos)
    }

    fn restore(&mut self, snap: &(Vec<f32>, usize, usize)) -> bool {
        if snap.0.len() != self.ring.len() {
            return false;
        }
        self.ring.copy_from_slice(&snap.0);
        self.n = snap.1;
        self.pos = snap.2;
        true
    }
}

#[derive(Debug, Clone)]
struct BandMemoryEntry {
    key: String,
    tonal: (Vec<f32>, usize, usize),
    peak: (Vec<f32>, usize, usize),
    slow: (Vec<f32>, usize, usize),
    at: Instant,
}

#[derive(Debug, Clone, Default)]
struct PeriodCounters {
    hops: u64,
    busy_hops: u64,
    flips: u64,
    hot_hops_by_branch: BTreeMap<String, u64>,
}

/// Mode-independent SSB passband channel-busy detector (`fix10` + `fix11`).
pub struct ChannelBusyDetector {
    pub fs_audio: f64,
    pub votes_window: usize,
    pub votes_needed: usize,
    pub threshold_offset_db: f64,
    pub n_fft: usize,
    pub hop: usize,
    pub hop_sec: f64,

    pub wideband_thresh_db: f64,
    pub tonal_thresh_db: f64,
    pub startup_tonal_thresh_db: f64,
    pub peak_thresh_db: f64,
    pub tonal_base_db: f64,
    pub peak_base_db: f64,
    pub adaptive: bool,
    pub adapt_margin_db: f64,
    pub tonal_min_db: f64,
    pub peak_min_db: f64,
    pub max_rise_db: f64,
    pub max_over_median_db: f64,
    pub adapt_tail_margin_db: f64,
    pub hold_learned_on_lapse: bool,
    pub evidence_trip: bool,
    pub assert_dwell_sec: f64,
    pub strong_margin_db: f64,

    dwell_hops: usize,
    hot_run: usize,
    frame_strong: bool,
    pub tonal_max_db: f64,
    pub peak_max_db: f64,
    pub min_signal_db: f64,
    pub hang_sec: f64,
    pub stopband_db: f64,
    background_len: usize,
    hops_per_sec: usize,
    max_floor_hops: usize,
    birdie_hops: i32,
    pub agc_settle_sec: f64,

    tonal_stat: StatBaseline,
    peak_stat: StatBaseline,
    pub adapt_ready: bool,
    adapt_window_sec: f64,
    adapt_slot_sec: f64,
    adapt_min_slots: usize,
    adapt_slots: BTreeMap<i64, usize>,

    evid_len: usize,
    evidence_share: f64,
    evidence_below_base_db: f64,
    evidence_holdoff_sec: f64,
    evid_peak: Vec<i32>,
    evid_tonal: Vec<i32>,
    evid_until: f64,
    pub last_signal_evidence: bool,
    pub last_evidence_hit: bool,

    adaptive_reset_pending: bool,
    band_memory: Vec<BandMemoryEntry>,
    band_key: Option<String>,
    pending_band: Option<String>,
    initial_band: Option<String>,
    pub band_restored: bool,
    pending_sensitivity: Option<(f64, usize, usize)>,
    adapt_ever_ready: bool,
    pub adapt_held: bool,

    window: Vec<f64>,
    win_norm: f64,
    band_idxs: Vec<usize>,
    subband_bins: usize,
    n_subbands: usize,
    fft_main: Arc<dyn RealToComplex<f64>>,
    fft_slow: Arc<dyn RealToComplex<f64>>,

    buf: Vec<f64>,
    samples_seen: u64,
    hop_count: u64,
    sub_hist: Vec<f32>, // flat row-major max_floor_hops x n_subbands
    hist_len: usize,
    hist_pos: usize,
    sub_floor_db: Option<Vec<f64>>,
    active_mask: Vec<bool>,
    exclude_band_hz: Option<(f64, f64)>,
    excluded_mask: Vec<bool>,
    noise_floor_db: Option<f64>,
    prev_raw_total_db: Option<f64>,
    agc_settle_until: f64,
    was_strong_until: f64,
    sub_ema_db: Vec<f64>,
    sub_ema_init: bool,
    sub_const_hops: Vec<i32>,

    shape_acc: Vec<f64>,
    shape_acc_n: usize,
    shape_hist: Vec<Vec<f64>>,
    background_db: Vec<f64>,
    birdie: Vec<bool>,
    recent_pwr: Vec<Vec<f64>>,

    pub slow_contrast: bool,
    pub slow_avg_sec: f64,
    pub slow_min_db: f64,
    pub slow_max_db: f64,
    pub slow_dwell_sec: f64,
    pub slow_confirm_db: f64,
    pub static_crest_db: f64,
    blk_hist: Vec<f64>,
    pub last_crest_db: f64,
    pub last_static: bool,

    slow_ema: Option<Vec<f64>>,
    slow_prev_frame: Option<Vec<f64>>,
    slow_bins: Vec<usize>,
    slow_nb_lo: Vec<Vec<usize>>,
    slow_nb_hi: Vec<Vec<usize>>,
    slow_nb_len: usize,
    slow_tot_hist: Vec<f64>,
    slow_after_impulse: bool,
    slow_bin_sub: Vec<i32>,
    slow_short: Vec<Vec<f64>>,
    pub slow_confirm_contrast_db: f64,
    slow_win: Vec<f64>,
    slow_hops: u64,
    slow_stat: StatBaseline,
    pub slow_contrast_db: f64,
    pub slow_thresh_db: f64,
    pub slow_k_mad: f64,
    slow_med: Option<f64>,
    slow_mad: f64,
    slow_bg_ema: Option<Vec<f64>>,
    slow_bg_sec: f64,
    slow_run: f64,
    pub last_slow_busy: bool,

    votes: Vec<bool>,
    last_busy_sec: f64,
    busy: bool,
    pub last_total_db: f64,
    pub last_branch: String,
    pub last_branch_margins: BTreeMap<String, f64>,
    pub last_tonal_db: f64,
    pub last_peak_db: f64,
    pub last_inputs: JsonMap<String, JsonValue>,
    pub last_assert_inputs: JsonMap<String, JsonValue>,
    pub last_release_inputs: JsonMap<String, JsonValue>,
    last_hot_inputs: JsonMap<String, JsonValue>,
    period: PeriodCounters,

    pub band_memory_max_age_sec: f64,
    pub impulsive_hang_sec: f64,
    pub wide_impulse_crest_db: f64,
    last_nonimp_hot_sec: f64,
    busy_since_sec: f64,
    pub last_sustained: bool,
    pub static_sustain_sec: f64,
    pub static_sustain_db: f64,
    pub static_sustain_frac: f64,
    pub static_broadband_frac: f64,
    last_wide_busy: bool,
    last_tonal_busy: bool,
}

impl ChannelBusyDetector {
    pub fn new(cfg: BusyDetectorConfig) -> Self {
        let fs_audio = cfg.fs_audio;
        let votes_window = cfg.votes_window.max(1);
        let votes_needed = cfg.votes_needed.clamp(1, votes_window);
        let threshold_offset_db = if cfg.threshold_offset_db.is_finite() {
            cfg.threshold_offset_db
        } else {
            0.0
        };
        let n_fft = cfg.n_fft.max(256);
        let hop = (n_fft / 2).max(256);
        let hop_sec = (hop as f64) / fs_audio;

        let wideband_thresh_db = cfg.wideband_thresh_db + threshold_offset_db;
        let tonal_thresh_db = cfg.tonal_thresh_db + threshold_offset_db;
        let startup_tonal_thresh_db = cfg.startup_tonal_thresh_db + threshold_offset_db;
        let peak_thresh_db = cfg.peak_thresh_db + threshold_offset_db;
        let tonal_base_db = tonal_thresh_db;
        let peak_base_db = peak_thresh_db;
        let tonal_min_db = cfg.tonal_min_db + threshold_offset_db;
        let peak_min_db = cfg.peak_min_db + threshold_offset_db;
        let max_rise_db = cfg.max_rise_db.max(0.0);
        let max_over_median_db = cfg.max_over_median_db.max(0.0);
        let tonal_max_db = tonal_base_db + max_rise_db;
        let peak_max_db = peak_base_db + max_rise_db;

        let assert_dwell_sec = cfg.assert_dwell_sec.max(0.0);
        let dwell_hops = (assert_dwell_sec / hop_sec).round() as usize;
        let background_len = (cfg.background_sec.round() as usize).max(10);
        let hops_per_sec = ((1.0 / hop_sec).round() as usize).max(1);
        let max_floor_hops = ((cfg.floor_window_sec / hop_sec).round() as usize).max(64);
        let birdie_hops = ((cfg.birdie_adapt_sec / hop_sec).round() as i32).max(20);
        let adapt_min = ((cfg.adapt_min_sec / hop_sec).round() as usize).max(16);
        let adapt_len = ((cfg.adapt_window_sec / hop_sec).round() as usize).max(adapt_min);
        let adapt_slot_sec = 5.0;
        let adapt_min_slots = ((cfg.adapt_spread_sec / adapt_slot_sec).ceil() as usize).max(1);
        let evid_len = ((cfg.evidence_sec / hop_sec).round() as usize).max(8);

        let window = hanning_window(n_fft);
        let win_norm = window.iter().map(|&w| w * w).sum::<f64>() * (n_fft as f64);

        let n_bins = n_fft / 2 + 1;
        let mut idxs = Vec::new();
        for k in 0..n_bins {
            let f = (k as f64) * fs_audio / (n_fft as f64);
            if f >= cfg.f_lo_hz && f <= cfg.f_hi_hz {
                idxs.push(k);
            }
        }
        let subband_bins = cfg.subband_bins.max(1);
        let usable = (idxs.len() / subband_bins) * subband_bins;
        idxs.truncate(usable);
        let n_subbands = (usable / subband_bins).max(1);

        let mut planner = RealFftPlanner::<f64>::new();
        let fft_main = planner.plan_fft_forward(n_fft);
        let fft_slow = planner.plan_fft_forward(n_fft + hop);
        let slow_win = hanning_window(n_fft + hop);

        Self {
            fs_audio,
            votes_window,
            votes_needed,
            threshold_offset_db,
            n_fft,
            hop,
            hop_sec,
            wideband_thresh_db,
            tonal_thresh_db,
            startup_tonal_thresh_db,
            peak_thresh_db,
            tonal_base_db,
            peak_base_db,
            adaptive: cfg.adaptive,
            adapt_margin_db: cfg.adapt_margin_db,
            tonal_min_db,
            peak_min_db,
            max_rise_db,
            max_over_median_db,
            adapt_tail_margin_db: cfg.adapt_tail_margin_db,
            hold_learned_on_lapse: cfg.hold_learned_on_lapse,
            evidence_trip: cfg.evidence_trip,
            assert_dwell_sec,
            strong_margin_db: cfg.strong_margin_db,
            dwell_hops,
            hot_run: 0,
            frame_strong: false,
            tonal_max_db,
            peak_max_db,
            min_signal_db: cfg.min_signal_db,
            hang_sec: cfg.hang_sec,
            stopband_db: cfg.stopband_db,
            background_len,
            hops_per_sec,
            max_floor_hops,
            birdie_hops,
            agc_settle_sec: cfg.agc_settle_sec,
            tonal_stat: StatBaseline::new(adapt_len, adapt_min, cfg.tonal_k_spread, cfg.adapt_tail_pct),
            peak_stat: StatBaseline::new(adapt_len, adapt_min, cfg.peak_k_spread, cfg.adapt_tail_pct),
            adapt_ready: false,
            adapt_window_sec: cfg.adapt_window_sec,
            adapt_slot_sec,
            adapt_min_slots,
            adapt_slots: BTreeMap::new(),
            evid_len,
            evidence_share: cfg.evidence_share,
            evidence_below_base_db: cfg.evidence_below_base_db,
            evidence_holdoff_sec: cfg.evidence_holdoff_sec,
            evid_peak: Vec::new(),
            evid_tonal: Vec::new(),
            evid_until: -1e9,
            last_signal_evidence: false,
            last_evidence_hit: false,
            adaptive_reset_pending: false,
            band_memory: Vec::new(),
            band_key: None,
            pending_band: None,
            initial_band: None,
            band_restored: false,
            pending_sensitivity: None,
            adapt_ever_ready: false,
            adapt_held: false,
            window,
            win_norm,
            band_idxs: idxs,
            subband_bins,
            n_subbands,
            fft_main,
            fft_slow,
            buf: Vec::new(),
            samples_seen: 0,
            hop_count: 0,
            sub_hist: vec![0.0; max_floor_hops * n_subbands],
            hist_len: 0,
            hist_pos: 0,
            sub_floor_db: None,
            active_mask: vec![true; n_subbands],
            exclude_band_hz: None,
            excluded_mask: vec![false; n_subbands],
            noise_floor_db: None,
            prev_raw_total_db: None,
            agc_settle_until: 0.0,
            was_strong_until: 0.0,
            sub_ema_db: vec![-120.0; n_subbands],
            sub_ema_init: false,
            sub_const_hops: vec![0; n_subbands],
            shape_acc: vec![0.0; n_subbands],
            shape_acc_n: 0,
            shape_hist: Vec::new(),
            background_db: vec![0.0; n_subbands],
            birdie: vec![false; n_subbands],
            recent_pwr: Vec::new(),
            slow_contrast: cfg.slow_contrast,
            slow_avg_sec: cfg.slow_avg_sec,
            slow_min_db: cfg.slow_min_db,
            slow_max_db: cfg.slow_max_db,
            slow_dwell_sec: cfg.slow_dwell_sec,
            slow_confirm_db: cfg.slow_confirm_db,
            static_crest_db: cfg.static_crest_db,
            blk_hist: Vec::new(),
            last_crest_db: 0.0,
            last_static: false,
            slow_ema: None,
            slow_prev_frame: None,
            slow_bins: Vec::new(),
            slow_nb_lo: Vec::new(),
            slow_nb_hi: Vec::new(),
            slow_nb_len: 0,
            slow_tot_hist: Vec::new(),
            slow_after_impulse: false,
            slow_bin_sub: Vec::new(),
            slow_short: Vec::new(),
            slow_confirm_contrast_db: 0.0,
            slow_win,
            slow_hops: 0,
            slow_stat: StatBaseline::new(adapt_len, adapt_min, 2.0, 99.0),
            slow_contrast_db: 0.0,
            slow_thresh_db: cfg.slow_min_db,
            slow_k_mad: cfg.slow_k_mad,
            slow_med: None,
            slow_mad: 0.5,
            slow_bg_ema: None,
            slow_bg_sec: cfg.background_sec,
            slow_run: 0.0,
            last_slow_busy: false,
            votes: Vec::new(),
            last_busy_sec: -1e9,
            busy: false,
            last_total_db: -120.0,
            last_branch: String::new(),
            last_branch_margins: BTreeMap::new(),
            last_tonal_db: 0.0,
            last_peak_db: 0.0,
            last_inputs: JsonMap::new(),
            last_assert_inputs: JsonMap::new(),
            last_release_inputs: JsonMap::new(),
            last_hot_inputs: JsonMap::new(),
            period: PeriodCounters::default(),
            band_memory_max_age_sec: 2.0 * 3600.0,
            impulsive_hang_sec: 0.4,
            wide_impulse_crest_db: 6.0,
            last_nonimp_hot_sec: -1e9,
            busy_since_sec: 0.0,
            last_sustained: false,
            static_sustain_sec: 0.05,
            static_sustain_db: 6.0,
            static_sustain_frac: 1.0,
            static_broadband_frac: 0.85,
            last_wide_busy: false,
            last_tonal_busy: false,
        }
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    pub fn noise_floor_db(&self) -> Option<f64> {
        self.noise_floor_db
    }

    pub fn band_key(&self) -> Option<&str> {
        self.band_key.as_deref()
    }

    pub fn clear_busy_hang(&mut self) {
        let now_s = (self.samples_seen as f64) / self.fs_audio;
        self.recent_pwr.clear();
        self.votes.clear();
        self.busy = false;
        self.last_busy_sec = -1e9;
        self.hot_run = 0;
        self.agc_settle_until = self.agc_settle_until.max(now_s + self.agc_settle_sec);
    }

    pub fn reset_transient(&mut self) {
        let now_s = (self.samples_seen as f64) / self.fs_audio;
        self.buf.clear();
        self.recent_pwr.clear();
        self.votes.clear();
        self.busy = false;
        self.last_busy_sec = -1e9;
        self.hot_run = 0;
        self.prev_raw_total_db = None;
        self.agc_settle_until = self.agc_settle_until.max(now_s + self.agc_settle_sec);
    }

    pub fn reset(&mut self) {
        self.reset_transient();
        self.samples_seen = 0;
        self.hop_count = 0;
        self.hist_len = 0;
        self.hist_pos = 0;
        self.sub_floor_db = None;
        self.active_mask.fill(true);
        self.noise_floor_db = None;
        self.agc_settle_until = 0.0;
        self.was_strong_until = 0.0;
        self.sub_ema_db.fill(-120.0);
        self.sub_ema_init = false;
        self.sub_const_hops.fill(0);
        self.birdie.fill(false);
        self.shape_acc.fill(0.0);
        self.shape_acc_n = 0;
        self.shape_hist.clear();
        self.background_db.fill(0.0);
        self.reset_adaptive_now();
    }

    /// Queue a live sensitivity / vote-window update (applied at the next hop without losing learning).
    pub fn request_sensitivity(&mut self, offset_db: f64, votes_needed: usize, votes_window: usize) {
        let off = if offset_db.is_finite() {
            offset_db
        } else {
            0.0
        };
        let win = votes_window.max(1);
        let need = votes_needed.clamp(1, win);
        self.pending_sensitivity = Some((off, need, win));
    }

    /// Queue a QSY / mode reset (applied at the next hop).
    pub fn request_adaptive_reset(&mut self) {
        self.adaptive_reset_pending = true;
    }

    /// Inform the detector of the current amateur band key (`initial = true` records without QSY).
    pub fn request_band_context(&mut self, band: Option<&str>, initial: bool) {
        let b = band.map(ToOwned::to_owned);
        if initial {
            if self.band_key.is_none() {
                self.initial_band = b;
            }
            return;
        }
        self.pending_band = b;
    }

    fn apply_sensitivity_now(&mut self) {
        let Some((offset_db, votes_needed, votes_window)) = self.pending_sensitivity.take() else {
            return;
        };
        let delta = offset_db - self.threshold_offset_db;
        self.threshold_offset_db = offset_db;
        self.votes_needed = votes_needed;
        self.votes_window = votes_window;
        while self.votes.len() > self.votes_window {
            self.votes.remove(0);
        }
        if delta == 0.0 {
            return;
        }
        self.wideband_thresh_db += delta;
        self.startup_tonal_thresh_db += delta;
        self.tonal_base_db += delta;
        self.peak_base_db += delta;
        self.tonal_min_db += delta;
        self.peak_min_db += delta;
        self.tonal_max_db += delta;
        self.peak_max_db += delta;
        if self.adaptive && self.adapt_ready {
            self.tonal_thresh_db = self.fit_threshold(
                &self.tonal_stat,
                self.tonal_base_db,
                self.tonal_min_db,
                self.tonal_max_db,
            );
            self.peak_thresh_db = self.fit_threshold(
                &self.peak_stat,
                self.peak_base_db,
                self.peak_min_db,
                self.peak_max_db,
            );
        } else {
            self.tonal_thresh_db = self.tonal_base_db;
            self.peak_thresh_db = self.peak_base_db;
        }
    }

    fn snapshot_band(&mut self) {
        let Some(key) = self.band_key.clone() else {
            return;
        };
        if key == UNKNOWN_BAND || !self.adapt_ever_ready {
            return;
        }
        self.band_memory.retain(|e| e.key != key);
        self.band_memory.push(BandMemoryEntry {
            key,
            tonal: self.tonal_stat.snapshot(),
            peak: self.peak_stat.snapshot(),
            slow: self.slow_stat.snapshot(),
            at: Instant::now(),
        });
        while self.band_memory.len() > 12 {
            self.band_memory.remove(0);
        }
    }

    fn restart_floor(&mut self) {
        self.hist_len = 0;
        self.hist_pos = 0;
        self.sub_floor_db = None;
        self.noise_floor_db = None;
        self.active_mask.fill(true);
        self.recent_pwr.clear();
    }

    fn restore_band(&mut self, key: Option<&str>) -> bool {
        let Some(k) = key else {
            return false;
        };
        let Some(idx) = self.band_memory.iter().position(|e| e.key == k) else {
            return false;
        };
        if self.band_memory[idx].at.elapsed().as_secs_f64() > self.band_memory_max_age_sec {
            self.band_memory.remove(idx);
            return false;
        }
        let entry = self.band_memory[idx].clone();
        self.tonal_stat.restore(&entry.tonal)
            && self.peak_stat.restore(&entry.peak)
            && self.slow_stat.restore(&entry.slow)
    }

    fn reset_adaptive_now(&mut self) {
        self.adaptive_reset_pending = false;
        self.snapshot_band();
        let new_band = self.pending_band.take();
        let old_band = self.band_key.clone().or_else(|| self.initial_band.clone());
        if let Some(nb) = new_band {
            if let Some(ob) = old_band {
                if nb != ob {
                    self.restart_floor();
                }
            }
            self.band_key = Some(nb);
        }
        self.adapt_ever_ready = false;
        self.adapt_held = false;
        self.tonal_stat.reset();
        self.peak_stat.reset();
        self.adapt_slots.clear();
        self.slow_stat.reset();
        self.slow_ema = None;
        self.slow_prev_frame = None;
        self.slow_tot_hist.clear();
        self.slow_short.clear();
        self.slow_med = None;
        self.slow_bg_ema = None;
        self.slow_hops = 0;
        self.slow_run = 0.0;
        self.slow_contrast_db = 0.0;
        self.slow_confirm_contrast_db = 0.0;
        self.slow_thresh_db = self.slow_max_db + self.threshold_offset_db;
        self.slow_after_impulse = false;
        self.blk_hist.clear();
        self.last_crest_db = 0.0;
        self.last_static = false;
        self.last_sustained = false;
        self.last_nonimp_hot_sec = -1e9;
        self.evid_peak.clear();
        self.evid_tonal.clear();
        self.evid_until = -1e9;
        self.last_signal_evidence = false;
        self.last_evidence_hit = false;
        self.band_restored = false;

        let bk = self.band_key.clone();
        if self.adaptive && self.restore_band(bk.as_deref()) {
            self.adapt_ever_ready = true;
            self.band_restored = true;
            self.update_adaptive_thresholds();
            return;
        }
        self.tonal_thresh_db = self.tonal_base_db;
        self.peak_thresh_db = self.peak_base_db;
        self.adapt_ready = false;
    }

    fn signal_evidence(
        &mut self,
        now_s: f64,
        peak_idx: usize,
        peak_db: f64,
        tonal_idx: usize,
        tonal_db: f64,
    ) -> bool {
        let mut hit = false;
        for (which, idx, level, base) in [
            (0usize, peak_idx as i32, peak_db, self.peak_base_db),
            (1usize, tonal_idx as i32, tonal_db, self.tonal_base_db),
        ] {
            let hist = if which == 0 {
                &mut self.evid_peak
            } else {
                &mut self.evid_tonal
            };
            hist.push(if level >= base - self.evidence_below_base_db {
                idx
            } else {
                -99
            });
            if hist.len() > self.evid_len {
                hist.remove(0);
            }
            if hist.len() >= self.evid_len / 2
                && idx >= 0
                && level >= base - self.evidence_below_base_db
            {
                let same = hist
                    .iter()
                    .filter(|&&h| h >= 0 && (h - idx).abs() <= 1)
                    .count();
                if (same as f64) >= self.evidence_share * (hist.len() as f64) {
                    hit = true;
                }
            }
        }
        self.last_evidence_hit = hit;
        if hit {
            self.evid_until = now_s + self.evidence_holdoff_sec;
        }
        self.last_signal_evidence = now_s < self.evid_until;
        self.last_signal_evidence
    }

    fn local_contrast_db(vals: &[f64], idx: usize) -> f64 {
        if idx >= vals.len() || !vals[idx].is_finite() {
            return 0.0;
        }
        let n = vals.len() as isize;
        let mut nb = Vec::with_capacity(4);
        for d in [-3isize, -2, 2, 3] {
            let j = idx as isize + d;
            if j >= 0 && j < n {
                let v = vals[j as usize];
                if v.is_finite() {
                    nb.push(v);
                }
            }
        }
        if nb.is_empty() {
            return 0.0;
        }
        vals[idx] - median_slice(&nb)
    }

    fn note_admitted(&mut self, now_s: f64) {
        let slot = (now_s / self.adapt_slot_sec).floor() as i64;
        *self.adapt_slots.entry(slot).or_insert(0) += 1;
        let oldest = ((now_s - self.adapt_window_sec) / self.adapt_slot_sec).floor() as i64;
        self.adapt_slots.retain(|&k, _| k >= oldest);
    }

    fn learned_slot_count(&self) -> usize {
        let need = ((1.0 / self.hop_sec).round() as usize).max(1);
        self.adapt_slots.values().filter(|&&n| n >= need).count()
    }

    fn learning_spread_ok(&self) -> bool {
        self.learned_slot_count() >= self.adapt_min_slots
    }

    pub fn fit_threshold(
        &self,
        stat: &StatBaseline,
        base_db: f64,
        min_db: f64,
        max_db: f64,
    ) -> f64 {
        let (Some(b), Some(p50)) = (stat.baseline_db, stat.p50_db) else {
            return base_db;
        };
        if !(b.is_finite() && p50.is_finite()) {
            return base_db;
        }
        let mut learned = b + self.adapt_margin_db;
        if let Some(tail) = stat.tail_db {
            if tail.is_finite() {
                learned = learned.min(tail + self.adapt_tail_margin_db);
            }
        }
        learned += self.threshold_offset_db;
        let ceiling = max_db
            .min(p50 + self.max_over_median_db + self.threshold_offset_db)
            .max(base_db);
        let floor = min_db.max(base_db);
        learned.max(floor).min(ceiling)
    }

    pub fn update_adaptive_thresholds(&mut self) {
        if !self.adaptive {
            return;
        }
        let tb = self.tonal_stat.recompute();
        let pb = self.peak_stat.recompute();
        if tb.is_none() || pb.is_none() || !self.learning_spread_ok() {
            if self.adapt_ever_ready && tb.is_some() && pb.is_some() && self.hold_learned_on_lapse {
                self.adapt_ready = true;
                self.adapt_held = true;
            } else {
                self.adapt_ready = false;
                self.adapt_held = false;
                self.tonal_thresh_db = self.tonal_base_db;
                self.peak_thresh_db = self.peak_base_db;
                return;
            }
        } else {
            self.adapt_ready = true;
            self.adapt_held = false;
            self.adapt_ever_ready = true;
        }
        self.tonal_thresh_db = self.fit_threshold(
            &self.tonal_stat,
            self.tonal_base_db,
            self.tonal_min_db,
            self.tonal_max_db,
        );
        self.peak_thresh_db = self.fit_threshold(
            &self.peak_stat,
            self.peak_base_db,
            self.peak_min_db,
            self.peak_max_db,
        );
    }

    /// Test helper: clear learned time slots (to exercise hold-on-lapse).
    pub fn clear_adapt_slots(&mut self) {
        self.adapt_slots.clear();
    }

    fn note_decision(&mut self, was_busy: bool, frame_busy: bool) {
        self.period.hops += 1;
        if self.busy {
            self.period.busy_hops += 1;
        }
        if frame_busy {
            let br_str = if self.last_branch.is_empty() {
                "?"
            } else {
                self.last_branch.as_str()
            };
            for b in br_str.split('+') {
                *self.period.hot_hops_by_branch.entry(b.to_owned()).or_insert(0) += 1;
            }
            let mut m = self.last_inputs.clone();
            m.insert("branch".into(), json!(self.last_branch));
            self.last_hot_inputs = m;
        }
        if self.busy != was_busy {
            self.period.flips += 1;
            if self.busy {
                let mut m = self.last_inputs.clone();
                m.insert("branch".into(), json!(self.last_branch));
                self.last_assert_inputs = m;
            } else {
                self.last_release_inputs = self.last_hot_inputs.clone();
            }
        }
    }

    /// Swap and return periodic BUSY statistics since the last call (for 30 s snapshots).
    pub fn take_period_stats(&mut self) -> JsonValue {
        let p = std::mem::take(&mut self.period);
        let hops = p.hops.max(1) as f64;
        let mut by_br = JsonMap::new();
        for (k, v) in p.hot_hops_by_branch {
            by_br.insert(k, json!(round3((v as f64) / hops)));
        }
        json!({
            "period_sec": round1((p.hops as f64) * self.hop_sec),
            "busy_share": round3((p.busy_hops as f64) / hops),
            "flips": p.flips,
            "hot_share_by_branch": by_br,
        })
    }

    /// Learned baselines and thresholds behind the current decision (for logs and `busy_levels`).
    pub fn adaptive_levels(&self) -> JsonMap<String, JsonValue> {
        let mut m = JsonMap::new();
        m.insert("adaptive".into(), json!(self.adaptive));
        m.insert("adapt_ready".into(), json!(self.adapt_ready));
        m.insert("adapt_held".into(), json!(self.adapt_held));
        m.insert("tonal_db".into(), opt_round1(Some(self.last_tonal_db)));
        m.insert("peak_stat_db".into(), opt_round1(Some(self.last_peak_db)));
        m.insert("tonal_learned_db".into(), opt_round1(self.tonal_stat.baseline_db));
        m.insert("tonal_noise_p50_db".into(), opt_round1(self.tonal_stat.p50_db));
        m.insert("peak_learned_db".into(), opt_round1(self.peak_stat.baseline_db));
        m.insert("peak_noise_p50_db".into(), opt_round1(self.peak_stat.p50_db));
        m.insert("tonal_noise_p99_db".into(), opt_round1(self.tonal_stat.tail_db));
        m.insert("peak_noise_p99_db".into(), opt_round1(self.peak_stat.tail_db));
        m.insert("busy_hold_sec".into(), opt_round1(Some(self.hang_sec)));
        m.insert("tonal_base_db".into(), opt_round1(Some(self.tonal_base_db)));
        m.insert("peak_base_db".into(), opt_round1(Some(self.peak_base_db)));
        m.insert(
            "learned_hops".into(),
            json!(self.tonal_stat.count().min(self.peak_stat.count())),
        );
        m.insert("learned_slots".into(), json!(self.learned_slot_count()));
        m.insert("signal_evidence".into(), json!(self.last_signal_evidence));
        m.insert("slow_contrast_db".into(), opt_round1(Some(self.slow_contrast_db)));
        m.insert("slow_thresh_db".into(), opt_round1(Some(self.slow_thresh_db)));
        m.insert("band_restored".into(), json!(self.band_restored));
        m.insert(
            "band".into(),
            match &self.band_key {
                Some(b) => json!(b),
                None => JsonValue::Null,
            },
        );
        m.insert("crest_db".into(), opt_round1(Some(self.last_crest_db)));
        m.insert("impulsive_static".into(), json!(self.last_static));
        m
    }

    /// Full `busy_levels` snapshot matching Python's `rig_io.busy_levels()`.
    pub fn busy_levels_snapshot(&self) -> BusyLevelsSnapshot {
        let mut fields = BTreeMap::new();
        fields.insert("in_band_dbfs".into(), opt_round1(Some(self.last_total_db)));
        fields.insert("floor_dbfs".into(), opt_round1(self.noise_floor_db));
        fields.insert("tonal_db".into(), opt_round1(Some(self.last_tonal_db)));
        fields.insert("peak_db".into(), opt_round1(Some(self.last_peak_db)));
        fields.insert(
            "wideband_thresh_db".into(),
            opt_round1(Some(self.wideband_thresh_db)),
        );
        fields.insert(
            "tonal_thresh_db".into(),
            opt_round1(Some(self.tonal_thresh_db)),
        );
        fields.insert(
            "startup_tonal_thresh_db".into(),
            opt_round1(Some(self.startup_tonal_thresh_db)),
        );
        fields.insert(
            "peak_thresh_db".into(),
            opt_round1(Some(self.peak_thresh_db)),
        );
        fields.insert("branch".into(), json!(self.last_branch));
        let mut bm = JsonMap::new();
        for (k, &v) in &self.last_branch_margins {
            bm.insert(k.clone(), json!(round1(v)));
        }
        fields.insert("branch_margins_db".into(), JsonValue::Object(bm));
        let vote_sum = self.votes.iter().filter(|&&b| b).count();
        fields.insert(
            "votes".into(),
            json!(format!("{vote_sum}/{}", self.votes_window)),
        );
        fields.insert("votes_needed".into(), json!(self.votes_needed));
        for (k, v) in self.adaptive_levels() {
            fields.insert(k, v);
        }
        fields.insert("inputs".into(), JsonValue::Object(self.last_inputs.clone()));
        fields.insert(
            "assert_inputs".into(),
            JsonValue::Object(self.last_assert_inputs.clone()),
        );
        fields.insert(
            "release_inputs".into(),
            JsonValue::Object(self.last_release_inputs.clone()),
        );
        BusyLevelsSnapshot { fields }
    }

    /// Feed 48 kHz mono float64 samples; returns current channel-busy state.
    pub fn push(&mut self, chunk: &[f64]) -> bool {
        if chunk.is_empty() {
            return self.busy;
        }
        self.buf.extend_from_slice(chunk);
        while self.buf.len() >= self.n_fft {
            let frame: Vec<f64> = self.buf[..self.n_fft].to_vec();
            self.buf.drain(..self.hop);
            self.samples_seen += self.hop as u64;
            self.hop_count += 1;
            let now_s = (self.samples_seen as f64) / self.fs_audio;
            self.process_frame(&frame, now_s);
        }
        self.busy
    }

    /// Exclude an audio sub-band (e.g. `Some((2480.0, 2720.0))` for `OHFD` in Narrow QSO mode)
    /// from every BUSY branch while preserving the learned noise-floor history.
    pub fn set_exclude_band_hz(&mut self, band_hz: Option<(f64, f64)>) {
        let norm = band_hz.and_then(|(lo, hi)| {
            if lo.is_finite() && hi.is_finite() && hi > lo {
                Some((lo, hi))
            } else {
                None
            }
        });
        if self.exclude_band_hz == norm {
            return;
        }
        self.exclude_band_hz = norm;
        let df_main = self.fs_audio / (self.n_fft as f64);
        let mut mask = vec![false; self.n_subbands];
        if let Some((ex_lo, ex_hi)) = norm {
            for (sb, chunk_idxs) in self.band_idxs.chunks_exact(self.subband_bins).enumerate() {
                let f_lo = (chunk_idxs[0] as f64) * df_main - 0.5 * df_main;
                let f_hi = (chunk_idxs[chunk_idxs.len() - 1] as f64) * df_main + 0.5 * df_main;
                if f_hi >= ex_lo && f_lo <= ex_hi {
                    mask[sb] = true;
                }
            }
            // Safety: never mask out every subband.
            if mask.iter().all(|&m| m) {
                mask.fill(false);
            }
        }
        self.excluded_mask = mask;
        self.slow_bin_sub.clear();
        self.slow_ema = None;
        self.clear_busy_hang();
        if self.hist_len > 0 {
            self.recompute_floor();
        } else {
            for (a, &ex) in self.active_mask.iter_mut().zip(self.excluded_mask.iter()) {
                *a = !ex;
            }
        }
    }

    fn recompute_floor(&mut self) {
        let rows = self.hist_len;
        let cols = self.n_subbands;
        let mut sf = vec![0.0_f64; cols];
        let mut col_buf = Vec::with_capacity(rows);
        for (c, sf_slot) in sf.iter_mut().enumerate().take(cols) {
            col_buf.clear();
            for r in 0..rows {
                col_buf.push(self.sub_hist[r * cols + c] as f64);
            }
            col_buf.sort_by(|a, b| a.total_cmp(b));
            let med = percentile_sorted(&col_buf, 50.0);
            *sf_slot = 10.0 * (med + 1e-18).log10();
        }
        let mut sorted_sf: Vec<f64> = sf
            .iter()
            .enumerate()
            .filter_map(|(c, &v)| if !self.excluded_mask[c] { Some(v) } else { None })
            .collect();
        if sorted_sf.is_empty() {
            sorted_sf = sf.clone();
        }
        sorted_sf.sort_by(|a, b| a.total_cmp(b));
        let ref_idx = sorted_sf.len().saturating_sub(4);
        let passband_ref_db = sorted_sf[ref_idx];
        let mut active = vec![false; cols];
        let mut any_active = false;
        for c in 0..cols {
            if !self.excluded_mask[c] && sf[c] >= passband_ref_db - self.stopband_db {
                active[c] = true;
                any_active = true;
            }
        }
        if !any_active {
            for (c, slot) in active.iter_mut().enumerate().take(cols) {
                *slot = !self.excluded_mask[c];
            }
        }
        let mut active_totals = Vec::with_capacity(rows);
        for r in 0..rows {
            let mut sum = 0.0_f64;
            for (c, &is_act) in active.iter().enumerate().take(cols) {
                if is_act {
                    sum += self.sub_hist[r * cols + c] as f64;
                }
            }
            active_totals.push(sum);
        }
        active_totals.sort_by(|a, b| a.total_cmp(b));
        let p30 = percentile_sorted(&active_totals, 30.0);
        self.sub_floor_db = Some(sf);
        self.active_mask = active;
        self.noise_floor_db = Some(10.0 * (p30 + 1e-18).log10());
    }

    fn update_background(&mut self, shape_db: &[f64]) {
        for (a, &s) in self.shape_acc.iter_mut().zip(shape_db.iter()) {
            *a += s;
        }
        self.shape_acc_n += 1;
        if self.shape_acc_n < self.hops_per_sec {
            return;
        }
        let inv = 1.0 / (self.shape_acc_n as f64);
        let mean_row: Vec<f64> = self.shape_acc.iter().map(|&v| v * inv).collect();
        self.shape_hist.push(mean_row);
        self.shape_acc.fill(0.0);
        self.shape_acc_n = 0;
        if self.shape_hist.len() > self.background_len {
            self.shape_hist.remove(0);
        }
        if self.shape_hist.len() >= self.background_len {
            let mut col = Vec::with_capacity(self.shape_hist.len());
            for c in 0..self.n_subbands {
                col.clear();
                for row in &self.shape_hist {
                    col.push(row[c]);
                }
                col.sort_by(|a, b| a.total_cmp(b));
                self.background_db[c] = percentile_sorted(&col, 10.0).max(0.0);
            }
        }
    }

    fn ensure_slow_tables(&mut self, spec_len: usize) {
        if self.slow_nb_len == spec_len && !self.slow_bins.is_empty() {
            return;
        }
        let n_long = 2 * (spec_len - 1);
        let df = self.fs_audio / (n_long as f64);
        let lo = ((47.0 / df).round() as isize).max(1);
        let hi = ((187.0 / df).round() as isize).max(2);
        let mut bins = Vec::new();
        for k in 0..spec_len {
            let f = (k as f64) * df;
            if (150.0..=2650.0).contains(&f) {
                bins.push(k);
            }
        }
        let mut nb_lo = Vec::with_capacity(bins.len());
        let mut nb_hi = Vec::with_capacity(bins.len());
        for &i in &bins {
            let mut left = Vec::new();
            let mut right = Vec::new();
            for d in lo..=hi {
                let il = i as isize - d;
                if il >= 0 && (il as usize) < spec_len {
                    left.push(il as usize);
                }
                let ir = i as isize + d;
                if ir >= 0 && (ir as usize) < spec_len {
                    right.push(ir as usize);
                }
            }
            nb_lo.push(left);
            nb_hi.push(right);
        }
        self.slow_bins = bins;
        self.slow_nb_lo = nb_lo;
        self.slow_nb_hi = nb_hi;
        self.slow_nb_len = spec_len;
        self.slow_bin_sub.clear();
        self.slow_ema = None;
    }

    fn slow_excluded_bins(&mut self) -> Vec<bool> {
        if self.slow_bin_sub.len() != self.slow_bins.len() {
            let df_slow = self.fs_audio / (2.0 * ((self.slow_nb_len - 1) as f64));
            let df_main = self.fs_audio / (self.n_fft as f64);
            let sub_lo0 = (self.band_idxs[0] as f64) * df_main - 0.5 * df_main;
            let width = (self.subband_bins as f64) * df_main;
            self.slow_bin_sub = self
                .slow_bins
                .iter()
                .map(|&b| {
                    let f_slow = (b as f64) * df_slow;
                    let k = ((f_slow - sub_lo0) / width).floor() as i32;
                    if k >= 0 && (k as usize) < self.n_subbands {
                        k
                    } else {
                        -1
                    }
                })
                .collect();
        }
        self.slow_bin_sub
            .iter()
            .map(|&k| {
                if k < 0 {
                    true
                } else {
                    let ku = (k as usize).min(self.n_subbands - 1);
                    !self.active_mask[ku] || self.excluded_mask[ku] || self.birdie[ku]
                }
            })
            .collect()
    }

    fn contrast3(&self, spec: &[f64]) -> Vec<f64> {
        let db: Vec<f64> = spec.iter().map(|&v| 10.0 * (v + 1e-20).log10()).collect();
        let n_b = self.slow_bins.len();
        let mut ref_db = vec![f64::NEG_INFINITY; n_b];
        let mut tmp = Vec::with_capacity(16);
        for (q, ref_slot) in ref_db.iter_mut().enumerate().take(n_b) {
            let mut r = f64::NEG_INFINITY;
            for nb in [&self.slow_nb_lo[q], &self.slow_nb_hi[q]] {
                if !nb.is_empty() {
                    tmp.clear();
                    for &idx in nb {
                        let v = db[idx];
                        if v.is_finite() {
                            tmp.push(v);
                        }
                    }
                    if !tmp.is_empty() {
                        tmp.sort_by(|a, b| a.total_cmp(b));
                        let m = percentile_sorted(&tmp, 50.0);
                        if m > r {
                            r = m;
                        }
                    }
                }
            }
            *ref_slot = r;
        }
        let lin: Vec<f64> = self.slow_bins.iter().map(|&i| spec[i]).collect();
        let mut out = vec![f64::NEG_INFINITY; n_b];
        for q in 0..n_b {
            let c1 = db[self.slow_bins[q]] - ref_db[q];
            let c_best = if n_b >= 3 {
                let left = if q > 0 { lin[q - 1] } else { 0.0 };
                let right = if q + 1 < n_b { lin[q + 1] } else { 0.0 };
                let m3 = (left + lin[q] + right) / 3.0;
                let c3 = 10.0 * (m3 + 1e-20).log10() - ref_db[q];
                c1.max(c3)
            } else {
                c1
            };
            out[q] = if c_best.is_finite() {
                c_best
            } else {
                f64::NEG_INFINITY
            };
        }
        out
    }

    fn update_slow_contrast(&mut self, pwr: &[f64]) {
        let p: Vec<f64> = pwr
            .iter()
            .map(|&v| if v.is_finite() { v } else { 0.0 })
            .collect();
        self.ensure_slow_tables(p.len());
        let tot: f64 = self.slow_bins.iter().map(|&i| p[i]).sum();
        self.slow_tot_hist.push(tot);
        if self.slow_tot_hist.len() > 24 {
            self.slow_tot_hist.remove(0);
        }
        let jump = self.slow_tot_hist.len() >= 8 && tot > 2.0 * median_slice(&self.slow_tot_hist);
        let impulsive = jump || self.slow_after_impulse;
        self.slow_after_impulse = jump;
        if !impulsive {
            self.slow_short.push(p.clone());
            if self.slow_short.len() > 5 {
                self.slow_short.remove(0);
            }
        }
        if self.slow_ema.is_none() {
            if impulsive {
                return;
            }
            self.slow_ema = Some(p);
            self.slow_hops = 0;
        } else if !impulsive {
            let a = 1.0 - (-self.hop_sec / self.slow_avg_sec.max(self.hop_sec)).exp();
            if let Some(ref mut ema) = self.slow_ema {
                for (e, &pv) in ema.iter_mut().zip(p.iter()) {
                    *e += a * (pv - *e);
                }
            }
        }
        self.slow_hops += 1;
        let ema_clone = self.slow_ema.clone().unwrap();
        let mut c = self.contrast3(&ema_clone);
        let excl = self.slow_excluded_bins();
        for (cv, &ex) in c.iter_mut().zip(excl.iter()) {
            if ex {
                *cv = f64::NEG_INFINITY;
            }
        }
        if (self.slow_hops as f64) * self.hop_sec >= 3.0 * self.slow_avg_sec {
            let thresh = self.slow_thresh_db;
            let init_thresh = self.slow_max_db + self.threshold_offset_db;
            let need_init = self
                .slow_bg_ema
                .as_ref()
                .is_none_or(|v| v.len() != c.len());
            if need_init {
                let bg: Vec<f64> = c
                    .iter()
                    .map(|&cv| if cv >= init_thresh { 1.0 } else { 0.0 })
                    .collect();
                self.slow_bg_ema = Some(bg);
            } else if let Some(ref mut bg) = self.slow_bg_ema {
                let a_bg = 1.0 - (-self.hop_sec / self.slow_bg_sec.max(1.0)).exp();
                for (b, &cv) in bg.iter_mut().zip(c.iter()) {
                    let hot = if cv >= thresh { 1.0 } else { 0.0 };
                    *b += a_bg * (hot - *b);
                }
            }
            if let Some(ref bg) = self.slow_bg_ema {
                for (cv, &b) in c.iter_mut().zip(bg.iter()) {
                    if b > 0.9 {
                        *cv = f64::NEG_INFINITY;
                    }
                }
            }
        }
        let mut best_k = 0usize;
        let mut best_val = f64::NEG_INFINITY;
        for (k, &v) in c.iter().enumerate() {
            if v > best_val {
                best_val = v;
                best_k = k;
            }
        }
        self.slow_contrast_db = if best_val.is_finite() { best_val } else { 0.0 };
        self.slow_confirm_contrast_db = 0.0;
        if !self.slow_short.is_empty() {
            let n_s = self.slow_short.len() as f64;
            let spec_len = self.slow_short[0].len();
            let mut mean_spec = vec![0.0_f64; spec_len];
            for row in &self.slow_short {
                for (m, &v) in mean_spec.iter_mut().zip(row.iter()) {
                    *m += v;
                }
            }
            for m in &mut mean_spec {
                *m /= n_s;
            }
            let cs = self.contrast3(&mean_spec);
            let lo = best_k.saturating_sub(1);
            let hi = (best_k + 2).min(cs.len());
            let mut v_max = f64::NEG_INFINITY;
            for &v in &cs[lo..hi] {
                if v > v_max {
                    v_max = v;
                }
            }
            self.slow_confirm_contrast_db = if v_max.is_finite() { v_max } else { 0.0 };
        }
    }

    fn process_frame(&mut self, frame: &[f64], now_s: f64) {
        if let Some(init_b) = self.initial_band.take() {
            if self.band_key.is_none() {
                self.band_key = Some(init_b);
            }
        }
        if self.adaptive_reset_pending {
            self.reset_adaptive_now();
        }
        if self.pending_sensitivity.is_some() {
            self.apply_sensitivity_now();
        }

        // fix11: 5 ms block-energy crest & 50 ms sustained-energy exemption
        if self.static_crest_db > 0.0 {
            let new_slice = &frame[frame.len() - self.hop..];
            let blk = ((0.005 * self.fs_audio).round() as usize).max(16);
            let nb = new_slice.len() / blk;
            if nb > 0 {
                for b in 0..nb {
                    let mut sum_sq = 0.0_f64;
                    for &raw in &new_slice[b * blk..(b + 1) * blk] {
                        let v = if raw.is_finite() { raw } else { 0.0 };
                        sum_sq += v * v;
                    }
                    let blk_e = sum_sq / (blk as f64);
                    // Ignore exact-zero / muted blocks (e.g. TX blanking) so p20 never collapses
                    // to 0.0 and spikes `crest_db` to ~160 dB right after unkeying.
                    if blk_e > 1e-18 {
                        self.blk_hist.push(blk_e);
                    }
                }
                let keep = ((0.5_f64 / 0.005_f64).round() as usize).max(8);
                if self.blk_hist.len() > keep {
                    let excess = self.blk_hist.len() - keep;
                    self.blk_hist.drain(..excess);
                }
                if self.blk_hist.len() >= keep / 2 {
                    let mut sorted = self.blk_hist.clone();
                    sorted.sort_by(|a, b| a.total_cmp(b));
                    let hi_e = percentile_sorted(&sorted, 95.0);
                    let lo_e = percentile_sorted(&sorted, 20.0);
                    let long_crest = 10.0 * ((hi_e + 1e-20) / (lo_e + 1e-20)).log10();
                    self.last_crest_db = long_crest;

                    let ns = ((self.static_sustain_sec / 0.005).round() as usize).max(2);
                    if self.blk_hist.len() >= ns {
                        let tail = &self.blk_hist[self.blk_hist.len() - ns..];
                        let thresh = lo_e * 10.0_f64.powf(self.static_sustain_db / 10.0);
                        let count_ge = tail.iter().filter(|&&v| v >= thresh).count();
                        self.last_sustained =
                            (count_ge as f64) / (tail.len() as f64) >= self.static_sustain_frac;
                    } else {
                        self.last_sustained = false;
                    }
                }
            }
        }

        // Main 2048-pt Hann RFFT
        let mut fft_in: Vec<f64> = frame
            .iter()
            .zip(self.window.iter())
            .map(|(&s, &w)| (if s.is_finite() { s } else { 0.0 }) * w)
            .collect();
        let mut fft_out = self.fft_main.make_output_vec();
        let mut scratch = self.fft_main.make_scratch_vec();
        let _ = self
            .fft_main
            .process_with_scratch(&mut fft_in, &mut fft_out, &mut scratch);
        let denom = self.win_norm.max(1e-18);
        let mut raw_total_pwr = 0.0_f64;
        let mut sub_pwr = vec![0.0_f64; self.n_subbands];
        for (sb, chunk_idxs) in self.band_idxs.chunks_exact(self.subband_bins).enumerate() {
            let mut acc = 0.0_f64;
            for &k in chunk_idxs {
                let c = fft_out[k];
                let p = (c.re * c.re + c.im * c.im) / denom;
                acc += p;
            }
            sub_pwr[sb] = acc;
            if !self.excluded_mask[sb] {
                raw_total_pwr += acc;
            }
        }
        let raw_total_db = 10.0 * (raw_total_pwr + 1e-18).log10();
        self.last_total_db = raw_total_db;

        // 1. Digital silence / post-TX codec mute: never drag noise floor down!
        if raw_total_db < self.min_signal_db {
            self.agc_settle_until = self.agc_settle_until.max(now_s + 0.40);
            self.prev_raw_total_db = None;
            self.votes.push(false);
            if self.votes.len() > self.votes_window {
                self.votes.remove(0);
            }
            self.hot_run = self.hot_run.saturating_sub(1);
            self.frame_strong = false;
            if self.busy && (now_s - self.last_busy_sec) >= self.hang_sec {
                self.busy = false;
            }
            return;
        }

        // Falling-edge AGC ducking guard
        if let Some(prev) = self.prev_raw_total_db {
            if (prev - raw_total_db) >= 6.0 {
                self.agc_settle_until = self.agc_settle_until.max(now_s + self.agc_settle_sec);
            }
        }
        self.prev_raw_total_db = Some(raw_total_db);

        // 2. Sub-band spectrum & slow contrast branch
        let sub_db: Vec<f64> = sub_pwr
            .iter()
            .map(|&p| 10.0 * (p + 1e-18).log10())
            .collect();
        if self.slow_contrast {
            let fr: Vec<f64> = frame
                .iter()
                .map(|&s| if s.is_finite() { s } else { 0.0 })
                .collect();
            let prev = self.slow_prev_frame.replace(fr.clone());
            if let Some(prev_f) = prev {
                if prev_f.len() == fr.len() {
                    let mut long_in = Vec::with_capacity(self.n_fft + self.hop);
                    for (i, &v) in prev_f[..self.hop].iter().enumerate() {
                        long_in.push(v * self.slow_win[i]);
                    }
                    for (i, &v) in fr.iter().enumerate() {
                        long_in.push(v * self.slow_win[self.hop + i]);
                    }
                    let mut slow_out = self.fft_slow.make_output_vec();
                    let mut slow_scratch = self.fft_slow.make_scratch_vec();
                    let _ = self.fft_slow.process_with_scratch(
                        &mut long_in,
                        &mut slow_out,
                        &mut slow_scratch,
                    );
                    let lp: Vec<f64> = slow_out.iter().map(|c| c.norm_sqr()).collect();
                    self.update_slow_contrast(&lp);
                }
            }
        }

        // Birdie tracker
        let act_sub_db: Vec<f64> = sub_db
            .iter()
            .zip(self.active_mask.iter())
            .zip(self.excluded_mask.iter())
            .filter_map(|((&v, &m), &ex)| if m && !ex { Some(v) } else { None })
            .collect();
        let act_med_db = median_slice(&act_sub_db);

        if !self.sub_ema_init {
            self.sub_ema_db.copy_from_slice(&sub_db);
            self.sub_ema_init = true;
        } else {
            let mut stay_const = vec![false; self.n_subbands];
            let mut stay_count = 0usize;
            let mut stable_vec = vec![false; self.n_subbands];
            for i in 0..self.n_subbands {
                let elevated = sub_db[i] >= act_med_db + 6.0;
                let stable = (sub_db[i] - self.sub_ema_db[i]).abs() <= 3.0;
                stable_vec[i] = stable;
                if elevated && stable {
                    stay_const[i] = true;
                    stay_count += 1;
                }
            }
            if stay_count > 6 {
                stay_const.fill(false);
            }
            let cap = self.birdie_hops + self.birdie_hops / 4;
            for i in 0..self.n_subbands {
                let delta = if stay_const[i] { 1 } else { -8 };
                self.sub_const_hops[i] = (self.sub_const_hops[i] + delta).clamp(0, cap);
                if stable_vec[i] {
                    self.sub_ema_db[i] = 0.95 * self.sub_ema_db[i] + 0.05 * sub_db[i];
                } else {
                    self.sub_ema_db[i] = sub_db[i];
                }
            }
        }

        for i in 0..self.n_subbands {
            self.birdie[i] = self.sub_const_hops[i] >= self.birdie_hops
                || (self.birdie[i] && self.sub_const_hops[i] >= self.birdie_hops / 3);
        }
        let mut birdie_mask = self.birdie.clone();
        let very_strong: Vec<bool> = (0..self.n_subbands)
            .map(|i| self.birdie[i] && sub_db[i] >= act_med_db + 25.0)
            .collect();
        for (dist, src) in [(1usize, &self.birdie), (2usize, &very_strong)] {
            for i in dist..self.n_subbands {
                if src[i - dist] {
                    birdie_mask[i] = true;
                }
            }
            for i in 0..self.n_subbands.saturating_sub(dist) {
                if src[i + dist] {
                    birdie_mask[i] = true;
                }
            }
        }

        // 3. Tonal / peak / wideband detection
        let mut evidence_busy = false;
        let mut wide_margin_db = f64::NAN;
        let tonal_db: f64;
        let peak_db: f64;
        let mut tonal_busy: bool;
        let mut wide_busy: bool;
        let mut agc_ducked = false;
        let mut eff_total_db_opt = None;
        let mut eff_floor_db_opt = None;

        if self.sub_floor_db.is_none() {
            let mut sorted_sub = sub_db.clone();
            sorted_sub.sort_by(|a, b| a.total_cmp(b));
            let ref_i = sorted_sub.len().saturating_sub(5);
            tonal_db = sorted_sub[sorted_sub.len() - 1] - sorted_sub[ref_i];
            peak_db = 0.0;
            tonal_busy = tonal_db >= self.startup_tonal_thresh_db;
            wide_busy = false;
        } else {
            let sub_floor = self.sub_floor_db.as_ref().unwrap().clone();
            let mut non_birdie_active: Vec<bool> = (0..self.n_subbands)
                .map(|i| self.active_mask[i] && !self.excluded_mask[i] && !birdie_mask[i])
                .collect();
            if !non_birdie_active.iter().any(|&v| v) {
                non_birdie_active = (0..self.n_subbands)
                    .map(|i| self.active_mask[i] && !self.excluded_mask[i])
                    .collect();
            }
            let nba_idx: Vec<usize> = non_birdie_active
                .iter()
                .enumerate()
                .filter_map(|(i, &m)| if m { Some(i) } else { None })
                .collect();
            let delta_sub: Vec<f64> = nba_idx.iter().map(|&i| sub_db[i] - sub_floor[i]).collect();
            let med_delta = median_slice(&delta_sub);
            let rel_delta_sub: Vec<f64> = delta_sub.iter().map(|&d| d - med_delta).collect();

            self.recent_pwr.push(sub_pwr.clone());
            if self.recent_pwr.len() > 8 {
                self.recent_pwr.remove(0);
            }
            let recent_rows: Vec<&Vec<f64>> = if self.adaptive && self.recent_pwr.len() >= 4 {
                let tots: Vec<f64> = self
                    .recent_pwr
                    .iter()
                    .map(|r| r.iter().sum::<f64>())
                    .collect();
                let med_tot = median_slice(&tots);
                let kept: Vec<&Vec<f64>> = self
                    .recent_pwr
                    .iter()
                    .zip(tots.iter())
                    .filter_map(|(r, &t)| if t <= 4.0 * med_tot { Some(r) } else { None })
                    .collect();
                if kept.is_empty() {
                    self.recent_pwr.iter().collect()
                } else {
                    kept
                }
            } else {
                self.recent_pwr.iter().collect()
            };
            let n_rec = recent_rows.len() as f64;
            let mut avg_db = vec![0.0_f64; self.n_subbands];
            for c in 0..self.n_subbands {
                let m = recent_rows.iter().map(|r| r[c]).sum::<f64>() / n_rec;
                avg_db[c] = 10.0 * (m + 1e-18).log10();
            }
            let nba_avg: Vec<f64> = nba_idx.iter().map(|&i| avg_db[i]).collect();
            let med_avg = median_slice(&nba_avg);
            let shape_db: Vec<f64> = avg_db.iter().map(|&v| v - med_avg).collect();
            let excess: Vec<f64> = (0..self.n_subbands)
                .map(|i| {
                    if non_birdie_active[i] {
                        shape_db[i] - self.background_db[i]
                    } else {
                        f64::NEG_INFINITY
                    }
                })
                .collect();
            let mut peak_idx = 0usize;
            let mut best_peak = f64::NEG_INFINITY;
            for (i, &v) in excess.iter().enumerate() {
                if v > best_peak {
                    best_peak = v;
                    peak_idx = i;
                }
            }
            peak_db = best_peak;
            self.update_background(&shape_db);

            let mut tonal_pos = 0usize;
            let mut best_tonal = f64::NEG_INFINITY;
            for (pos, &v) in rel_delta_sub.iter().enumerate() {
                if v > best_tonal {
                    best_tonal = v;
                    tonal_pos = pos;
                }
            }
            tonal_db = best_tonal;
            let tonal_idx = nba_idx[tonal_pos];
            tonal_busy = tonal_db >= self.tonal_thresh_db || peak_db >= self.peak_thresh_db;

            // Wideband total power inside active non-birdie passband
            let eff_pwr_sum: f64 = nba_idx.iter().map(|&i| sub_pwr[i]).sum();
            let eff_total_db = 10.0 * (eff_pwr_sum + 1e-18).log10();
            let any_active_birdie = (0..self.n_subbands)
                .any(|i| birdie_mask[i] && self.active_mask[i] && !self.excluded_mask[i]);
            let eff_floor_db = if any_active_birdie {
                let mut nb_totals = Vec::with_capacity(self.hist_len);
                for r in 0..self.hist_len {
                    let mut s = 0.0_f64;
                    for &c in &nba_idx {
                        s += self.sub_hist[r * self.n_subbands + c] as f64;
                    }
                    nb_totals.push(s);
                }
                nb_totals.sort_by(|a, b| a.total_cmp(b));
                10.0 * (percentile_sorted(&nb_totals, 30.0) + 1e-18).log10()
            } else {
                self.noise_floor_db.unwrap_or(-120.0)
            };
            eff_total_db_opt = Some(eff_total_db);
            eff_floor_db_opt = Some(eff_floor_db);
            wide_margin_db = eff_total_db - (eff_floor_db + self.wideband_thresh_db);

            let impulsive_static = self.static_crest_db > 0.0
                && self.last_crest_db >= self.static_crest_db
                && !self.last_sustained;
            wide_busy = wide_margin_db >= 0.0;
            let broadband_hop = if delta_sub.is_empty() {
                false
            } else {
                let up = delta_sub.iter().filter(|&&d| d >= 6.0).count();
                (up as f64) / (delta_sub.len() as f64) >= self.static_broadband_frac
            };
            self.last_static = false;
            if impulsive_static && (wide_busy || (tonal_busy && broadband_hop)) {
                self.last_static = true;
                wide_busy = false;
                if broadband_hop {
                    tonal_busy = false;
                }
            }

            if eff_total_db >= eff_floor_db + 8.0 {
                self.was_strong_until = self.was_strong_until.max(now_s + self.agc_settle_sec);
            }
            agc_ducked = now_s < self.was_strong_until && eff_total_db < eff_floor_db + 1.0;

            let evidence = if self.adaptive {
                let lc = Self::local_contrast_db(&excess, peak_idx);
                self.signal_evidence(now_s, peak_idx, lc, tonal_idx, tonal_db)
            } else {
                false
            };

            if self.adaptive
                && !evidence
                && !wide_busy
                && !agc_ducked
                && now_s >= self.agc_settle_until
                && eff_total_db < eff_floor_db + 3.0
            {
                self.tonal_stat.add(tonal_db);
                self.peak_stat.add(peak_db);
                self.note_admitted(now_s);
                if self.slow_contrast
                    && (self.slow_hops as f64) * self.hop_sec >= 3.0 * self.slow_avg_sec
                    && (self.slow_med.is_none() || self.slow_contrast_db < self.slow_thresh_db)
                {
                    self.slow_stat.add(self.slow_contrast_db);
                }
            }
            if self.adaptive && self.hop_count.is_multiple_of(12) {
                self.update_adaptive_thresholds();
            }

            if self.evidence_trip
                && !tonal_busy
                && self.last_evidence_hit
                && (tonal_db >= self.tonal_base_db || peak_db >= self.peak_base_db)
            {
                tonal_busy = true;
                evidence_busy = true;
            }
        }

        self.last_tonal_db = tonal_db;
        self.last_peak_db = peak_db;

        let mut slow_busy = false;
        if self.slow_contrast && (self.slow_hops as f64) * self.hop_sec >= 3.0 * self.slow_avg_sec {
            if self.slow_stat.count() >= self.slow_stat.min_samples {
                if self.hop_count.is_multiple_of(12) || self.slow_med.is_none() {
                    let vals: Vec<f64> = self.slow_stat.ring[..self.slow_stat.n]
                        .iter()
                        .map(|&v| v as f64)
                        .collect();
                    let med = median_slice(&vals);
                    let abs_dev: Vec<f64> = vals.iter().map(|&v| (v - med).abs()).collect();
                    let mad = median_slice(&abs_dev);
                    self.slow_med = Some(med);
                    self.slow_mad = mad.max(0.05);
                }
                let med = self.slow_med.unwrap_or(0.0);
                let learned = med + self.slow_k_mad * self.slow_mad + self.threshold_offset_db;
                let lo_c = self.slow_min_db + self.threshold_offset_db;
                let hi_c = self.slow_max_db + self.threshold_offset_db;
                self.slow_thresh_db = learned.clamp(lo_c, hi_c);
            } else {
                self.slow_thresh_db = self.slow_max_db + self.threshold_offset_db;
            }
            let hot = self.slow_stat.count() >= self.slow_stat.min_samples
                && self.slow_contrast_db >= self.slow_thresh_db
                && self.slow_confirm_contrast_db >= self.slow_confirm_db;
            let delta_run = if hot { self.hop_sec } else { -self.hop_sec };
            self.slow_run = (self.slow_run + delta_run).clamp(0.0, self.slow_dwell_sec);
            slow_busy = hot && self.slow_run >= self.slow_dwell_sec - 1e-9;
        }
        self.last_slow_busy = slow_busy;
        self.last_wide_busy = wide_busy;
        self.last_tonal_busy = tonal_busy;

        let frame_busy = tonal_busy || wide_busy || slow_busy;
        self.frame_strong = tonal_db.is_finite()
            && peak_db.is_finite()
            && (tonal_db >= self.tonal_thresh_db + self.strong_margin_db
                || peak_db >= self.peak_thresh_db + self.strong_margin_db);

        let mut branches: Vec<&str> = Vec::new();
        let mut margins: BTreeMap<String, f64> = BTreeMap::new();
        if self.sub_floor_db.is_none() {
            if tonal_busy {
                branches.push("startup_tonal");
                margins.insert(
                    "startup_tonal".into(),
                    round1(tonal_db - self.startup_tonal_thresh_db),
                );
            }
        } else {
            if wide_busy {
                branches.push("wideband");
                if let (Some(et), Some(ef)) = (eff_total_db_opt, eff_floor_db_opt) {
                    margins.insert(
                        "wideband".into(),
                        round1(et - (ef + self.wideband_thresh_db)),
                    );
                }
            }
            if tonal_db >= self.tonal_thresh_db {
                branches.push("tonal");
                margins.insert("tonal".into(), round1(tonal_db - self.tonal_thresh_db));
            }
            if peak_db >= self.peak_thresh_db {
                branches.push("peak");
                margins.insert("peak".into(), round1(peak_db - self.peak_thresh_db));
            }
            if evidence_busy {
                branches.push("evidence");
                margins.insert(
                    "evidence".into(),
                    round1((tonal_db - self.tonal_base_db).max(peak_db - self.peak_base_db)),
                );
            }
            if slow_busy {
                branches.push("slow");
                margins.insert(
                    "slow".into(),
                    round1(self.slow_contrast_db - self.slow_thresh_db),
                );
            }
        }
        self.last_branch = branches.join("+");
        self.last_branch_margins = margins;

        let m_val = |a: f64, b: f64| -> JsonValue {
            let v = a - b;
            if v.is_finite() {
                json!(round1(v))
            } else {
                JsonValue::Null
            }
        };
        let mut inputs = JsonMap::new();
        inputs.insert(
            "tonal_margin_db".into(),
            m_val(tonal_db, self.tonal_thresh_db),
        );
        inputs.insert("peak_margin_db".into(), m_val(peak_db, self.peak_thresh_db));
        inputs.insert(
            "wideband_margin_db".into(),
            if self.sub_floor_db.is_none() {
                JsonValue::Null
            } else {
                m_val(wide_margin_db, 0.0)
            },
        );
        inputs.insert(
            "slow_margin_db".into(),
            m_val(self.slow_contrast_db, self.slow_thresh_db),
        );
        inputs.insert(
            "slow_confirm_db".into(),
            json!(round1(self.slow_confirm_contrast_db)),
        );
        inputs.insert("crest_db".into(), json!(round1(self.last_crest_db)));
        inputs.insert("impulsive_static".into(), json!(self.last_static));
        inputs.insert("evidence_hit".into(), json!(self.last_evidence_hit));
        inputs.insert("frame_busy".into(), json!(frame_busy));
        self.last_inputs = inputs;

        // 4. Update 35 s rolling per-subband floor history
        if self.sub_floor_db.is_none() {
            agc_ducked = false;
        }
        if now_s >= self.agc_settle_until && !agc_ducked {
            let row_off = self.hist_pos * self.n_subbands;
            for (c, &p) in sub_pwr.iter().enumerate() {
                self.sub_hist[row_off + c] = p as f32;
            }
            self.hist_pos = (self.hist_pos + 1) % self.max_floor_hops;
            if self.hist_len < self.max_floor_hops {
                self.hist_len += 1;
            }
            if self.hist_len >= 4
                && (self.sub_floor_db.is_none()
                    || self.hist_len <= 24
                    || self.hop_count.is_multiple_of(12))
            {
                self.recompute_floor();
            }
        }

        // 5. Multi-hop persistence + dwell + impulsive/full hang timer
        self.votes.push(frame_busy);
        if self.votes.len() > self.votes_window {
            self.votes.remove(0);
        }

        let was_busy = self.busy;
        if frame_busy {
            let wide_only = self.last_wide_busy
                && !self.last_tonal_busy
                && !self.last_slow_busy
                && self.last_crest_db >= self.wide_impulse_crest_db
                && !self.last_sustained;
            if !wide_only {
                self.last_nonimp_hot_sec = now_s;
            }
        }
        let vote_sum = self.votes.iter().filter(|&&b| b).count();
        if vote_sum >= self.votes_needed {
            self.hot_run = (self.hot_run + 1).min(self.dwell_hops + 1);
            if self.busy || self.frame_strong || self.hot_run >= self.dwell_hops {
                if !self.busy {
                    self.busy_since_sec = now_s;
                }
                self.busy = true;
                self.last_busy_sec = now_s;
            }
        } else {
            self.hot_run = self.hot_run.saturating_sub(1);
            if self.busy {
                let window_sec = (self.votes_window as f64) * self.hop_sec + self.assert_dwell_sec;
                let impulsive_only = self.last_nonimp_hot_sec < self.busy_since_sec - window_sec;
                let hang = if impulsive_only {
                    self.impulsive_hang_sec
                } else {
                    self.hang_sec
                };
                if (now_s - self.last_busy_sec) >= hang {
                    self.busy = false;
                }
            }
        }
        self.note_decision(was_busy, frame_busy);
    }
}

/// Format a one-line human-readable BUSY diagnostic summary matching Python `format_busy_levels()`.
pub fn format_busy_levels(levels: &BusyLevelsSnapshot) -> String {
    if levels.fields.is_empty() {
        return String::new();
    }
    let f = |key: &str| -> String {
        match levels.fields.get(key).and_then(JsonValue::as_f64) {
            Some(v) => format!("{v:.1}"),
            None => "n/a".to_owned(),
        }
    };
    let mut s = format!(
        " (in-band {} dBFS, floor {} dBFS, tonal +{} dB, peak +{} dB; thresholds wideband +{} dB, tonal +{} dB, peak +{} dB)",
        f("in_band_dbfs"),
        f("floor_dbfs"),
        f("tonal_db"),
        f("peak_db"),
        f("wideband_thresh_db"),
        f("tonal_thresh_db"),
        f("peak_thresh_db"),
    );
    if let Some(br) = levels.fields.get("branch").and_then(JsonValue::as_str) {
        if !br.is_empty() {
            let mut mparts = Vec::new();
            if let Some(obj) = levels
                .fields
                .get("branch_margins_db")
                .and_then(JsonValue::as_object)
            {
                for (k, v) in obj {
                    if let Some(val) = v.as_f64() {
                        mparts.push(format!("{k} {val:+.1} dB"));
                    }
                }
            }
            s.push_str(&format!("; branch {br} {}", mparts.join(", ")));
        }
    }
    if let Some(votes) = levels.fields.get("votes").and_then(JsonValue::as_str) {
        let need = levels
            .fields
            .get("votes_needed")
            .and_then(JsonValue::as_u64)
            .unwrap_or(5);
        s.push_str(&format!("; votes {votes} (need {need})"));
    }
    let adapt_ready = levels
        .fields
        .get("adapt_ready")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let adaptive = levels
        .fields
        .get("adaptive")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    if adapt_ready {
        s.push_str(&format!(
            "; learned noise baseline tonal +{} dB, peak +{} dB",
            f("tonal_learned_db"),
            f("peak_learned_db"),
        ));
    } else if adaptive {
        s.push_str("; thresholds still learning (fixed)");
    }
    if levels
        .fields
        .get("slow_thresh_db")
        .and_then(JsonValue::as_f64)
        .is_some()
    {
        s.push_str(&format!(
            "; slow {}/{} dB, crest {} dB",
            f("slow_contrast_db"),
            f("slow_thresh_db"),
            f("crest_db"),
        ));
        if let Some(band) = levels.fields.get("band").and_then(JsonValue::as_str) {
            if !band.is_empty() {
                s.push_str(&format!(", band {band}"));
            }
        }
    }
    if let Some(ai) = levels
        .fields
        .get("assert_inputs")
        .and_then(JsonValue::as_object)
    {
        if !ai.is_empty() {
            let tripped = ai
                .get("branch")
                .and_then(JsonValue::as_str)
                .filter(|b| !b.is_empty())
                .unwrap_or("?");
            s.push_str(&format!("; tripped by {tripped}"));
        }
    }
    s
}

// ---------------------------------------------------------------------------
// Offline WAV Replay (`ohf-modemd --busy-replay`)
// ---------------------------------------------------------------------------

/// Read a RIFF/WAVE file (PCM 16/24/32-bit or IEEE float 32-bit, mono or stereo averaged) into
/// mono `f64` samples in `[-1.0, 1.0]` plus sample rate (Hz).
pub fn read_wav_mono(path: &Path) -> Result<(Vec<f64>, u32), String> {
    let data = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return Err(format!("{}: not a RIFF/WAVE file", path.display()));
    }
    let mut pos = 12usize;
    let mut fmt: Option<(u16, u16, u32, u16)> = None;
    let mut raw: Option<&[u8]> = None;
    while pos + 8 <= data.len() {
        let cid = &data[pos..pos + 4];
        let size = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let body_start = pos + 8;
        let body_end = body_start.saturating_add(size).min(data.len());
        let body = &data[body_start..body_end];
        if cid == b"fmt " {
            if body.len() < 16 {
                return Err(format!("{}: truncated fmt chunk", path.display()));
            }
            let mut tag = u16::from_le_bytes(body[0..2].try_into().unwrap());
            let ch = u16::from_le_bytes(body[2..4].try_into().unwrap());
            let rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
            let bits = u16::from_le_bytes(body[14..16].try_into().unwrap());
            if ch == 0 || rate == 0 {
                return Err(format!(
                    "{}: bad channel count or sample rate",
                    path.display()
                ));
            }
            if tag == 0xFFFE && body.len() >= 26 {
                tag = u16::from_le_bytes(body[24..26].try_into().unwrap());
            }
            fmt = Some((tag, ch, rate, bits));
        } else if cid == b"data" {
            raw = if size == 0 || size == 0xFFFF_FFFF || body_start.saturating_add(size) > data.len()
            {
                Some(&data[body_start..])
            } else {
                Some(body)
            };
            break;
        }
        pos = body_start.saturating_add(size).saturating_add(size & 1);
    }
    let (tag, ch, rate, bits) = fmt.ok_or_else(|| format!("{}: missing fmt chunk", path.display()))?;
    let raw = raw.ok_or_else(|| format!("{}: missing data chunk", path.display()))?;
    let mut samples: Vec<f64> = match (tag, bits) {
        (3, 32) => raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| {
                let v = f32::from_le_bytes(b) as f64;
                if v.is_finite() { v } else { 0.0 }
            })
            .collect(),
        (1, 16) => raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| (i16::from_le_bytes(b) as f64) / 32768.0)
            .collect(),
        (1, 24) => raw
            .as_chunks::<3>()
            .0
            .iter()
            .map(|&b| {
                let mut v = (b[0] as i32) | ((b[1] as i32) << 8) | ((b[2] as i32) << 16);
                if v >= (1 << 23) {
                    v -= 1 << 24;
                }
                (v as f64) / ((1 << 23) as f64)
            })
            .collect(),
        (1, 32) => raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| (i32::from_le_bytes(b) as f64) / 2_147_483_648.0)
            .collect(),
        _ => {
            return Err(format!(
                "{}: unsupported WAV format tag {tag} / {bits} bits",
                path.display()
            ))
        }
    };
    if ch > 1 {
        let ch_u = ch as usize;
        let frames = samples.len() / ch_u;
        let mut mono = Vec::with_capacity(frames);
        for f in 0..frames {
            let mut sum = 0.0;
            for c in 0..ch_u {
                sum += samples[f * ch_u + c];
            }
            mono.push(sum / (ch_u as f64));
        }
        samples = mono;
    }
    Ok((samples, rate))
}

#[derive(Debug, Clone)]
pub struct BusyReplaySummary {
    pub duration_sec: f64,
    pub sensitivity: String,
    pub offset_db: f64,
    pub busy_share: f64,
    pub flips: usize,
    pub busy_stretches: usize,
    pub busy_stretch_median_sec: Option<f64>,
    pub clear_stretch_median_sec: Option<f64>,
    pub longest_clear_sec: Option<f64>,
    pub hot_share_by_branch: BTreeMap<String, f64>,
    pub final_tonal_thresh_db: f64,
    pub final_peak_thresh_db: f64,
    pub final_slow_thresh_db: f64,
    pub adapt_ready: bool,
    pub busy_share_per_minute: Vec<f64>,
}

/// Replay a receive buffer through [`ChannelBusyDetector`] hop by hop (matches `busy_replay.py`).
pub fn replay_busy(
    samples: &[f64],
    rate: u32,
    sensitivity: &str,
    offset_db: f64,
    band: Option<&str>,
    every_sec: f64,
) -> (BusyReplaySummary, Vec<JsonMap<String, JsonValue>>) {
    let fs = AUDIO_FS_HZ;
    let x: Vec<f64> = if rate != fs && !samples.is_empty() {
        let new_len = ((samples.len() as f64) * (fs as f64) / (rate as f64)) as usize;
        let mut out = Vec::with_capacity(new_len);
        for i in 0..new_len {
            let pos = (i as f64) * (rate as f64) / (fs as f64);
            let lo = (pos.floor() as usize).min(samples.len() - 1);
            let hi = (lo + 1).min(samples.len() - 1);
            let frac = pos - (lo as f64);
            out.push(samples[lo] * (1.0 - frac) + samples[hi] * frac);
        }
        out
    } else {
        samples.to_vec()
    };

    let bs = ohf_l2::busy_sensitivity_settings(sensitivity, offset_db)
        .unwrap_or_else(|| ohf_l2::busy_sensitivity_settings("normal", offset_db).unwrap());
    let cfg = BusyDetectorConfig {
        fs_audio: fs as f64,
        threshold_offset_db: bs.offset_db,
        votes_needed: bs.votes_needed,
        votes_window: bs.votes_window,
        ..BusyDetectorConfig::default()
    };
    let mut det = ChannelBusyDetector::new(cfg);
    if let Some(b) = band {
        if !b.is_empty() {
            det.request_band_context(Some(b), true);
        }
    }
    let hop = det.hop;
    let n = x.len() / hop;
    let mut busy = vec![false; n];
    let mut hot_by_branch: BTreeMap<String, usize> = BTreeMap::new();
    let mut rows = Vec::new();
    let mut next_row = 0.0_f64;

    const INPUT_KEYS: &[&str] = &[
        "tonal_margin_db",
        "peak_margin_db",
        "wideband_margin_db",
        "slow_margin_db",
        "slow_confirm_db",
        "crest_db",
        "impulsive_static",
        "evidence_hit",
    ];

    for i in 0..n {
        det.push(&x[i * hop..(i + 1) * hop]);
        busy[i] = det.is_busy();
        let frame_busy = det
            .last_inputs
            .get("frame_busy")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        if frame_busy {
            let br_s = if det.last_branch.is_empty() {
                "?"
            } else {
                det.last_branch.as_str()
            };
            for b in br_s.split('+') {
                *hot_by_branch.entry(b.to_owned()).or_insert(0) += 1;
            }
        }
        let t = ((i + 1) * hop) as f64 / (fs as f64);
        if t + 1e-9 >= next_row {
            next_row = t + every_sec.max(0.0);
            let mut row = JsonMap::new();
            row.insert("t_sec".into(), json!(round3(t)));
            row.insert("busy".into(), json!(if busy[i] { 1 } else { 0 }));
            row.insert("branch".into(), json!(det.last_branch));
            row.insert("in_band_dbfs".into(), json!(round1(det.last_total_db)));
            row.insert("floor_dbfs".into(), opt_round1(det.noise_floor_db()));
            row.insert("tonal_db".into(), json!(round1(det.last_tonal_db)));
            row.insert("tonal_thresh_db".into(), json!(round1(det.tonal_thresh_db)));
            row.insert("peak_db".into(), json!(round1(det.last_peak_db)));
            row.insert("peak_thresh_db".into(), json!(round1(det.peak_thresh_db)));
            row.insert(
                "slow_contrast_db".into(),
                json!(round1(det.slow_contrast_db)),
            );
            row.insert("slow_thresh_db".into(), json!(round1(det.slow_thresh_db)));
            for &k in INPUT_KEYS {
                row.insert(
                    k.into(),
                    det.last_inputs.get(k).cloned().unwrap_or(JsonValue::Null),
                );
            }
            row.insert("frame_busy".into(), json!(if frame_busy { 1 } else { 0 }));
            rows.push(row);
        }
    }

    let flips = if n > 1 {
        busy.windows(2).filter(|w| w[0] != w[1]).count()
    } else {
        0
    };
    let mut runs: Vec<(bool, usize)> = Vec::new();
    for &b in &busy {
        if let Some(last) = runs.last_mut() {
            if last.0 == b {
                last.1 += 1;
                continue;
            }
        }
        runs.push((b, 1));
    }
    let hop_sec = (hop as f64) / (fs as f64);
    let busy_runs: Vec<f64> = runs
        .iter()
        .filter(|r| r.0)
        .map(|r| (r.1 as f64) * hop_sec)
        .collect();
    let clear_runs: Vec<f64> = runs
        .iter()
        .filter(|r| !r.0)
        .map(|r| (r.1 as f64) * hop_sec)
        .collect();
    let med_opt = |v: &[f64]| -> Option<f64> {
        if v.is_empty() {
            None
        } else {
            Some(round2(median_slice(v)))
        }
    };
    let busy_count = busy.iter().filter(|&&b| b).count();
    let busy_share = if n > 0 {
        round4((busy_count as f64) / (n as f64))
    } else {
        0.0
    };
    let mut hot_share = BTreeMap::new();
    for (k, v) in hot_by_branch {
        hot_share.insert(k, round4((v as f64) / (n.max(1) as f64)));
    }
    let min_hops = ((60.0 / hop_sec) as usize).max(1);
    let mut per_min = Vec::new();
    let mut j = 0usize;
    while j < n {
        let end = (j + min_hops).min(n);
        let bc = busy[j..end].iter().filter(|&&b| b).count();
        per_min.push(round3((bc as f64) / ((end - j) as f64)));
        j = end;
    }

    let summary = BusyReplaySummary {
        duration_sec: round1((n as f64) * hop_sec),
        sensitivity: sensitivity.to_owned(),
        offset_db: bs.offset_db,
        busy_share,
        flips,
        busy_stretches: busy_runs.len(),
        busy_stretch_median_sec: med_opt(&busy_runs),
        clear_stretch_median_sec: med_opt(&clear_runs),
        longest_clear_sec: clear_runs
            .iter()
            .copied()
            .fold(None, |acc: Option<f64>, v| Some(acc.map_or(v, |a| a.max(v))))
            .map(round2),
        hot_share_by_branch: hot_share,
        final_tonal_thresh_db: round1(det.tonal_thresh_db),
        final_peak_thresh_db: round1(det.peak_thresh_db),
        final_slow_thresh_db: round1(det.slow_thresh_db),
        adapt_ready: det.adapt_ready,
        busy_share_per_minute: per_min,
    };
    (summary, rows)
}
