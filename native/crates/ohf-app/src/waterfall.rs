//! Lock-light ring buffer for high-refresh (60-240 Hz) spectrum, waterfall, meters & constellations.

use std::collections::VecDeque;
use crate::config::ColormapKind;
use ohf_proto::{u8_to_dbfs, AudioMeter, ConstellationFrame, FftRow, WaterfallTag, AUDIO_FS_HZ};

pub const WATERFALL_BINS: usize = 308;
pub const WATERFALL_HISTORY_ROWS: usize = 1024;
pub const MAX_WATERFALL_TAGS: usize = 64;

pub const OHFD_WF_BINS: usize = 256;
pub const OHFD_WF_HISTORY_ROWS: usize = 240; // 4 min @ 1 s/row, 8 min @ 2 s/row
pub const MAX_OHFD_WF_TAGS: usize = 48;

#[derive(Debug, Clone)]
pub struct StampedWaterfallTag {
    pub row_seq: u64,
    pub tag: WaterfallTag,
}

/// Holds the rolling waterfall image (`R8Unorm` row-major circular buffer), live smoothed
/// spectrum scope + peak-hold, audio meters, latest constellation, and burst overlay tags.
#[derive(Debug, Clone)]
pub struct WaterfallStore {
    pub n_bins: usize,
    pub history_rows: usize,
    pub fs_hz: u32,
    pub fft_size: u16,
    pub bin_start: u16,
    /// Flat circular buffer `[history_rows * n_bins]` in quantized 0.5 dB `u8` (`0 = -120 dBFS`).
    pub rows: Vec<u8>,
    /// Next row index (`0..history_rows`) to overwrite.
    pub write_row: usize,
    /// Total rows written since start — GPU renderer tracks `last_uploaded_seq` to upload ONLY delta rows!
    pub total_rows: u64,
    /// Exponentially smoothed live spectrum trace in dBFS (`len == n_bins`).
    pub spectrum_db: Vec<f32>,
    /// Slowly decaying peak-hold trace in dBFS (`len == n_bins`).
    pub peak_hold_db: Vec<f32>,
    /// Latest audio levels & state flags.
    pub rx_rms_dbfs: f32,
    pub rx_peak_dbfs: f32,
    pub tx_rms_dbfs: f32,
    pub tx_peak_dbfs: f32,
    pub state_flags: u8,
    /// Latest equalized constellation cloud.
    pub constellation: Option<ConstellationFrame>,
    /// Floating callsign/gear tags anchored to `row_seq`.
    pub tags: VecDeque<StampedWaterfallTag>,
    /// Rolling measured telemetry FPS estimate.
    pub measured_fps: f32,
    avg_dt_sec: f32,
    last_ts_us: u64,
}

impl Default for WaterfallStore {
    fn default() -> Self {
        Self::new(WATERFALL_BINS, WATERFALL_HISTORY_ROWS)
    }
}

impl WaterfallStore {
    pub fn new(n_bins: usize, history_rows: usize) -> Self {
        Self {
            n_bins,
            history_rows,
            fs_hz: AUDIO_FS_HZ,
            fft_size: 4096,
            bin_start: 0,
            rows: vec![0u8; n_bins * history_rows],
            write_row: 0,
            total_rows: 0,
            spectrum_db: vec![-115.0; n_bins],
            peak_hold_db: vec![-115.0; n_bins],
            rx_rms_dbfs: -120.0,
            rx_peak_dbfs: -120.0,
            tx_rms_dbfs: -120.0,
            tx_peak_dbfs: -120.0,
            state_flags: 0,
            constellation: None,
            tags: VecDeque::with_capacity(MAX_WATERFALL_TAGS),
            measured_fps: 0.0,
            avg_dt_sec: 0.0,
            last_ts_us: 0,
        }
    }

    pub fn hz_per_bin(&self) -> f32 {
        (self.fs_hz as f32) / (self.fft_size.max(1) as f32)
    }

    pub fn max_display_hz(&self) -> f32 {
        (self.bin_start as usize + self.n_bins) as f32 * self.hz_per_bin()
    }

