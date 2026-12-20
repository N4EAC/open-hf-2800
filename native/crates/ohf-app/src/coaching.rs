//! Operator coaching detectors, channel-health summarization, and in-app post-QSO
//! Gap-to-Capacity efficiency tracking (`ohf-app` / `ohf-gui` v0.5 coaching layer).
//!
//! All state machines are deterministic, UI-agnostic, and keyed on monotonic daemon counters
//! (`rx_channel_seq`, `peer_report_seq`) so polling cadence never causes false triggers.

use std::time::Instant;

use ohf_proto::capacity::{
    effective_eb_n0_db, ohf_ppv_from_h_profile_db, shannon_from_h_profile_db, REF_NOISE_BW_HZ,
};
use ohf_proto::LinkStatus;
use serde::Serialize;

/// Flat-channel EVM-vs-SNR divergence threshold (dB) that indicates TX ALC/clipping.
pub const TX_DRIVE_HOT_DIVERGENCE_DB: f32 = 3.5;
/// Clear threshold for hysteresis once TX drive is backed off.
pub const TX_DRIVE_CLEAR_DIVERGENCE_DB: f32 = 2.5;
/// Maximum RMS delay spread (ms) considered a flat/non-multipath channel for TX drive alerts.
pub const TX_DRIVE_FLAT_MAX_DELAY_MS: f32 = 0.10;
/// Minimum peer-reported SNR (dB) before diagnosing TX drive compression.
pub const TX_DRIVE_MIN_SNR_DB: f32 = 12.0;
/// Clean TX EVM mark (dB): never warn when TX EVM is already this clean or better.
pub const TX_DRIVE_CLEAN_EVM_DB: f32 = -26.0;

/// Edge-slope threshold (dB) on one side of the window-averaged passband (`h[2] - h[0]`) that
/// indicates a narrow / off-center rig IF filter (< 2.8 kHz) by itself.
pub const NARROW_IF_ONE_EDGE_SLOPE_DB: f32 = 2.0;
/// Edge-slope threshold (dB) when *both* passband edges roll off together (centered filter).
pub const NARROW_IF_BOTH_EDGES_SLOPE_DB: f32 = 1.2;
/// Clear threshold (dB): both edge slopes below this once the rig IF filter is widened.
pub const NARROW_IF_CLEAR_SLOPE_DB: f32 = 0.9;
/// Maximum spread (dB) of the averaged in-band center bins: an IF filter leaves the center flat,
/// while a multipath notch pattern curves it.
pub const NARROW_IF_MAX_CENTER_SPREAD_DB: f32 = 1.5;
/// Qualifying wide bursts kept in the averaging window.
pub const NARROW_IF_WINDOW_BURSTS: usize = 30;
/// Qualifying wide bursts required before the detector judges the averaged profile.
pub const NARROW_IF_MIN_BURSTS: usize = 24;
/// Minimum RX SNR (dB) to trust `h_profile_db` for IF filter roll-off detection.
pub const NARROW_IF_MIN_SNR_DB: f32 = 8.0;
/// Maximum *median* measured RMS delay spread (ms) over the window. A short echo also rolls off
/// the band edges whenever it adds in phase with the main path, so the detector only judges
/// windows whose bursts are mostly flat (a narrow IF filter alone measures 0 ms). Bursts are not
/// gated on delay one by one: that would keep exactly the in-phase, filter-like bursts.
pub const NARROW_IF_MAX_MEDIAN_DELAY_MS: f32 = 0.05;
/// Bursts with more delay spread than this (ms) still enter the window (they count against the
/// median) but their profiles are too notched to be averaged meaningfully either way.
pub const NARROW_IF_MAX_DELAY_MS: f32 = 1.5;
/// Per-burst edge slope (dB) counted as "this edge rolled off on this burst".
pub const NARROW_IF_BURST_EDGE_SLOPE_DB: f32 = 0.8;
/// Fraction of window bursts on which an edge must individually roll off: an IF filter is
/// fixed, while multipath edge loss comes and goes with the fading.
pub const NARROW_IF_MIN_CONSISTENCY: f32 = 0.75;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthLevel {
    Neutral,
    Good,
    Warn,
    Alert,
}

/// Active coaching alert for overdriven TX audio / ALC compression.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TxDriveAlert {
    pub peer_snr_db: f32,
    pub peer_evm_db: f32,
    pub divergence_db: f32,
    pub delay_spread_ms: f32,
    pub gear: String,
    pub consecutive_reports: u32,
}

impl TxDriveAlert {
    pub fn pill_label(&self) -> &'static str {
        "TX DRIVE HOT"
    }

    pub fn tooltip(&self) -> String {
        format!(
            "Peer reports TX EVM {:.1} dB at {:+.1} dB SNR on {} (flat path {:.2} ms, +{:.1} dB distortion gap). \
             Back off digital TX Gain or the radio's USB MOD / audio drive until ALC reads 0.",
            self.peer_evm_db,
            self.peer_snr_db,
            self.gear,
            self.delay_spread_ms,
            self.divergence_db
        )
    }
}

/// Measured outer-edge roll-off of a 16-bin passband channel magnitude profile.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct PassbandEdgeStats {
    pub center_median_db: f32,
    pub left_edge_db: f32,
    pub right_edge_db: f32,
    pub left_drop_db: f32,
    pub right_drop_db: f32,
    pub max_edge_drop_db: f32,
}

/// Active coaching alert for a narrow/misaligned rig IF filter on wide bursts.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NarrowFilterAlert {
    pub left_drop_db: f32,
    pub right_drop_db: f32,
    pub max_edge_drop_db: f32,
    /// Wide bursts averaged into the profile that triggered the alert.
    pub bursts_averaged: u32,
}

impl NarrowFilterAlert {
    pub fn pill_label(&self) -> &'static str {
        "NARROW IF FILTER"
    }

    pub fn tooltip(&self) -> String {
        format!(
            "Wideband passband edges are rolled off in the average of the last {} bursts (low edge -{:.1} dB, high edge -{:.1} dB vs. center). \
             Check that your rig's SSB/DATA IF filter is >= 2.8 kHz wide (e.g., 3.0 kHz / FIL1) with PBT/shift centered.",
            self.bursts_averaged,
            self.left_drop_db.max(0.0),
            self.right_drop_db.max(0.0),
        )
    }
}

/// Compact live channel-health readout explaining why ACM holds or climbs gears.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChannelHealthSummary {
    pub has_data: bool,
    pub doppler_hz: f32,
    pub doppler_level: HealthLevel,
    pub delay_spread_ms: f32,
    pub delay_level: HealthLevel,
    pub blanked_pct: f32,
    pub blanked_level: HealthLevel,
    pub acm_reason: String,
    pub acm_level: HealthLevel,
}

