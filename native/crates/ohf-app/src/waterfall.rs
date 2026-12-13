//! Lock-light ring buffer for high-refresh (60-240 Hz) spectrum, waterfall, meters & constellations.

use std::collections::VecDeque;
use ohf_proto::{u8_to_dbfs, AudioMeter, ConstellationFrame, FftRow, WaterfallTag, AUDIO_FS_HZ};

pub const WATERFALL_BINS: usize = 308;
pub const WATERFALL_HISTORY_ROWS: usize = 1024;
pub const MAX_WATERFALL_TAGS: usize = 64;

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
}