    pub fn push_fft_row(&mut self, row: &FftRow, avg_alpha: f32) {
        if row.bins.is_empty() {
            return;
        }
        if row.bins.len() != self.n_bins {
            self.n_bins = row.bins.len();
            self.rows = vec![0u8; self.n_bins * self.history_rows];
            self.spectrum_db = vec![-115.0; self.n_bins];
            self.peak_hold_db = vec![-115.0; self.n_bins];
            self.write_row = 0;
        }
        self.fs_hz = row.fs_hz.max(8000);
        self.fft_size = row.fft_size.max(256);
        self.bin_start = row.bin_start;
        self.rx_rms_dbfs = row.rx_rms_dbfs;
        self.rx_peak_dbfs = row.rx_peak_dbfs;
        self.tx_rms_dbfs = row.tx_rms_dbfs;
        if row.tx_rms_dbfs <= -119.0 {
            self.tx_peak_dbfs = -120.0;
        }
        self.state_flags = row.state_flags;

        if self.last_ts_us > 0 && row.ts_us >= self.last_ts_us {
            let dt = (row.ts_us - self.last_ts_us) as f32 * 1e-6;
            if dt < 2.0 {
                // Smooth inter-frame period (dt) rather than instantaneous 1/dt:
                // averaging 1/dt severely overestimates FPS on bursty arrivals (#52).
                self.avg_dt_sec = if self.avg_dt_sec <= 0.0 {
                    dt.max(1e-4)
                } else {
                    self.avg_dt_sec * 0.92 + dt * 0.08
                };
                if self.avg_dt_sec >= 1e-4 {
                    self.measured_fps = 1.0 / self.avg_dt_sec;
                }
            }
        }
        self.last_ts_us = row.ts_us;

        let dst_off = self.write_row * self.n_bins;
        self.rows[dst_off..dst_off + self.n_bins].copy_from_slice(&row.bins);
        self.write_row = (self.write_row + 1) % self.history_rows;
        self.total_rows = self.total_rows.wrapping_add(1);

        let alpha = avg_alpha.clamp(0.05, 1.0);
        let peak_decay = 0.25_f32; // dB per frame gentle decay
        for (i, &b) in row.bins.iter().enumerate() {
            let db = u8_to_dbfs(b);
            self.spectrum_db[i] = self.spectrum_db[i] * (1.0 - alpha) + db * alpha;
            if db >= self.peak_hold_db[i] {
                self.peak_hold_db[i] = db;
            } else {
                self.peak_hold_db[i] = (self.peak_hold_db[i] - peak_decay).max(db);
            }
        }
    }

    pub fn push_audio_meter(&mut self, m: &AudioMeter) {
        self.rx_rms_dbfs = m.rx_rms_dbfs;
        self.rx_peak_dbfs = m.rx_peak_dbfs;
        self.tx_rms_dbfs = m.tx_rms_dbfs;
        self.tx_peak_dbfs = m.tx_peak_dbfs;
        self.state_flags = m.state_flags;
    }

    pub fn push_constellation(&mut self, c: ConstellationFrame) {
        self.constellation = Some(c);
    }

    pub fn push_tag(&mut self, tag: WaterfallTag) {
        if self.tags.len() >= MAX_WATERFALL_TAGS {
            self.tags.pop_front();
        }
        self.tags.push_back(StampedWaterfallTag {
            row_seq: self.total_rows,
            tag,
        });
    }

    pub fn reset_peak_hold(&mut self) {
        self.peak_hold_db.copy_from_slice(&self.spectrum_db);
    }

    /// Borrow a single row (`0..history_rows`) for incremental GPU texture upload.
    pub fn row_slice(&self, row_idx: usize) -> &[u8] {
        let off = (row_idx % self.history_rows) * self.n_bins;
        &self.rows[off..off + self.n_bins]
    }
}

/// Decoded callsign label anchored to a row in [`OhfdWaterfallStore`].
#[derive(Debug, Clone)]
pub struct StampedOhfdTag {
    pub row_seq: u64,
    pub carrier_hz: f32,
    pub bandwidth_hz: f32,
    pub label: String,
}