/// Lightweight in-app Gap-to-Capacity summary for a connected QSO session.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionEfficiencySummary {
    pub peer: String,
    pub narrow_mode: bool,
    pub duration_sec: f64,
    pub app_bytes_tx: u64,
    pub app_bytes_rx: u64,
    pub total_app_bytes: u64,
    pub goodput_bps: f64,
    pub mean_snr_db: f64,
    pub shannon_bps: f64,
    pub ppv_ceiling_bps: f64,
    pub pct_of_ppv: f64,
    pub eb_n0_db: Option<f64>,
    pub frames_tx: u64,
    pub frames_rx: u64,
    pub harq_repairs: u64,
    /// The session has ended (the link left `CONNECTED`); false for a live, in-progress summary.
    pub ended: bool,
    /// The session ended normally rather than by link loss (`timeout`) or local abort.
    pub completed: bool,
    /// Daemon `last_disconnect_reason` when the session ended, if any.
    pub end_reason: Option<String>,
}

impl SessionEfficiencySummary {
    /// Human-readable one-line summary for the Chat/QSO log and `ohf-report-*.zip`.
    pub fn one_line_summary(&self) -> String {
        let size_s = if self.total_app_bytes >= 1024 {
            format!("{:.1} KB", self.total_app_bytes as f64 / 1024.0)
        } else {
            format!("{} B", self.total_app_bytes)
        };
        let eb_s = self
            .eb_n0_db
            .map(|e| format!("{e:+.1} dB"))
            .unwrap_or_else(|| "--".into());
        let mode_tag = if self.narrow_mode { "500 Hz" } else { "2.8 kHz" };
        let status_prefix = if !self.ended {
            "Live session efficiency"
        } else if self.completed {
            "Session efficiency"
        } else if self.end_reason.as_deref() == Some("replaced") {
            "Session efficiency (replaced)"
        } else {
            "Session efficiency (link lost)"
        };
        format!(
            "{status_prefix} vs {} ({mode_tag}): {size_s} in {:.0}s ({:.0} bps) · {:.0}% of PPV ceiling ({:.0} bps) · L2 Eb/N0 {eb_s} (SNR {:+.1} dB)",
            self.peer,
            self.duration_sec,
            self.goodput_bps,
            self.pct_of_ppv,
            self.ppv_ceiling_bps,
            self.mean_snr_db,
        )
    }
}

fn serialize_rounded_f32_vec<S>(vals: &[f32], s: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::ser::SerializeSeq;
    let mut seq = s.serialize_seq(Some(vals.len()))?;
    for &v in vals {
        let r = if v.is_finite() {
            let rounded = ((v as f64) * 10.0).round() / 10.0;
            if rounded == 0.0 { 0.0 } else { rounded }
        } else {
            0.0
        };
        seq.serialize_element(&r)?;
    }
    seq.end()
}

/// Snapshot of active coaching alerts & latest passband stats (for `ohf-gui` and `report.json`).
#[derive(Debug, Clone, Default, Serialize)]
pub struct CoachingSnapshot {
    pub tx_drive_alert: Option<TxDriveAlert>,
    pub narrow_filter_alert: Option<NarrowFilterAlert>,
    #[serde(serialize_with = "serialize_rounded_f32_vec")]
    pub latest_h_profile_db: Vec<f32>,
    pub latest_h_profile_wide: bool,
    pub passband_edges: Option<PassbandEdgeStats>,
    pub last_session_efficiency: Option<SessionEfficiencySummary>,
    pub active_session_efficiency: Option<SessionEfficiencySummary>,
}

#[derive(Debug, Clone)]
struct ActiveSessionTrack {
    peer: String,
    session_id: u16,
    narrow_mode: bool,
    started_at: Instant,
    bytes_tx_app_start: u64,
    bytes_rx_app_start: u64,
    frames_tx_start: u64,
    frames_rx_start: u64,
    harq_tx_start: u64,
    harq_rx_start: u64,
    last_bytes_tx_app: u64,
    last_bytes_rx_app: u64,
    last_frames_tx: u64,
    last_frames_rx: u64,
    last_harq_tx: u64,
    last_harq_rx: u64,
    snr_sum_db: f64,
    snr_count: u64,
    h_profile_sum_db: [f64; 16],
    h_profile_count: u64,
}

impl ActiveSessionTrack {
    /// Start tracking at the first `CONNECTED` snapshot. Its channel readings count only if they
    /// are new in this snapshot; older ones belong to whatever was heard before the session.
    fn start(st: &LinkStatus, now: Instant, new_rx_burst: bool, new_peer_report: bool) -> Self {
        let mut t = Self {
            peer: st.peer.clone().unwrap_or_else(|| "PEER".into()),
            session_id: st.session_id,
            narrow_mode: st.narrow_only || st.narrow_locked,
            started_at: now,
            bytes_tx_app_start: st.bytes_tx_app,
            bytes_rx_app_start: st.bytes_rx_app,
            frames_tx_start: st.frames_tx,
            frames_rx_start: st.frames_rx,
            harq_tx_start: st.harq_repairs_tx,
            harq_rx_start: st.harq_repairs_rx,
            last_bytes_tx_app: st.bytes_tx_app,
            last_bytes_rx_app: st.bytes_rx_app,
            last_frames_tx: st.frames_tx,
            last_frames_rx: st.frames_rx,
            last_harq_tx: st.harq_repairs_tx,
            last_harq_rx: st.harq_repairs_rx,
            snr_sum_db: 0.0,
            snr_count: 0,
            h_profile_sum_db: [0.0; 16],
            h_profile_count: 0,
        };
        t.add_readings(st, new_rx_burst, new_peer_report);
        t
    }

    fn add_readings(&mut self, st: &LinkStatus, new_rx_burst: bool, new_peer_report: bool) {
        if new_rx_burst {
            if let Some(snr) = st.rx_snr_db {
                if snr.is_finite() {
                    self.snr_sum_db += snr as f64;
                    self.snr_count += 1;
                }
            }
            if st.rx_h_profile_db.len() == 16 && st.rx_h_profile_wide == !self.narrow_mode {
                for (dst, &v) in self.h_profile_sum_db.iter_mut().zip(&st.rx_h_profile_db) {
                    if v.is_finite() {
                        *dst += v as f64;
                    }
                }
                self.h_profile_count += 1;
            }
        }
        if new_peer_report {
            if let Some(snr) = st.peer_rx_snr_db {
                if snr.is_finite() {
                    self.snr_sum_db += snr as f64;
                    self.snr_count += 1;
                }
            }
        }
    }

    fn update_counters(&mut self, st: &LinkStatus, new_rx_burst: bool, new_peer_report: bool) {
        self.last_bytes_tx_app = st.bytes_tx_app;
        self.last_bytes_rx_app = st.bytes_rx_app;
        self.last_frames_tx = st.frames_tx;
        self.last_frames_rx = st.frames_rx;
        self.last_harq_tx = st.harq_repairs_tx;
        self.last_harq_rx = st.harq_repairs_rx;
        if st.narrow_only || st.narrow_locked {
            self.narrow_mode = true;
        }
        self.add_readings(st, new_rx_burst, new_peer_report);
    }

    /// `end_reason`: `None` while the session is live, else `Some(daemon disconnect reason)`.
    fn build_summary(
        &self,
        now: Instant,
        end_reason: Option<Option<&str>>,
    ) -> Option<SessionEfficiencySummary> {
        let elapsed = now.saturating_duration_since(self.started_at).as_secs_f64();
        let tx_b = self.last_bytes_tx_app.saturating_sub(self.bytes_tx_app_start);
        let rx_b = self.last_bytes_rx_app.saturating_sub(self.bytes_rx_app_start);
        let total_b = tx_b.saturating_add(rx_b);
        if elapsed < 1.0 || total_b < 16 || self.snr_count == 0 {
            return None;
        }
        let mean_snr = self.snr_sum_db / (self.snr_count as f64);
        let goodput_bps = (total_b as f64) * 8.0 / elapsed;
        let (occ_bw_hz, ref_bw_hz) = if self.narrow_mode {
            (400.0, 400.0)
        } else {
            (2400.0, REF_NOISE_BW_HZ)
        };
        let mean_profile: Vec<f32> = if self.h_profile_count > 0 {
            self.h_profile_sum_db
                .iter()
                .map(|&s| (s / (self.h_profile_count as f64)) as f32)
                .collect()
        } else {
            Vec::new()
        };
        let shannon_bps = shannon_from_h_profile_db(occ_bw_hz, mean_snr, ref_bw_hz, &mean_profile);
        let ppv_bps = ohf_ppv_from_h_profile_db(self.narrow_mode, mean_snr, ref_bw_hz, &mean_profile);
        let pct_of_ppv = if ppv_bps > 1e-6 {
            (goodput_bps / ppv_bps * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        let eb_n0_db = effective_eb_n0_db(mean_snr, ref_bw_hz, goodput_bps);

        Some(SessionEfficiencySummary {
            peer: self.peer.clone(),
            narrow_mode: self.narrow_mode,
            duration_sec: (elapsed * 10.0).round() / 10.0,
            app_bytes_tx: tx_b,
            app_bytes_rx: rx_b,
            total_app_bytes: total_b,
            goodput_bps: (goodput_bps * 10.0).round() / 10.0,
            mean_snr_db: (mean_snr * 10.0).round() / 10.0,
            shannon_bps: shannon_bps.round(),
            ppv_ceiling_bps: ppv_bps.round(),
            pct_of_ppv: (pct_of_ppv * 10.0).round() / 10.0,
            eb_n0_db: eb_n0_db.map(|v| (v * 10.0).round() / 10.0),
            frames_tx: self.last_frames_tx.saturating_sub(self.frames_tx_start),
            frames_rx: self.last_frames_rx.saturating_sub(self.frames_rx_start),
            harq_repairs: self
                .last_harq_tx
                .saturating_sub(self.harq_tx_start)
                .saturating_add(self.last_harq_rx.saturating_sub(self.harq_rx_start)),
            ended: end_reason.is_some(),
            completed: end_reason
                .is_some_and(|r| {
                    !matches!(
                        r,
                        Some("timeout") | Some("aborted") | Some("replaced") | Some("regulatory_abort")
                    )
                }),
            end_reason: end_reason.flatten().map(str::to_owned),
        })
    }
}

/// Shape of a (window-averaged) 16-bin passband profile used to tell a narrow rig IF filter
/// apart from multipath fading notches.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct IfRolloffShape {
    /// `h[2] - h[0]` (dB): positive when the low edge falls off toward the band edge.
    pub left_slope_db: f32,
    /// `h[13] - h[15]` (dB): positive when the high edge falls off toward the band edge.
    pub right_slope_db: f32,
    /// Max minus min of the in-band center bins `h[4..12]` (dB).
    pub center_spread_db: f32,
    pub left_monotonic: bool,
    pub right_monotonic: bool,
}

impl IfRolloffShape {
    /// Low-edge slope if the edge falls monotonically, else 0.
    pub fn left_rolloff_db(&self) -> f32 {
        if self.left_monotonic { self.left_slope_db } else { 0.0 }
    }

    /// High-edge slope if the edge falls monotonically, else 0.
    pub fn right_rolloff_db(&self) -> f32 {
        if self.right_monotonic { self.right_slope_db } else { 0.0 }
    }

    /// True when the profile has the signature of a narrow / off-center IF filter: a flat center
    /// and edges that fall monotonically toward the band edge.
    pub fn is_rolled_off(&self) -> bool {
        self.rolled_off_edges(1.0, 1.0)
    }

    /// [`Self::is_rolled_off`], counting an edge only if it rolled off on at least
    /// [`NARROW_IF_MIN_CONSISTENCY`] of the window's bursts (`left_frac`, `right_frac`).
    fn rolled_off_edges(&self, left_frac: f32, right_frac: f32) -> bool {
        if self.center_spread_db > NARROW_IF_MAX_CENTER_SPREAD_DB {
            return false;
        }
        let left = if left_frac >= NARROW_IF_MIN_CONSISTENCY { self.left_rolloff_db() } else { 0.0 };
        let right = if right_frac >= NARROW_IF_MIN_CONSISTENCY { self.right_rolloff_db() } else { 0.0 };
        left.max(right) >= NARROW_IF_ONE_EDGE_SLOPE_DB
            || (left >= NARROW_IF_BOTH_EDGES_SLOPE_DB && right >= NARROW_IF_BOTH_EDGES_SLOPE_DB)
    }

    /// True when both edges are flat enough to clear a latched alert.
    pub fn is_flat(&self) -> bool {
        self.left_slope_db < NARROW_IF_CLEAR_SLOPE_DB && self.right_slope_db < NARROW_IF_CLEAR_SLOPE_DB
    }
}

/// Measure the roll-off shape of a 16-bin `h_profile_db` vector.
pub fn if_rolloff_shape(h: &[f32]) -> Option<IfRolloffShape> {
    if h.len() != 16 || h.iter().any(|v| !v.is_finite()) {
        return None;
    }
    const TOL_DB: f32 = 0.3;
    let (c_min, c_max) = h[4..12]
        .iter()
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), &v| (lo.min(v), hi.max(v)));
    Some(IfRolloffShape {
        left_slope_db: h[2] - h[0],
        right_slope_db: h[13] - h[15],
        center_spread_db: c_max - c_min,
        left_monotonic: h[0] <= h[1] + TOL_DB && h[1] <= h[2] + TOL_DB,
        right_monotonic: h[15] <= h[14] + TOL_DB && h[14] <= h[13] + TOL_DB,
    })
}

/// Narrow rig IF filter detector over a sliding window of qualifying wide bursts.
///
/// A single burst cannot tell a narrow IF filter from multipath: a short echo (e.g. 0.5 ms,
/// period 2 kHz) can bow both band edges down exactly like a centered filter, and an echo at a
/// fractional-symbol delay also rolls off the edges of the symbol-rate `H(f)` estimate. So:
/// - the window must be near-flat: median measured delay spread at most
///   [`NARROW_IF_MAX_MEDIAN_DELAY_MS`];
/// - the profile is averaged in linear power over the last [`NARROW_IF_WINDOW_BURSTS`] bursts
///   and must show a flat center with monotonic edge roll-off ([`IfRolloffShape`]);
/// - each edge counted must also roll off on at least [`NARROW_IF_MIN_CONSISTENCY`] of the
///   bursts individually, because a filter is fixed while multipath edge loss comes and goes.
#[derive(Debug, Clone, Default)]
pub struct IfFilterDetector {
    window: std::collections::VecDeque<([f32; 16], f32)>,
    alert: Option<NarrowFilterAlert>,
}