/// Slow-scrolling, fine-resolution zoomed waterfall store for the `OHFD30/60/120` sub-band
/// (default `256` bins across `200 Hz` = `0.78125 Hz/bin`, `1.0 s/row` or `2.0 s/row`).
#[derive(Debug, Clone)]
pub struct OhfdWaterfallStore {
    pub n_bins: usize,
    pub history_rows: usize,
    pub center_hz: f32,
    pub span_hz: f32,
    pub row_sec: f32,
    /// Slowdown multiplier (`1` = native 1 s/row, `2` = 2 s/row peak-combined for faint tracks).
    pub slow_factor: usize,
    /// Flat circular buffer `[history_rows * n_bins]` in quantized 0.5 dB `u8`.
    pub rows: Vec<u8>,
    pub write_row: usize,
    pub total_rows: u64,
    pub spectrum_db: Vec<f32>,
    pub peak_hold_db: Vec<f32>,
    pub tags: VecDeque<StampedOhfdTag>,
    accum_bins: Vec<u8>,
    accum_count: usize,
}

impl Default for OhfdWaterfallStore {
    fn default() -> Self {
        Self::new(OHFD_WF_BINS, OHFD_WF_HISTORY_ROWS)
    }
}

impl OhfdWaterfallStore {
    pub fn new(n_bins: usize, history_rows: usize) -> Self {
        Self {
            n_bins,
            history_rows,
            center_hz: ohf_proto::OHFD_DEFAULT_CENTER_HZ,
            span_hz: ohf_proto::OHFD_SUBBAND_BW_HZ,
            row_sec: 1.0,
            slow_factor: 1,
            rows: vec![0u8; n_bins * history_rows],
            write_row: 0,
            total_rows: 0,
            spectrum_db: vec![-115.0; n_bins],
            peak_hold_db: vec![-115.0; n_bins],
            tags: VecDeque::with_capacity(MAX_OHFD_WF_TAGS),
            accum_bins: vec![0u8; n_bins],
            accum_count: 0,
        }
    }

    pub fn hz_per_bin(&self) -> f32 {
        self.span_hz / (self.n_bins.max(1) as f32)
    }

    pub fn min_hz(&self) -> f32 {
        self.center_hz - 0.5 * self.span_hz
    }

    pub fn max_hz(&self) -> f32 {
        self.center_hz + 0.5 * self.span_hz
    }

    pub fn effective_row_sec(&self) -> f32 {
        self.row_sec * (self.slow_factor.max(1) as f32)
    }

    pub fn clear(&mut self) {
        self.rows.fill(0);
        self.write_row = 0;
        self.total_rows = 0;
        self.spectrum_db.fill(-115.0);
        self.peak_hold_db.fill(-115.0);
        self.tags.clear();
        self.accum_bins.fill(0);
        self.accum_count = 0;
    }

    pub fn set_slow_factor(&mut self, factor: usize) {
        let clamped = factor.clamp(1, 4);
        if clamped != self.slow_factor {
            self.slow_factor = clamped;
            self.accum_bins.fill(0);
            self.accum_count = 0;
        }
    }

    pub fn push_row(&mut self, center_hz: f32, span_hz: f32, row_sec: f32, bins: &[u8]) {
        if bins.is_empty() {
            return;
        }
        let reset = bins.len() != self.n_bins
            || (center_hz - self.center_hz).abs() > 1.0
            || (span_hz - self.span_hz).abs() > 1.0;
        if reset {
            self.n_bins = bins.len();
            self.center_hz = center_hz;
            self.span_hz = span_hz.max(10.0);
            self.rows = vec![0u8; self.n_bins * self.history_rows];
            self.spectrum_db = vec![-115.0; self.n_bins];
            self.peak_hold_db = vec![-115.0; self.n_bins];
            self.accum_bins = vec![0u8; self.n_bins];
            self.accum_count = 0;
            self.write_row = 0;
            self.total_rows = 0;
            self.tags.clear();
        }
        self.row_sec = row_sec.clamp(0.1, 10.0);

        // Update fine spectrum + gentle peak-hold on every incoming row so scope stays responsive.
        for (i, &b) in bins.iter().enumerate() {
            let db = u8_to_dbfs(b);
            self.spectrum_db[i] = self.spectrum_db[i] * 0.65 + db * 0.35;
            if db >= self.peak_hold_db[i] {
                self.peak_hold_db[i] = db;
            } else {
                self.peak_hold_db[i] = (self.peak_hold_db[i] - 0.15).max(db);
            }
        }

        // Peak-combine across `slow_factor` rows so faint continuous tones pop out clearly.
        if self.accum_count == 0 {
            self.accum_bins.copy_from_slice(bins);
        } else {
            for (dst, &src) in self.accum_bins.iter_mut().zip(bins.iter()) {
                if src > *dst {
                    *dst = src;
                }
            }
        }
        self.accum_count += 1;
        if self.accum_count >= self.slow_factor.max(1) {
            let dst_off = self.write_row * self.n_bins;
            self.rows[dst_off..dst_off + self.n_bins].copy_from_slice(&self.accum_bins);
            self.write_row = (self.write_row + 1) % self.history_rows;
            self.total_rows = self.total_rows.wrapping_add(1);
            self.accum_count = 0;
        }
    }