impl IfFilterDetector {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn alert(&self) -> Option<&NarrowFilterAlert> {
        self.alert.as_ref()
    }

    /// Feed one decoded burst's profile. Bursts that are narrow, too weak or too dispersive are
    /// ignored. Returns the active alert, if any.
    pub fn on_burst(
        &mut self,
        h_profile_db: &[f32],
        wide: bool,
        snr_db: Option<f32>,
        delay_spread_ms: f32,
    ) -> Option<&NarrowFilterAlert> {
        let qualifies = wide
            && h_profile_db.len() == 16
            && h_profile_db.iter().all(|v| v.is_finite())
            && snr_db.is_some_and(|s| s >= NARROW_IF_MIN_SNR_DB)
            && delay_spread_ms < NARROW_IF_MAX_DELAY_MS;
        if !qualifies {
            return self.alert.as_ref();
        }
        let mut row = [0.0f32; 16];
        row.copy_from_slice(h_profile_db);
        if self.window.len() == NARROW_IF_WINDOW_BURSTS {
            self.window.pop_front();
        }
        self.window.push_back((row, delay_spread_ms.max(0.0)));
        if self.window.len() < NARROW_IF_MIN_BURSTS {
            return self.alert.as_ref();
        }
        let mut taus: Vec<f32> = self.window.iter().map(|(_, t)| *t).collect();
        taus.sort_by(|a, b| a.total_cmp(b));
        let median_tau = 0.5 * (taus[(taus.len() - 1) / 2] + taus[taus.len() / 2]);
        if median_tau > NARROW_IF_MAX_MEDIAN_DELAY_MS {
            // Too dispersive to judge: hold the current state.
            return self.alert.as_ref();
        }

        let avg = self.averaged_profile_db();
        let (Some(shape), Some(edges)) = (if_rolloff_shape(&avg), compute_passband_edges(&avg)) else {
            return self.alert.as_ref();
        };
        let n = self.window.len() as f32;
        let (mut l_hits, mut r_hits) = (0.0f32, 0.0f32);
        for (row, _) in &self.window {
            if let Some(sh) = if_rolloff_shape(row) {
                if sh.left_rolloff_db() >= NARROW_IF_BURST_EDGE_SLOPE_DB {
                    l_hits += 1.0;
                }
                if sh.right_rolloff_db() >= NARROW_IF_BURST_EDGE_SLOPE_DB {
                    r_hits += 1.0;
                }
            }
        }
        if shape.rolled_off_edges(l_hits / n, r_hits / n) {
            self.alert = Some(NarrowFilterAlert {
                left_drop_db: (edges.left_drop_db * 10.0).round() / 10.0,
                right_drop_db: (edges.right_drop_db * 10.0).round() / 10.0,
                max_edge_drop_db: (edges.max_edge_drop_db * 10.0).round() / 10.0,
                bursts_averaged: self.window.len() as u32,
            });
        } else if shape.is_flat() {
            self.alert = None;
        }
        self.alert.as_ref()
    }

    /// Window-averaged profile (linear power mean, back in dB).
    fn averaged_profile_db(&self) -> Vec<f32> {
        let n = self.window.len().max(1) as f64;
        (0..16)
            .map(|i| {
                let p = self
                    .window
                    .iter()
                    .map(|(r, _)| 10f64.powf(f64::from(r[i]) / 10.0))
                    .sum::<f64>()
                    / n;
                (10.0 * p.max(1e-12).log10()) as f32
            })
            .collect()
    }
}

/// Stateful coaching & efficiency monitor owned by `AppState`.
#[derive(Debug, Default)]
pub struct CoachingMonitor {
    last_rx_channel_seq: u64,
    last_peer_report_seq: u64,
    last_dial_freq_hz: Option<f64>,

    // Feature 1: TX ALC / audio drive too hot
    tx_hot_streak: u32,
    tx_clean_streak: u32,
    tx_drive_alert: Option<TxDriveAlert>,

    // Feature 2: Narrow rig IF filter detector
    if_filter: IfFilterDetector,
    latest_h_profile_db: Vec<f32>,
    latest_h_profile_wide: bool,
    passband_edges: Option<PassbandEdgeStats>,

    // Feature 4: Active + most recent completed session efficiency
    active_session: Option<ActiveSessionTrack>,
    last_session_efficiency: Option<SessionEfficiencySummary>,
}

impl CoachingMonitor {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Feed a new `LinkStatus` snapshot at wall-clock `now`.
    /// Returns `Some(SessionEfficiencySummary)` on the exact transition when a connected session
    /// finishes with enough data to report a meaningful Gap-to-Capacity summary.
    pub fn on_link_status(
        &mut self,
        st: &LinkStatus,
        now: Instant,
    ) -> Option<SessionEfficiencySummary> {
        // Reset passband filter streak if the operator QSYed by >= 500 Hz (new band/filter).
        if let (Some(prev), Some(curr)) = (self.last_dial_freq_hz, st.dial_freq_hz) {
            if (curr - prev).abs() >= 500.0 {
                self.if_filter.reset();
            }
        }
        if st.dial_freq_hz.is_some() {
            self.last_dial_freq_hz = st.dial_freq_hz;
        }

        // Detect daemon restart (sequence numbers went backward)
        if st.rx_channel_seq < self.last_rx_channel_seq {
            self.last_rx_channel_seq = 0;
            self.if_filter.reset();
        }
        if st.peer_report_seq < self.last_peer_report_seq {
            self.last_peer_report_seq = 0;
            self.tx_hot_streak = 0;
            self.tx_clean_streak = 0;
            self.tx_drive_alert = None;
        }

        let new_rx_burst = st.rx_channel_seq > self.last_rx_channel_seq;
        if new_rx_burst {
            self.last_rx_channel_seq = st.rx_channel_seq;
            self.eval_passband(st);
        } else if self.latest_h_profile_db.is_empty() && st.rx_h_profile_db.len() == 16 {
            // Seed sparkline immediately on initial snapshot (e.g., demo mode or reconnect).
            self.latest_h_profile_db = st.rx_h_profile_db.clone();
            self.latest_h_profile_wide = st.rx_h_profile_wide;
            self.passband_edges = compute_passband_edges(&st.rx_h_profile_db);
        }

        let new_peer_report = st.peer_report_seq > self.last_peer_report_seq;
        if new_peer_report {
            self.last_peer_report_seq = st.peer_report_seq;
        }

        // Session lifecycle tracking (Feature 4) — runs before eval_tx_drive so a new session
        // resets per-session TX drive hysteresis *before* counting its first peer report.
        let mut finished_summary = None;
        if st.state == "CONNECTED" {
            let same_session = self.active_session.as_ref().is_some_and(|a| {
                a.session_id == st.session_id
                    && Some(a.peer.as_str()) == st.peer.as_deref()
            });
            if !same_session {
                if let Some(prev) = self.active_session.take() {
                    if let Some(sum) = prev.build_summary(now, Some(Some("replaced"))) {
                        self.last_session_efficiency = Some(sum.clone());
                        finished_summary = Some(sum);
                    }
                }
                self.active_session =
                    Some(ActiveSessionTrack::start(st, now, new_rx_burst, new_peer_report));
                self.tx_hot_streak = 0;
                self.tx_clean_streak = 0;
                self.tx_drive_alert = None;
            } else if let Some(act) = self.active_session.as_mut() {
                act.update_counters(st, new_rx_burst, new_peer_report);
            }
        } else if let Some(prev) = self.active_session.take() {
            if let Some(sum) = prev.build_summary(now, Some(st.last_disconnect_reason.as_deref())) {
                self.last_session_efficiency = Some(sum.clone());
                finished_summary = Some(sum);
            }
            self.tx_hot_streak = 0;
            self.tx_clean_streak = 0;
            self.tx_drive_alert = None;
        }

        if new_peer_report {
            self.eval_tx_drive(st);
        }

        finished_summary
    }

    fn eval_tx_drive(&mut self, st: &LinkStatus) {
        let (Some(snr), Some(evm), Some(gear)) =
            (st.peer_rx_snr_db, st.peer_rx_evm_db, st.peer_tx_gear.as_deref())
        else {
            return;
        };
        if !snr.is_finite() || !evm.is_finite() || !is_wide_gear_str(gear) {
            return;
        }
        // Only diagnose ALC distortion on flat paths with solid SNR
        if st.delay_spread_ms >= TX_DRIVE_FLAT_MAX_DELAY_MS || snr < TX_DRIVE_MIN_SNR_DB {
            return;
        }
        // `evm` is negative (e.g. -19.0 dB), `snr` is positive (e.g. +25.0 dB).
        // On a linear flat channel, |evm| ~= snr => divergence = snr + evm ~= 0 dB.
        let divergence = snr + evm;
        if divergence >= TX_DRIVE_HOT_DIVERGENCE_DB && evm > TX_DRIVE_CLEAN_EVM_DB {
            self.tx_hot_streak += 1;
            self.tx_clean_streak = 0;
            let severe_first = divergence >= 5.5 && st.tx_check.state != "confirmed";
            if self.tx_hot_streak >= 2 || severe_first {
                self.tx_drive_alert = Some(TxDriveAlert {
                    peer_snr_db: snr,
                    peer_evm_db: evm,
                    divergence_db: (divergence * 10.0).round() / 10.0,
                    delay_spread_ms: st.delay_spread_ms,
                    gear: gear.to_owned(),
                    consecutive_reports: self.tx_hot_streak,
                });
            }
        } else if divergence < TX_DRIVE_CLEAR_DIVERGENCE_DB || evm <= TX_DRIVE_CLEAN_EVM_DB {
            self.tx_clean_streak += 1;
            self.tx_hot_streak = 0;
            if self.tx_clean_streak >= 2 {
                self.tx_drive_alert = None;
            }
        }
    }

    fn eval_passband(&mut self, st: &LinkStatus) {
        if st.rx_h_profile_db.len() != 16 {
            return;
        }
        self.latest_h_profile_db = st.rx_h_profile_db.clone();
        self.latest_h_profile_wide = st.rx_h_profile_wide;
        let edges = compute_passband_edges(&st.rx_h_profile_db);
        self.passband_edges = edges;

        // Narrow rig IF filter check: wide bursts only, judged on a window-averaged profile.
        self.if_filter.on_burst(
            &st.rx_h_profile_db,
            st.rx_h_profile_wide,
            st.rx_snr_db,
            st.delay_spread_ms,
        );
    }

    pub fn snapshot(&self, now: Instant) -> CoachingSnapshot {
        let active_session_efficiency = self
            .active_session
            .as_ref()
            .and_then(|a| a.build_summary(now, None));
        CoachingSnapshot {
            tx_drive_alert: self.tx_drive_alert.clone(),
            narrow_filter_alert: self.if_filter.alert().cloned(),
            latest_h_profile_db: self.latest_h_profile_db.clone(),
            latest_h_profile_wide: self.latest_h_profile_wide,
            passband_edges: self.passband_edges,
            last_session_efficiency: self.last_session_efficiency.clone(),
            active_session_efficiency,
        }
    }

    /// Returns the most recent completed session summary, or the active session's live summary.
    pub fn latest_efficiency(&self, now: Instant) -> Option<SessionEfficiencySummary> {
        self.active_session
            .as_ref()
            .and_then(|a| a.build_summary(now, None))
            .or_else(|| self.last_session_efficiency.clone())
    }
}

/// Compute outer-edge passband roll-off statistics for a 16-bin `h_profile_db` vector.
pub fn compute_passband_edges(h_profile_db: &[f32]) -> Option<PassbandEdgeStats> {
    if h_profile_db.len() != 16 || h_profile_db.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let mut center: Vec<f32> = h_profile_db[4..12].to_vec();
    center.sort_by(|a, b| a.total_cmp(b));
    let center_median_db = 0.5 * (center[3] + center[4]);
    let left_edge_db = 0.5 * (h_profile_db[0] + h_profile_db[1]);
    let right_edge_db = 0.5 * (h_profile_db[14] + h_profile_db[15]);
    let left_drop_db = center_median_db - left_edge_db;
    let right_drop_db = center_median_db - right_edge_db;
    Some(PassbandEdgeStats {
        center_median_db,
        left_edge_db,
        right_edge_db,
        left_drop_db,
        right_drop_db,
        max_edge_drop_db: left_drop_db.max(right_drop_db),
    })
}

/// Pure function building the live Channel-Health Strip readout from `LinkStatus`.
pub fn summarize_channel_health(st: &LinkStatus) -> ChannelHealthSummary {
    let has_data = st.rx_channel_seq > 0 || st.rx_snr_db.is_some();
    if !has_data {
        return ChannelHealthSummary {
            has_data: false,
            doppler_hz: 0.0,
            doppler_level: HealthLevel::Neutral,
            delay_spread_ms: 0.0,
            delay_level: HealthLevel::Neutral,
            blanked_pct: 0.0,
            blanked_level: HealthLevel::Neutral,
            acm_reason: "Waiting for RX".into(),
            acm_level: HealthLevel::Neutral,
        };
    }

    let doppler = st.rx_doppler_hz.max(0.0);
    let delay = st.delay_spread_ms.max(0.0);
    let blanked_pct = (st.rx_blanked_frac.clamp(0.0, 1.0)) * 100.0;
    let snr = st.rx_snr_db.unwrap_or(0.0);

    let doppler_level = if doppler >= 2.0 {
        HealthLevel::Alert
    } else if doppler >= 0.8 {
        HealthLevel::Warn
    } else {
        HealthLevel::Good
    };
    let delay_level = if delay >= 2.0 {
        HealthLevel::Alert
    } else if delay >= 0.8 {
        HealthLevel::Warn
    } else {
        HealthLevel::Good
    };
    let blanked_level = if blanked_pct >= 5.0 {
        HealthLevel::Alert
    } else if blanked_pct >= 1.0 {
        HealthLevel::Warn
    } else {
        HealthLevel::Good
    };

    let (acm_reason, acm_level) = if (st.narrow_only || st.narrow_locked) && delay >= 2.25 {
        ("Deep multipath (G0 hold)".into(), HealthLevel::Alert)
    } else if acm_doppler_capped(st, snr) {
        ("Fast Doppler (gear capped)".into(), HealthLevel::Alert)
    } else if doppler >= 2.0 {
        ("Fast Doppler".into(), HealthLevel::Alert)
    } else if delay >= 1.5 {
        ("Heavy multipath".into(), HealthLevel::Alert)
    } else if blanked_pct >= 5.0 {
        ("Heavy QRN blanking".into(), HealthLevel::Alert)
    } else if snr < 6.0 {
        ("Weak SNR".into(), HealthLevel::Warn)
    } else if doppler >= 0.8 || delay >= 0.8 {
        ("Moderate fading".into(), HealthLevel::Warn)
    } else if blanked_pct >= 1.0 {
        ("Light QRN blanking".into(), HealthLevel::Warn)
    } else {
        ("Flat / clean path".into(), HealthLevel::Good)
    };

    ChannelHealthSummary {
        has_data: true,
        doppler_hz: doppler,
        doppler_level,
        delay_spread_ms: delay,
        delay_level,
        blanked_pct,
        blanked_level,
        acm_reason,
        acm_level,
    }
}