    pub fn push_tag(&mut self, carrier_hz: f32, bandwidth_hz: f32, label: String) {
        if self.tags.len() >= MAX_OHFD_WF_TAGS {
            self.tags.pop_front();
        }
        self.tags.push_back(StampedOhfdTag {
            row_seq: self.total_rows,
            carrier_hz,
            bandwidth_hz,
            label,
        });
    }

    /// Fetch a history row where `age = 0` is the newest row and `age = 1` is one row older.
    pub fn row_by_age(&self, age: usize) -> Option<&[u8]> {
        if age >= self.history_rows || (age as u64) >= self.total_rows {
            return None;
        }
        let idx = (self.write_row + self.history_rows - 1 - age) % self.history_rows;
        let off = idx * self.n_bins;
        Some(&self.rows[off..off + self.n_bins])
    }

    pub fn reset_peak_hold(&mut self) {
        self.peak_hold_db.copy_from_slice(&self.spectrum_db);
    }

    /// Downsample the newest row into `cols` values in `0..=255` for compact TUI rendering.
    pub fn newest_row_downsampled(&self, cols: usize) -> Vec<u8> {
        let Some(row) = self.row_by_age(0) else {
            return vec![0u8; cols];
        };
        downsample_u8_max(row, cols)
    }
}

pub fn downsample_u8_max(src: &[u8], cols: usize) -> Vec<u8> {
    if cols == 0 || src.is_empty() {
        return Vec::new();
    }
    let mut out = vec![0u8; cols];
    for (c, slot) in out.iter_mut().enumerate() {
        let i0 = (c * src.len()) / cols;
        let i1 = (((c + 1) * src.len()) / cols).max(i0 + 1).min(src.len());
        let mut mx = 0u8;
        for &v in &src[i0..i1] {
            if v > mx {
                mx = v;
            }
        }
        *slot = mx;
    }
    out
}