/// ACM's wide-gear Doppler ceiling (`ohf-l2` `AcmController::recommend_gear`) caps at G3 below
/// this UW coherence (about 2.2 Hz Doppler at the wide block length).
const ACM_DOPPLER_CAP_COHERENCE: f32 = 0.935;

/// True when ACM is actually capping gears for Doppler: wide mode, SNR >= 8 dB, and the latest
/// coherence below [`ACM_DOPPLER_CAP_COHERENCE`].
fn acm_doppler_capped(st: &LinkStatus, snr_db: f32) -> bool {
    !(st.narrow_only || st.narrow_locked)
        && snr_db >= 8.0
        && st.doppler_coherence > 0.0
        && st.doppler_coherence < ACM_DOPPLER_CAP_COHERENCE
}

fn is_wide_gear_str(g: &str) -> bool {
    matches!(g, "G1" | "G2" | "G3" | "G4" | "G5" | "G6" | "G7")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_proto::TxCheckStatus;
    use std::collections::BTreeMap;
    use std::time::Duration;

    fn sample_status() -> LinkStatus {
        LinkStatus {
            callsign: "NT7S-1".into(),
            state: "CONNECTED".into(),
            peer: Some("W7AW".into()),
            session_id: 7,
            last_disconnect_reason: None,
            tx_gear: "G4".into(),
            tx_bps: 5400,
            narrow_only: false,
            narrow_locked: false,
            unattended: false,
            regulatory_blocks: 0,
            channel_busy: false,
            ignore_busy: false,
            session_carrier_hz: 1500.0,
            narrow_slots_hz: vec![],
            monitor_dgrams: false,
            dial_freq_hz: Some(14_115_000.0),
            cat_live: Some(true),
            cat_rig_model: None,
            cat_rig_name: None,
            tx_waiting_busy: false,
            tx_waiting_desc: None,
            tx_waiting_sec: None,
            tx_hold: false,
            tx_expire_sec: None,
            busy_sensitivity: Some("normal".into()),
            busy_threshold_offset_db: Some(0.0),
            tx_pending: vec![],
            tx_history: vec![],
            rx_snr_db: Some(22.0),
            rx_evm_db: Some(-22.5),
            tx_check: TxCheckStatus {
                state: "not_confirmed".into(),
                reports: 1,
                best_evm_db: Some(-19.0),
                best_peer: Some("W7AW".into()),
                best_gear: Some("G4".into()),
                best_utc: None,
                hint: None,
            },
            rx_cfo_hz: 0.0,
            hum_freq_hz: 0.0,
            delay_spread_ms: 0.04,
            doppler_coherence: 0.99,
            tx_queue_bytes: 0,
            pending_dgrams: 0,
            pending_beacons: 0,
            heard_count: 1,
            in_flight_seq: None,
            in_flight_rv: None,
            frames_tx: 0,
            frames_rx: 0,
            harq_repairs_tx: 0,
            harq_repairs_rx: 0,
            bytes_tx_app: 0,
            bytes_rx_app: 0,
            bytes_tx_wire: 0,
            stream_tx_acked: BTreeMap::new(),
            stream_tx_queued: BTreeMap::new(),
            stream_tx_unacked: BTreeMap::new(),
            capabilities: vec![],
            peer_capabilities: vec![],
            beacon_enabled: false,
            beacon_grid: String::new(),
            beacon_interval_sec: 0.0,
            id_count: 0,
            id_due_in_sec: 540.0,
            cw_id_enabled: true,
            cw_id_tx_count: 0,
            calibrating_tx: false,
            tx_gain: Some(0.5),
            rx_audio_drops: 0,
            rx_queue_depth: 0,
            rx_scans_shed: 0,
            rx_scans_shed_recent: 0,
            rx_channel_seq: 0,
            rx_doppler_hz: 0.15,
            rx_blanked_frac: 0.0,
            rx_h_profile_db: vec![],
            rx_h_profile_wide: false,
            peer_report_seq: 0,
            peer_rx_snr_db: None,
            peer_rx_evm_db: None,
            peer_tx_gear: None,
            profile_id: "us-fcc".into(),
            profile_name: "United States (FCC Part 97)".into(),
            enforce_bandplan: false,
            bandplan_advisory: None,
            nav_remaining_sec: 0.0,
            nav_source: None,
            csma_backoff_sec: 0.0,
            accept_inbound_connects: true,
            joined_talkgroups: vec![],
            relay_enabled: false,
            relay_tx_count: 0,
            qsy_state: "idle".into(),
            qsy_qid: None,
            qsy_target_hz: None,
            qsy_old_hz: None,
            qsy_remaining_sec: 0.0,
            qsy_cross_band: false,
            qsy_reason: None,
            qsy_advisory: None,
            qsy_auto_same_band: true,
            qsy_auto_bands: vec![],
            pskreporter_active: None,
            ohfd_enabled: None,
            ohfd_center_hz: None,
            ohfd_rx_count: 0,
            ohfd_tx_count: 0,
            ohfd_tx_active: false,
            ohfd_tx_backoff_supported: false,
            ohfd_last_scan_ms: None,
            ohfd_last_error: None,
            ohfd_log_path: None,
            igate_active: None,
            igate_aprs_sent: 0,
            igate_sondehub_sent: 0,
            igate_psk_forwarded: 0,
            igate_last_error: None,
            igate_aprs_passcode_set: None,
        }
    }

    #[test]
    fn tx_drive_hot_triggers_on_flat_path_and_clears_when_backed_off() {
        let mut mon = CoachingMonitor::default();
        let t0 = Instant::now();
        let mut st = sample_status();

        // Repeated polls with same peer_report_seq=1 (moderate +4.0 dB gap) must NOT double-count.
        st.peer_report_seq = 1;
        st.peer_rx_snr_db = Some(23.0);
        st.peer_rx_evm_db = Some(-19.0); // +4.0 dB gap
        st.peer_tx_gear = Some("G4".into());
        mon.on_link_status(&st, t0);
        mon.on_link_status(&st, t0 + Duration::from_secs(1));
        assert!(mon.snapshot(t0).tx_drive_alert.is_none());

        // Second distinct peer report latches the coaching pill.
        st.peer_report_seq = 2;
        mon.on_link_status(&st, t0 + Duration::from_secs(2));
        let alert = mon
            .snapshot(t0 + Duration::from_secs(2))
            .tx_drive_alert
            .expect("alert should latch on 2nd consecutive hot report");
        assert_eq!(alert.pill_label(), "TX DRIVE HOT");
        assert!((alert.divergence_db - 4.0).abs() < 0.05);

        // Two clean reports clear it.
        st.peer_report_seq = 3;
        st.peer_rx_evm_db = Some(-22.0); // +1.0 dB gap
        mon.on_link_status(&st, t0 + Duration::from_secs(3));
        assert!(mon.snapshot(t0 + Duration::from_secs(3)).tx_drive_alert.is_some());
        st.peer_report_seq = 4;
        mon.on_link_status(&st, t0 + Duration::from_secs(4));
        assert!(mon.snapshot(t0 + Duration::from_secs(4)).tx_drive_alert.is_none());
    }

    #[test]
    fn tx_drive_hot_ignores_multipath_and_already_clean_tx() {
        let mut mon = CoachingMonitor::default();
        let t0 = Instant::now();
        let mut st = sample_status();

        // Multipath channel (delay_spread >= 0.10 ms) must NOT blame TX ALC.
        st.delay_spread_ms = 0.45;
        st.peer_rx_snr_db = Some(25.0);
        st.peer_rx_evm_db = Some(-18.0);
        st.peer_tx_gear = Some("G4".into());
        for seq in 1..=4 {
            st.peer_report_seq = seq;
            mon.on_link_status(&st, t0);
        }
        assert!(mon.snapshot(t0).tx_drive_alert.is_none());

        // Already cleaner than -26 dB TX CLEAN mark must NOT warn even at +32 dB SNR.
        st.delay_spread_ms = 0.02;
        st.peer_rx_snr_db = Some(33.0);
        st.peer_rx_evm_db = Some(-27.0);
        for seq in 5..=8 {
            st.peer_report_seq = seq;
            mon.on_link_status(&st, t0);
        }
        assert!(mon.snapshot(t0).tx_drive_alert.is_none());
    }

    /// 2.2 kHz rig IF filter profile as the decoder reports it (flat center, monotonic edges).
    const FILTER_2K2_PROFILE: [f32; 16] = [
        -3.8, -1.4, -0.4, 0.0, 0.1, 0.0, 0.1, 0.1, 0.2, 0.0, -0.1, 0.1, 0.1, -0.4, -1.4, -3.6,
    ];

    #[test]
    fn narrow_if_filter_latches_on_window_average_and_resets_on_qsy() {
        let mut mon = CoachingMonitor::default();
        let t0 = Instant::now();
        let mut st = sample_status();
        st.delay_spread_ms = 0.0;
        st.rx_h_profile_wide = true;
        st.rx_h_profile_db = FILTER_2K2_PROFILE.to_vec();

        for seq in 1..NARROW_IF_MIN_BURSTS as u64 {
            st.rx_channel_seq = seq;
            mon.on_link_status(&st, t0);
            assert!(mon.snapshot(t0).narrow_filter_alert.is_none(), "burst {seq}");
        }
        st.rx_channel_seq = NARROW_IF_MIN_BURSTS as u64;
        mon.on_link_status(&st, t0);
        let alert = mon
            .snapshot(t0)
            .narrow_filter_alert
            .expect("a full window of rolled-off wide bursts must latch NARROW IF FILTER");
        assert!(alert.left_drop_db > 2.5 && alert.right_drop_db > 2.5);
        assert_eq!(alert.bursts_averaged as usize, NARROW_IF_MIN_BURSTS);

        // QSY to a new band resets the filter warning and its window.
        st.dial_freq_hz = Some(7_088_000.0);
        st.rx_channel_seq += 1;
        mon.on_link_status(&st, t0 + Duration::from_secs(1));
        assert!(mon.snapshot(t0 + Duration::from_secs(1)).narrow_filter_alert.is_none());
    }

    #[test]
    fn narrow_if_filter_ignores_intermittent_multipath_bowls() {
        // A short echo adding in phase bows both edges like a filter (and reads as ~0 ms delay
        // spread on those bursts); out of phase it notches the center and reads as dispersive.
        // The old detector latched after three bowl-shaped bursts in a row.
        let bowl: Vec<f32> = vec![
            -3.0, -1.9, -1.0, -0.4, 0.0, 0.2, 0.3, 0.3, 0.3, 0.3, 0.2, 0.0, -0.4, -1.0, -1.9, -3.0,
        ];
        let notched: Vec<f32> = vec![
            1.5, 1.2, 0.8, 0.3, -0.5, -1.5, -2.6, -3.2, -3.2, -2.6, -1.5, -0.5, 0.3, 0.8, 1.2, 1.5,
        ];
        let mut det = IfFilterDetector::default();
        for i in 0..60 {
            let (p, tau) = if i % 3 == 2 { (&notched, 0.30) } else { (&bowl, 0.0) };
            assert!(det.on_burst(p, true, Some(20.0), tau).is_none(), "burst {i}");
        }
        // The same bowl on every burst with a flat-channel delay spread is a filter, though.
        let mut det = IfFilterDetector::default();
        for _ in 0..NARROW_IF_MIN_BURSTS {
            det.on_burst(&FILTER_2K2_PROFILE, true, Some(20.0), 0.0);
        }
        assert!(det.alert().is_some());
    }

    #[test]
    fn narrow_if_filter_ignores_narrow_500hz_bursts() {
        let mut mon = CoachingMonitor::default();
        let t0 = Instant::now();
        let mut st = sample_status();
        st.rx_h_profile_wide = false;
        st.rx_h_profile_db = vec![
            -12.0, -10.0, -1.0, 0.0, 0.0, 0.0, 0.0, 0.0,
            0.0, 0.0, 0.0, 0.0, 0.0, -1.0, -10.0, -12.0,
        ];
        for seq in 1..=5 {
            st.rx_channel_seq = seq;
            mon.on_link_status(&st, t0);
        }
        assert!(mon.snapshot(t0).narrow_filter_alert.is_none());
    }

    #[test]
    fn post_qso_session_efficiency_computes_ppv_and_eb_n0_on_disconnect() {
        let mut mon = CoachingMonitor::default();
        let t0 = Instant::now();
        let mut st = sample_status();
        st.rx_snr_db = Some(21.4);
        st.rx_channel_seq = 1;
        st.rx_h_profile_wide = true;
        st.rx_h_profile_db = vec![0.0; 16];
        st.bytes_tx_app = 1000;
        st.bytes_rx_app = 500;
        assert!(mon.on_link_status(&st, t0).is_none());

        // Transfer 14,848 bytes over 35 s
        st.rx_channel_seq = 2;
        st.bytes_tx_app = 1000 + 14_848;
        st.frames_tx = 5;
        assert!(mon.on_link_status(&st, t0 + Duration::from_secs(35)).is_none());

        // Disconnect triggers completed summary
        st.state = "IDLE".into();
        st.peer = None;
        let sum = mon
            .on_link_status(&st, t0 + Duration::from_secs(35))
            .expect("disconnect should produce SessionEfficiencySummary");
        assert!(sum.ended && sum.completed && sum.end_reason.is_none());
        assert_eq!(sum.peer, "W7AW");
        assert_eq!(sum.total_app_bytes, 14_848);
        assert!((sum.goodput_bps - 3393.8).abs() < 1.0);
        assert!(sum.ppv_ceiling_bps > 9000.0);
        assert!(sum.pct_of_ppv > 10.0 && sum.pct_of_ppv < 100.0);
        assert!(sum.eb_n0_db.is_some());
        let line = sum.one_line_summary();
        assert!(line.contains("W7AW") && line.contains("PPV ceiling") && line.contains("L2 Eb/N0"));
    }

    #[test]
    fn channel_health_explains_acm_hold_reasons() {
        let mut st = sample_status();
        st.rx_channel_seq = 1;
        st.rx_doppler_hz = 0.2;
        st.delay_spread_ms = 0.3;
        st.rx_blanked_frac = 0.0;
        assert_eq!(summarize_channel_health(&st).acm_reason, "Flat / clean path");

        // 2.1 Hz with coherence 0.94: above the ACM cap (0.935), so not "capped".
        st.rx_snr_db = Some(20.0);
        st.rx_doppler_hz = 2.1;
        st.doppler_coherence = 0.94;
        assert_eq!(summarize_channel_health(&st).acm_reason, "Fast Doppler");
        st.rx_doppler_hz = 2.6;
        st.doppler_coherence = 0.91;
        assert_eq!(summarize_channel_health(&st).acm_reason, "Fast Doppler (gear capped)");
        // ACM applies no Doppler cap below 8 dB SNR.
        st.rx_snr_db = Some(6.5);
        assert_eq!(summarize_channel_health(&st).acm_reason, "Fast Doppler");
        st.rx_snr_db = Some(20.0);
        st.doppler_coherence = 0.99;

        st.rx_doppler_hz = 0.4;
        st.narrow_only = true;
        st.delay_spread_ms = 2.5;
        assert_eq!(summarize_channel_health(&st).acm_reason, "Deep multipath (G0 hold)");
    }

    #[test]
    fn session_summary_ignores_pre_session_snr_and_flags_link_loss() {
        let mut mon = CoachingMonitor::default();
        let t0 = Instant::now();
        let mut st = sample_status();

        // Heard someone else at +30 dB before connecting (rx_channel_seq = 5).
        st.state = "IDLE".into();
        st.peer = None;
        st.rx_channel_seq = 5;
        st.rx_snr_db = Some(30.0);
        mon.on_link_status(&st, t0);

        // CONNECTED snapshot with no new burst: the stale +30 dB must not seed the session.
        st.state = "CONNECTED".into();
        st.peer = Some("W7AW".into());
        mon.on_link_status(&st, t0);
        st.rx_channel_seq = 6;
        st.rx_snr_db = Some(10.0);
        st.bytes_tx_app = 4_000;
        mon.on_link_status(&st, t0 + Duration::from_secs(20));
        let live = mon.latest_efficiency(t0 + Duration::from_secs(20)).unwrap();
        assert!(!live.ended && !live.completed);
        assert!((live.mean_snr_db - 10.0).abs() < 0.05, "mean SNR {}", live.mean_snr_db);

        // The link times out: the summary is ended but not completed.
        st.state = "IDLE".into();
        st.peer = None;
        st.last_disconnect_reason = Some("timeout".into());
        let sum = mon.on_link_status(&st, t0 + Duration::from_secs(30)).unwrap();
        assert!(sum.ended && !sum.completed);
        assert_eq!(sum.end_reason.as_deref(), Some("timeout"));
        assert!(sum.one_line_summary().contains("link lost"));
    }

    #[test]
    fn session_replacement_marks_previous_summary_not_completed() {
        let mut mon = CoachingMonitor::default();
        let t0 = Instant::now();
        let mut st = sample_status();

        st.state = "CONNECTED".into();
        st.peer = Some("M9IAN".into());
        st.session_id = 1;
        st.narrow_only = true;
        mon.on_link_status(&st, t0);

        st.rx_channel_seq = 1;
        st.rx_snr_db = Some(5.0);
        st.bytes_tx_app = 96;
        st.bytes_rx_app = 91;
        mon.on_link_status(&st, t0 + Duration::from_secs(20));

        // Peer reconnects directly with a new session_id (no IDLE / DISCONNECT in between).
        // Even with a stale `last_disconnect_reason = None`, the replaced session must not
        // report `completed: true`.
        st.session_id = 2;
        st.last_disconnect_reason = None;
        let sum = mon
            .on_link_status(&st, t0 + Duration::from_secs(30))
            .expect("session replacement should emit summary for prior session");
        assert!(sum.ended && !sum.completed);
        assert_eq!(sum.end_reason.as_deref(), Some("replaced"));
        assert!(sum.one_line_summary().contains("replaced"));
    }

    /// PR #90 review: a session the engine ends with `regulatory_abort` did not complete.
    #[test]
    fn regulatory_abort_session_is_not_completed() {
        let mut mon = CoachingMonitor::default();
        let t0 = Instant::now();
        let mut st = sample_status();
        st.state = "CONNECTED".into();
        st.peer = Some("M9IAN".into());
        st.session_id = 1;
        mon.on_link_status(&st, t0);
        st.rx_channel_seq = 1;
        st.rx_snr_db = Some(5.0);
        st.bytes_tx_app = 96;
        st.bytes_rx_app = 91;
        mon.on_link_status(&st, t0 + Duration::from_secs(10));
        st.state = "IDLE".into();
        st.peer = None;
        st.last_disconnect_reason = Some("regulatory_abort".into());
        let sum = mon
            .on_link_status(&st, t0 + Duration::from_secs(20))
            .expect("summary on teardown");
        assert!(sum.ended && !sum.completed);
        assert!(sum.one_line_summary().contains("link lost"));
    }

    #[test]
    fn coaching_snapshot_serializes_h_profile_without_f32_noise() {
        let snap = CoachingSnapshot {
            latest_h_profile_db: vec![-0.2_f32, -1.3_f32, -0.02_f32, -0.0_f32, -12.7_f32],
            ..Default::default()
        };
        let raw = serde_json::to_string(&snap).unwrap();
        assert!(
            raw.contains("\"latest_h_profile_db\":[-0.2,-1.3,0.0,0.0,-12.7]"),
            "expected cleanly rounded 0.1 dB entries without -0.0, got: {raw}"
        );
    }
}