/// CPU colormap matching the GPU WGSL shader in `ohf-gui/src/waterfall_gpu.rs`.
pub fn colormap_rgb(t: f32, kind: ColormapKind) -> [u8; 3] {
    let x = t.clamp(0.0, 1.0);
    let mix3 = |a: [f32; 3], b: [f32; 3], f: f32| -> [f32; 3] {
        [
            a[0] + (b[0] - a[0]) * f,
            a[1] + (b[1] - a[1]) * f,
            a[2] + (b[2] - a[2]) * f,
        ]
    };
    let rgb = match kind {
        ColormapKind::ClassicSdr => {
            if x < 0.22 {
                mix3([0.02, 0.04, 0.11], [0.04, 0.15, 0.42], x / 0.22)
            } else if x < 0.48 {
                mix3([0.04, 0.15, 0.42], [0.02, 0.68, 0.80], (x - 0.22) / 0.26)
            } else if x < 0.72 {
                mix3([0.02, 0.68, 0.80], [0.96, 0.84, 0.14], (x - 0.48) / 0.24)
            } else if x < 0.90 {
                mix3([0.96, 0.84, 0.14], [0.98, 0.28, 0.08], (x - 0.72) / 0.18)
            } else {
                mix3([0.98, 0.28, 0.08], [1.0, 1.0, 1.0], (x - 0.90) / 0.10)
            }
        }
        ColormapKind::Viridis => {
            if x < 0.33 {
                mix3([0.267, 0.005, 0.329], [0.190, 0.407, 0.556], x / 0.33)
            } else if x < 0.66 {
                mix3([0.190, 0.407, 0.556], [0.208, 0.718, 0.472], (x - 0.33) / 0.33)
            } else {
                mix3([0.208, 0.718, 0.472], [0.993, 0.906, 0.144], (x - 0.66) / 0.34)
            }
        }
        ColormapKind::Inferno => {
            if x < 0.28 {
                mix3([0.01, 0.01, 0.05], [0.34, 0.06, 0.43], x / 0.28)
            } else if x < 0.60 {
                mix3([0.34, 0.06, 0.43], [0.85, 0.28, 0.16], (x - 0.28) / 0.32)
            } else if x < 0.88 {
                mix3([0.85, 0.28, 0.16], [0.99, 0.78, 0.18], (x - 0.60) / 0.28)
            } else {
                mix3([0.99, 0.78, 0.18], [0.99, 1.00, 0.85], (x - 0.88) / 0.12)
            }
        }
        ColormapKind::AmberMono => {
            let f = x.powf(0.9);
            mix3([0.03, 0.02, 0.01], [1.0, 0.74, 0.18], f)
        }
    };
    [
        (rgb[0].clamp(0.0, 1.0) * 255.0) as u8,
        (rgb[1].clamp(0.0, 1.0) * 255.0) as u8,
        (rgb[2].clamp(0.0, 1.0) * 255.0) as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_proto::dbfs_to_u8;

    #[test]
    fn measured_fps_smooths_dt_so_bursty_arrivals_do_not_inflate_fps() {
        let mut wf = WaterfallStore::new(16, 32);
        let bins = vec![dbfs_to_u8(-90.0); 16];
        // Simulate 3 frames every 200 ms (true average rate = 15.0 fps) arriving in
        // back-to-back micro-bursts (500 us, 500 us, 199_000 us) like #52.
        let mut ts_us = 1_000_000u64;
        for _ in 0..40 {
            for &delta_us in &[500u64, 500, 199_000] {
                ts_us += delta_us;
                wf.push_fft_row(
                    &FftRow {
                        ts_us,
                        fs_hz: AUDIO_FS_HZ,
                        fft_size: 4096,
                        bin_start: 0,
                        state_flags: 0,
                        rx_rms_dbfs: -50.0,
                        rx_peak_dbfs: -30.0,
                        tx_rms_dbfs: -120.0,
                        bins: bins.clone(),
                    },
                    0.5,
                );
            }
        }
        assert!(
            (12.0..=18.5).contains(&wf.measured_fps),
            "expected ~15 fps on 3-frames-per-200ms bursty stream, got {:.1}",
            wf.measured_fps
        );
    }

    #[test]
    fn ohfd_waterfall_slow_factor_peak_combines_and_resets_on_center_change() {
        let mut wf = OhfdWaterfallStore::new(16, 8);
        wf.set_slow_factor(2);
        let mut r1 = vec![dbfs_to_u8(-100.0); 16];
        r1[4] = dbfs_to_u8(-60.0);
        let mut r2 = vec![dbfs_to_u8(-100.0); 16];
        r2[10] = dbfs_to_u8(-55.0);
        wf.push_row(2600.0, 200.0, 1.0, &r1);
        assert_eq!(wf.total_rows, 0);
        wf.push_row(2600.0, 200.0, 1.0, &r2);
        assert_eq!(wf.total_rows, 1);
        let newest = wf.row_by_age(0).unwrap();
        assert_eq!(newest[4], dbfs_to_u8(-60.0));
        assert_eq!(newest[10], dbfs_to_u8(-55.0));
        assert_eq!(wf.effective_row_sec(), 2.0);
        // Center shift resets history and total_rows cleanly.
        wf.push_tag(2590.0, 25.0, "NT7S".into());
        wf.push_row(2400.0, 200.0, 1.0, &r1);
        assert!(wf.tags.is_empty());
        assert_eq!(wf.total_rows, 0);
        assert_eq!(wf.center_hz, 2400.0);
    }
}
