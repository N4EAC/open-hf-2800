//! Rig I/O abstraction trait (`L2RigBackend`) and deterministic in-memory channel hub (`SimRigBackend`).
//!
//! Decouples `ohf-l2` from hardware audio/PTT drivers (`ohf-rig`), enabling both production
//! soundcard+CAT backends and fast deterministic multi-station RF/baseband simulation tests.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use num_complex::Complex64;
use ohf_phy::DecodeMode;
use ohf_proto::{AUDIO_FS_HZ, BASEBAND_FS_HZ, USB_CARRIER_HZ};

/// One received RF burst packet handed from the rig backend to `OpenHFLinkEngine`.
#[derive(Debug, Clone)]
pub struct RxBurstPacket {
    /// Complex baseband samples (at `BASEBAND_FS_HZ`) when `is_baseband == true`.
    pub baseband_iq: Vec<Complex64>,
    /// Real USB-DATA audio samples (at `fs_hz`, normally `AUDIO_FS_HZ`) when `is_baseband == false`.
    pub audio: Vec<f64>,
    pub fs_hz: f64,
    pub is_baseband: bool,
    pub carrier_hz: f64,
    pub mode_hint: DecodeMode,
}

impl RxBurstPacket {
    pub fn from_baseband(samples: Vec<Complex64>, carrier_hz: f64, mode_hint: DecodeMode) -> Self {
        Self {
            baseband_iq: samples,
            audio: Vec::new(),
            fs_hz: BASEBAND_FS_HZ as f64,
            is_baseband: true,
            carrier_hz,
            mode_hint,
        }
    }

    pub fn from_audio(samples: Vec<f64>, fs_hz: f64, carrier_hz: f64, mode_hint: DecodeMode) -> Self {
        Self {
            baseband_iq: Vec::new(),
            audio: samples,
            fs_hz,
            is_baseband: false,
            carrier_hz,
            mode_hint,
        }
    }

    pub fn peak_and_rms(&self) -> (f64, f64) {
        if self.is_baseband {
            if self.baseband_iq.is_empty() {
                return (0.0, 0.0);
            }
            let mut peak = 0.0_f64;
            let mut sum_sq = 0.0_f64;
            for c in &self.baseband_iq {
                let mag2 = c.norm_sqr();
                let mag = mag2.sqrt();
                if mag > peak {
                    peak = mag;
                }
                sum_sq += mag2;
            }
            (peak, (sum_sq / self.baseband_iq.len() as f64).sqrt())
        } else {
            if self.audio.is_empty() {
                return (0.0, 0.0);
            }
            let mut peak = 0.0_f64;
            let mut sum_sq = 0.0_f64;
            for &s in &self.audio {
                let a = s.abs();
                if a > peak {
                    peak = a;
                }
                sum_sq += s * s;
            }
            (peak, (sum_sq / self.audio.len() as f64).sqrt())
        }
    }
}

/// CAT radio status fields surfaced in `LinkStatus`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatStatusSnapshot {
    pub cat_live: Option<bool>,
    pub cat_rig_model: Option<i64>,
    pub cat_rig_name: Option<String>,
}

/// RX audio pipeline health counters surfaced in `LinkStatus`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RxHealthSnapshot {
    pub rx_audio_drops: u64,
    pub rx_queue_depth: u32,
    pub rx_scans_shed: u64,
    pub rx_scans_shed_recent: u64,
}

/// Result of a bounded continuous calibration TX (`CALIBRATE_TX`).
#[derive(Debug, Clone, Default)]
pub struct ContinuousTxResult {
    pub keyed: bool,
    pub aborted: bool,
    pub elapsed_sec: f64,
    pub timed_out: bool,
}

/// Optional busy-detector diagnostic metrics for trace/telemetry logs.
#[derive(Debug, Clone, Default)]
pub struct BusyLevelsSnapshot {
    pub fields: BTreeMap<String, serde_json::Value>,
}

impl BusyLevelsSnapshot {
    pub fn format_suffix(&self) -> String {
        if self.fields.is_empty() {
            return String::new();
        }
        let parts: Vec<String> = self
            .fields
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        format!(" [{}]", parts.join(", "))
    }
}

/// Hardware or simulated rig backend interface consumed by `OpenHFLinkEngine`.
pub trait L2RigBackend: Send + Sync {
    /// Transmit one encoded burst (`baseband_iq` at 19.2 kHz and `usb_audio` at 48 kHz).
    fn transmit(&self, baseband_iq: &[Complex64], usb_audio: &[f64]);

    /// Transmit a raised-cosine audio CW station ID (§ 97.119(b)(1)). Returns `true` if completed cleanly.
    fn transmit_cw(&self, cw_audio: &[f64]) -> bool {
        self.transmit(&[], cw_audio);
        !self.was_tx_aborted()
    }

    /// Loop a calibration audio buffer continuously up to `max_sec` seconds (bounded by PTT watchdog).
    fn transmit_continuous(&self, loop_audio: &[f64], max_sec: f64) -> ContinuousTxResult {
        let _ = max_sec;
        self.transmit(&[Complex64::new(0.0, 0.0)], loop_audio);
        ContinuousTxResult {
            keyed: self.was_tx_keyed(),
            aborted: self.was_tx_aborted(),
            elapsed_sec: ((loop_audio.len() as f64 / AUDIO_FS_HZ as f64) * 100.0).round() / 100.0,
            timed_out: false,
        }
    }

    /// Block up to `timeout` waiting for the next received RF burst packet.
    fn receive(&self, timeout: Duration) -> Option<RxBurstPacket>;

    /// True if channel busy detector reports activity (energy or active RX burst).
    fn is_channel_busy(&self) -> bool {
        false
    }

    /// True if LBT should hold off transmissions (channel busy or burst capture in progress).
    fn is_rx_active(&self) -> bool {
        self.is_channel_busy() || self.is_burst_active()
    }

    /// True if an active Open-HF preamble/burst capture is currently in progress.
    fn is_burst_active(&self) -> bool {
        false
    }

    /// True if an Open-HF burst is being captured whose occupied band overlaps a session on
    /// `carrier_hz` (`narrow` = 500 Hz slot, else Wide). A Connected session defers only to these,
    /// so a QSO on another narrow slot in the same passband never stalls it (#62). Backends that
    /// cannot tell where a burst sits fall back to [`Self::is_burst_active`] (conservative).
    fn is_burst_active_near(&self, carrier_hz: f64, narrow: bool) -> bool {
        let _ = (carrier_hz, narrow);
        self.is_burst_active()
    }

    /// True while PTT/TX audio playback is actively keyed.
    fn is_tx_active(&self) -> bool {
        false
    }

    /// True if the most recent `transmit*` call was aborted early (TX Hold, Stop, watchdog, etc.).
    fn was_tx_aborted(&self) -> bool {
        false
    }

    /// True if the most recent `transmit*` call actually keyed PTT before completing or aborting.
    fn was_tx_keyed(&self) -> bool {
        true
    }

    /// Abort any active transmission immediately and drop PTT.
    fn abort_tx(&self) {}

    /// Permanently latch TX stop during daemon shutdown until `clear_tx_stop()` is called.
    fn stop_tx(&self) {
        self.abort_tx();
    }

    /// Lift the shutdown TX stop latch on engine `start()`.
    fn clear_tx_stop(&self) {}

    /// Set or clear operator TX Hold hardware inhibit.
    fn set_tx_inhibit(&self, _enabled: bool) {}

    /// Notify busy detector that the just-finished RX burst belonged to our active session peer (#5).
    fn notify_peer_frame_decoded(&self) {}

    /// Minimum half-duplex RX-to-TX turnaround guard after receiving a burst before keying TX.
    /// Real soundcard rigs override this (e.g. 380 ms) so replies arrive cleanly after the peer's
    /// post-TX tail, PTT drop, and RX unmute window; simulated/UDP backends return zero.
    fn rx_turnaround_guard(&self) -> Duration {
        Duration::ZERO
    }

    /// Half-duplex yield window after transmitting a SACK that expects an immediate peer follow-up
    /// (mid-file DATA_BURST or HARQ NACK), preventing head-on collisions when both stations have
    /// queued outbound traffic. Simulated/UDP backends return zero.
    fn post_sack_yield(&self) -> Duration {
        Duration::ZERO
    }

    /// Current transceiver dial frequency in Hz (CAT if live, otherwise manual fallback).
    fn get_dial_freq_hz(&self) -> Option<f64> {
        None
    }

    /// Non-blocking cached dial frequency for hot-loop context checks (defaults to `get_dial_freq_hz`).
    fn cached_dial_freq_hz(&self) -> Option<f64> {
        self.get_dial_freq_hz()
    }

    /// Tune radio via CAT if active, else update manual dial frequency.
    /// Returns `(ok, detail)` where `detail` is `"cat"`, `"manual"`, or an error reason.
    fn set_dial_freq_hz(&self, _freq_hz: f64) -> (bool, String) {
        (false, "QSY not supported by backend".to_owned())
    }

    /// True only when a live, non-stale CAT link is supplying the dial frequency.
    fn has_live_cat_freq(&self) -> bool {
        false
    }

    /// Current digital TX gain (`0.05..=5.00`).
    fn get_tx_gain(&self) -> f64 {
        1.0
    }

    /// Update live digital TX gain (clamped to `0.05..=5.00`), returning applied value.
    fn set_tx_gain(&self, gain: f64) -> f64 {
        gain.clamp(0.05, 5.0)
    }

    /// PTT hardware watchdog ceiling in seconds.
    fn get_tx_timeout_sec(&self) -> f64 {
        25.0
    }

    /// Reset adaptive busy-detector noise baselines after QSY or wide/narrow change.
    /// `band` carries the per-band memory key (e.g. `"20m"`, `"40m|narrow"`) when known.
    fn reset_busy_baseline(&self, _band: Option<&str>) {}

    /// Inform the busy detector of the starting band context without resetting learned state (fix11).
    fn request_busy_band_context(&self, _band: &str, _initial: bool) {}

    /// Apply live BUSY sensitivity preset/offset (`offset_db`, `votes_needed`, `votes_window`) (fix11).
    /// Returns `true` if a live detector accepted the update.
    fn request_busy_sensitivity(
        &self,
        _offset_db: f64,
        _votes_needed: usize,
        _votes_window: usize,
    ) -> bool {
        false
    }

    /// Active multi-slot narrowband monitor center frequencies (Hz), or empty for single-carrier 1500 Hz mode.
    fn get_narrow_slots_hz(&self) -> Vec<f32> {
        Vec::new()
    }

    /// Update active narrowband monitor slot center frequencies (Hz) live without resetting the
    /// channel-busy adaptive baseline. Returns `Some(applied_slots)` if supported by this backend,
    /// or `None` if unsupported.
    fn set_narrow_slots_hz(&self, _slots_hz: &[f64]) -> Option<Vec<f32>> {
        None
    }

    fn cat_status(&self) -> CatStatusSnapshot {
        CatStatusSnapshot::default()
    }

    fn rx_health(&self) -> RxHealthSnapshot {
        RxHealthSnapshot::default()
    }

    fn busy_levels(&self) -> BusyLevelsSnapshot {
        BusyLevelsSnapshot::default()
    }

    /// Take and reset periodic BUSY statistics (busy share, flips, hot share by branch) for 30 s snapshots.
    fn take_busy_period_stats(&self) -> Option<serde_json::Value> {
        None
    }

    /// Momentarily key PTT for `duration_ms` (100..=1000 ms) without audio for hardware verification.
    fn test_ptt(&self, _duration_ms: u16) -> bool {
        false
    }

    /// Update or clear the manual fallback dial frequency (Hz).
    fn set_manual_freq_hz(&self, _freq_hz: Option<f64>) {}

    /// Sample live RX audio for `duration` and return `(peak, rms)`, or `None` if not a live audio backend.
    fn probe_rx_level(&self, _duration: Duration) -> Option<(f64, f64)> {
        None
    }

    /// Exclude a narrow audio sub-band (e.g. `OHFD` at `2480..=2720 Hz`) from BUSY detection
    /// while in Narrow mode so deep-SNR beacons do not block 500 Hz QSO slots.
    fn set_busy_exclude_band_hz(&self, _band_hz: Option<(f64, f64)>) {}

    /// Sample live RX audio for `duration` and return level + upstream rail-clipping diagnostics.
    fn probe_rx_audio(&self, duration: Duration) -> Option<RxAudioProbe> {
        self.probe_rx_level(duration).map(|(peak, rms)| RxAudioProbe {
            peak,
            rms,
            rail_clip: None,
        })
    }
}

/// Summary of attenuated upstream hard-clipping (a flat digital rail below 0 dBFS). Computed by
/// `ohf_rig::detect_upstream_rail_clipping` on the device's raw (pre-resampler) capture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RxRailClipReport {
    pub clipped: bool,
    /// The window is dominated by a few steady tones, so clipping was not judged: a quantized tone
    /// whose period is a whole number of samples has too few distinct values to tell apart.
    pub skipped_tonal: bool,
    pub rail_peak: f64,
    /// Samples within half an LSB of each polarity's peak.
    pub rail_samples: usize,
    /// Samples in the band just below each rail (`max(5% of RMS, 3 LSB)` wide).
    pub near_rail_samples: usize,
    /// Width-normalized density ratio: `rail_samples / max(near_rail_samples / (width / LSB), 1)`.
    pub density_ratio: f64,
    /// Share of window energy in the 4 strongest spectral peaks.
    pub tonal_fraction: f64,
}

/// Result of the startup live RX audio probe.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RxAudioProbe {
    pub peak: f64,
    pub rms: f64,
    pub rail_clip: Option<RxRailClipReport>,
}

// ---------------------------------------------------------------------------
// Deterministic In-Memory Channel Hub & Simulated Rig Backend (for tests/loopback)
// ---------------------------------------------------------------------------

/// Optional channel impairment hook invoked on every transmitted baseband burst.
/// Return `None` to drop the burst entirely, or `Some(mutated_iq)` to deliver it.
pub type SimImpairmentFn =
    Arc<dyn Fn(&str, &str, &[Complex64]) -> Option<Vec<Complex64>> + Send + Sync>;

struct SimEndpoint {
    queue: Mutex<VecDeque<RxBurstPacket>>,
    cv: Condvar,
}

impl SimEndpoint {
    fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
        }
    }

    fn push(&self, pkt: RxBurstPacket) {
        let mut q = self.queue.lock().unwrap();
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

struct SimHubInner {
    endpoints: BTreeMap<String, Arc<SimEndpoint>>,
    dial_freqs: BTreeMap<String, Option<f64>>,
    freq_selective: bool,
    impairment: Option<SimImpairmentFn>,
    use_usb_audio: bool,
    carrier_hz: f64,
    mode_hint: DecodeMode,
}

/// Shared RF broadcast medium connecting two or more `SimRigBackend` stations in-process.
#[derive(Clone)]
pub struct SimChannelHub {
    inner: Arc<Mutex<SimHubInner>>,
}

impl Default for SimChannelHub {
    fn default() -> Self {
        Self::new()
    }
}

impl SimChannelHub {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(SimHubInner {
                endpoints: BTreeMap::new(),
                dial_freqs: BTreeMap::new(),
                freq_selective: false,
                impairment: None,
                use_usb_audio: false,
                carrier_hz: USB_CARRIER_HZ as f64,
                mode_hint: DecodeMode::Auto,
            })),
        }
    }

    pub fn set_impairment(&self, f: Option<SimImpairmentFn>) {
        self.inner.lock().unwrap().impairment = f;
    }

    pub fn set_use_usb_audio(&self, enabled: bool) {
        self.inner.lock().unwrap().use_usb_audio = enabled;
    }

    pub fn set_carrier_hz(&self, carrier_hz: f64) {
        self.inner.lock().unwrap().carrier_hz = carrier_hz;
    }

    pub fn set_mode_hint(&self, mode: DecodeMode) {
        self.inner.lock().unwrap().mode_hint = mode;
    }

    /// When enabled, `broadcast` delivers bursts only to receivers tuned within 500 Hz of the
    /// sender's current `dial_freq_hz` (used to verify real CAT QSY & rollback in integration tests).
    pub fn set_freq_selective(&self, enabled: bool) {
        self.inner.lock().unwrap().freq_selective = enabled;
    }

    fn update_dial_freq(&self, name: &str, dial_hz: Option<f64>) {
        self.inner
            .lock()
            .unwrap()
            .dial_freqs
            .insert(name.to_owned(), dial_hz);
    }

    /// Create and register a station backend on this hub.
    pub fn attach(&self, name: &str) -> Arc<SimRigBackend> {
        let ep = Arc::new(SimEndpoint::new());
        {
            let mut g = self.inner.lock().unwrap();
            g.endpoints.insert(name.to_owned(), Arc::clone(&ep));
            g.dial_freqs.insert(name.to_owned(), Some(14_105_000.0));
        }
        Arc::new(SimRigBackend {
            name: name.to_owned(),
            hub: self.clone(),
            endpoint: ep,
            state: Mutex::new(SimRigState {
                dial_freq_hz: Some(14_105_000.0),
                live_cat: false,
                tx_gain: 1.0,
                tx_timeout_sec: 25.0,
                narrow_slots_hz: Vec::new(),
                was_aborted: false,
                was_keyed: false,
                tx_burst_count: 0,
                cw_tx_count: 0,
                busy_resets: 0,
                last_reset_band: None,
                band_contexts: Vec::new(),
                applied_busy_sensitivity: None,
                peer_frame_notifies: 0,
                tx_delay: Duration::ZERO,
            }),
            busy: AtomicBool::new(false),
            burst_active: AtomicBool::new(false),
            burst_span: Mutex::new(None),
            tx_active: AtomicBool::new(false),
            tx_inhibit: AtomicBool::new(false),
            tx_stopped: AtomicBool::new(false),
            abort_flag: AtomicBool::new(false),
        })
    }

    fn broadcast(&self, sender: &str, baseband_iq: &[Complex64], usb_audio: &[f64]) {
        let (targets, impairment, use_usb_audio, carrier_hz, mode_hint) = {
            let g = self.inner.lock().unwrap();
            let sender_freq = g.dial_freqs.get(sender).copied().flatten();
            let targets: Vec<(String, Arc<SimEndpoint>)> = g
                .endpoints
                .iter()
                .filter(|(k, _)| k.as_str() != sender)
                .filter(|(k, _)| {
                    if !g.freq_selective {
                        return true;
                    }
                    let rx_freq = g.dial_freqs.get(k.as_str()).copied().flatten();
                    match (sender_freq, rx_freq) {
                        (Some(sf), Some(rf)) => (sf - rf).abs() < 500.0,
                        _ => false,
                    }
                })
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect();
            (
                targets,
                g.impairment.clone(),
                g.use_usb_audio,
                g.carrier_hz,
                g.mode_hint,
            )
        };

        for (dst_name, ep) in targets {
            if use_usb_audio {
                let pkt = RxBurstPacket::from_audio(
                    usb_audio.to_vec(),
                    AUDIO_FS_HZ as f64,
                    carrier_hz,
                    mode_hint,
                );
                ep.push(pkt);
            } else {
                let delivered = match &impairment {
                    Some(f) => match f(sender, &dst_name, baseband_iq) {
                        Some(v) => v,
                        None => continue,
                    },
                    None => baseband_iq.to_vec(),
                };
                if delivered.is_empty() {
                    continue;
                }
                let pkt = RxBurstPacket::from_baseband(delivered, carrier_hz, mode_hint);
                ep.push(pkt);
            }
        }
    }
}

struct SimRigState {
    dial_freq_hz: Option<f64>,
    live_cat: bool,
    tx_gain: f64,
    tx_timeout_sec: f64,
    narrow_slots_hz: Vec<f32>,
    was_aborted: bool,
    was_keyed: bool,
    tx_burst_count: u64,
    cw_tx_count: u64,
    busy_resets: u64,
    last_reset_band: Option<String>,
    band_contexts: Vec<(String, bool)>,
    applied_busy_sensitivity: Option<(f64, usize, usize)>,
    peer_frame_notifies: u64,
    tx_delay: Duration,
}

/// Half of the occupied bandwidth of a 500 Hz narrow burst/session.
pub const NARROW_BURST_HALF_BW_HZ: f64 = 250.0;
/// Half of the occupied bandwidth of a Wide burst/session (conservative: most of the passband).
pub const WIDE_BURST_HALF_BW_HZ: f64 = 1_250.0;

/// True if a burst centered on `burst_hz` overlaps a session centered on `session_hz`. Adjacent
/// default narrow slots (550 Hz apart) do not overlap each other; a Wide burst or session overlaps
/// every slot.
pub fn burst_overlaps_session(burst_hz: f64, burst_narrow: bool, session_hz: f64, session_narrow: bool) -> bool {
    let half = |narrow: bool| {
        if narrow {
            NARROW_BURST_HALF_BW_HZ
        } else {
            WIDE_BURST_HALF_BW_HZ
        }
    };
    (burst_hz - session_hz).abs() < half(burst_narrow) + half(session_narrow)
}

/// Deterministic in-memory `L2RigBackend` attached to a `SimChannelHub`.
pub struct SimRigBackend {
    pub name: String,
    hub: SimChannelHub,
    endpoint: Arc<SimEndpoint>,
    state: Mutex<SimRigState>,
    busy: AtomicBool,
    burst_active: AtomicBool,
    /// Where the simulated burst sits (`(center_hz, narrow)`); `None` = unknown, overlaps every session.
    burst_span: Mutex<Option<(f64, bool)>>,
    tx_active: AtomicBool,
    tx_inhibit: AtomicBool,
    tx_stopped: AtomicBool,
    abort_flag: AtomicBool,
}

impl SimRigBackend {
    pub fn set_busy(&self, busy: bool) {
        self.busy.store(busy, Ordering::SeqCst);
    }

    /// Simulate an incoming burst at a known frequency (`None` clears it).
    pub fn set_burst_span(&self, span: Option<(f64, bool)>) {
        *self.burst_span.lock().unwrap() = span;
        self.burst_active.store(span.is_some(), Ordering::SeqCst);
    }

    pub fn set_burst_active(&self, active: bool) {
        *self.burst_span.lock().unwrap() = None;
        self.burst_active.store(active, Ordering::SeqCst);
    }

    pub fn set_cat_freq(&self, dial_hz: Option<f64>, live_cat: bool) {
        let mut st = self.state.lock().unwrap();
        st.dial_freq_hz = dial_hz;
        st.live_cat = live_cat;
        drop(st);
        self.hub.update_dial_freq(&self.name, dial_hz);
    }

    pub fn set_tx_delay(&self, delay: Duration) {
        self.state.lock().unwrap().tx_delay = delay;
    }

    pub fn tx_burst_count(&self) -> u64 {
        self.state.lock().unwrap().tx_burst_count
    }

    pub fn cw_tx_count(&self) -> u64 {
        self.state.lock().unwrap().cw_tx_count
    }

    pub fn busy_resets(&self) -> u64 {
        self.state.lock().unwrap().busy_resets
    }

    pub fn last_reset_band(&self) -> Option<String> {
        self.state.lock().unwrap().last_reset_band.clone()
    }

    pub fn band_contexts(&self) -> Vec<(String, bool)> {
        self.state.lock().unwrap().band_contexts.clone()
    }

    pub fn applied_busy_sensitivity(&self) -> Option<(f64, usize, usize)> {
        self.state.lock().unwrap().applied_busy_sensitivity
    }

    pub fn peer_frame_notifies(&self) -> u64 {
        self.state.lock().unwrap().peer_frame_notifies
    }

    /// Inject a raw `RxBurstPacket` directly into this station's RX queue.
    pub fn inject_rx(&self, pkt: RxBurstPacket) {
        self.endpoint.push(pkt);
    }
}

impl L2RigBackend for SimRigBackend {
    fn transmit(&self, baseband_iq: &[Complex64], usb_audio: &[f64]) {
        if self.tx_stopped.load(Ordering::SeqCst) || self.tx_inhibit.load(Ordering::SeqCst) {
            let mut st = self.state.lock().unwrap();
            st.was_aborted = true;
            st.was_keyed = false;
            return;
        }
        self.abort_flag.store(false, Ordering::SeqCst);
        self.tx_active.store(true, Ordering::SeqCst);

        let delay = self.state.lock().unwrap().tx_delay;
        let mut aborted = false;
        if !delay.is_zero() {
            let start = Instant::now();
            while start.elapsed() < delay {
                if self.abort_flag.load(Ordering::SeqCst)
                    || self.tx_stopped.load(Ordering::SeqCst)
                    || self.tx_inhibit.load(Ordering::SeqCst)
                {
                    aborted = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        if !aborted
            && (self.abort_flag.load(Ordering::SeqCst)
                || self.tx_stopped.load(Ordering::SeqCst)
                || self.tx_inhibit.load(Ordering::SeqCst))
        {
            aborted = true;
        }

        if !aborted && (!baseband_iq.is_empty() || !usb_audio.is_empty()) {
            self.hub.broadcast(&self.name, baseband_iq, usb_audio);
        }

        self.tx_active.store(false, Ordering::SeqCst);
        let mut st = self.state.lock().unwrap();
        st.was_aborted = aborted;
        st.was_keyed = true;
        if !aborted {
            st.tx_burst_count += 1;
        }
    }

    fn transmit_cw(&self, cw_audio: &[f64]) -> bool {
        if self.tx_stopped.load(Ordering::SeqCst) || self.tx_inhibit.load(Ordering::SeqCst) {
            let mut st = self.state.lock().unwrap();
            st.was_aborted = true;
            st.was_keyed = false;
            return false;
        }
        self.abort_flag.store(false, Ordering::SeqCst);
        self.tx_active.store(true, Ordering::SeqCst);
        let aborted = self.abort_flag.load(Ordering::SeqCst)
            || self.tx_stopped.load(Ordering::SeqCst)
            || self.tx_inhibit.load(Ordering::SeqCst);
        self.tx_active.store(false, Ordering::SeqCst);
        let mut st = self.state.lock().unwrap();
        st.was_aborted = aborted;
        st.was_keyed = true;
        if !aborted && !cw_audio.is_empty() {
            st.cw_tx_count += 1;
        }
        !aborted
    }

    fn transmit_continuous(&self, loop_audio: &[f64], max_sec: f64) -> ContinuousTxResult {
        if self.tx_stopped.load(Ordering::SeqCst) || self.tx_inhibit.load(Ordering::SeqCst) {
            return ContinuousTxResult {
                keyed: false,
                aborted: true,
                elapsed_sec: 0.0,
                timed_out: false,
            };
        }
        let _ = loop_audio;
        self.abort_flag.store(false, Ordering::SeqCst);
        self.tx_active.store(true, Ordering::SeqCst);
        let start = Instant::now();
        let limit = Duration::from_secs_f64(max_sec.max(0.05));
        let mut aborted = false;
        let mut timed_out = false;
        loop {
            if self.abort_flag.load(Ordering::SeqCst)
                || self.tx_stopped.load(Ordering::SeqCst)
                || self.tx_inhibit.load(Ordering::SeqCst)
            {
                aborted = true;
                break;
            }
            if start.elapsed() >= limit {
                timed_out = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.tx_active.store(false, Ordering::SeqCst);
        ContinuousTxResult {
            keyed: true,
            aborted,
            elapsed_sec: start.elapsed().as_secs_f64(),
            timed_out,
        }
    }

    fn receive(&self, timeout: Duration) -> Option<RxBurstPacket> {
        self.endpoint.pop_timeout(timeout)
    }

    fn is_channel_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    fn is_burst_active(&self) -> bool {
        self.burst_active.load(Ordering::SeqCst)
    }

    fn is_burst_active_near(&self, carrier_hz: f64, narrow: bool) -> bool {
        if !self.burst_active.load(Ordering::SeqCst) {
            return false;
        }
        match *self.burst_span.lock().unwrap() {
            Some((hz, n)) => burst_overlaps_session(hz, n, carrier_hz, narrow),
            None => true,
        }
    }

    fn is_tx_active(&self) -> bool {
        self.tx_active.load(Ordering::SeqCst)
    }

    fn was_tx_aborted(&self) -> bool {
        self.state.lock().unwrap().was_aborted
    }

    fn was_tx_keyed(&self) -> bool {
        self.state.lock().unwrap().was_keyed
    }

    fn abort_tx(&self) {
        self.abort_flag.store(true, Ordering::SeqCst);
    }

    fn stop_tx(&self) {
        self.tx_stopped.store(true, Ordering::SeqCst);
        self.abort_flag.store(true, Ordering::SeqCst);
    }

    fn clear_tx_stop(&self) {
        self.tx_stopped.store(false, Ordering::SeqCst);
        self.abort_flag.store(false, Ordering::SeqCst);
    }

    fn set_tx_inhibit(&self, enabled: bool) {
        self.tx_inhibit.store(enabled, Ordering::SeqCst);
        if enabled {
            self.abort_flag.store(true, Ordering::SeqCst);
        }
    }

    fn notify_peer_frame_decoded(&self) {
        self.state.lock().unwrap().peer_frame_notifies += 1;
    }

    fn get_dial_freq_hz(&self) -> Option<f64> {
        self.state.lock().unwrap().dial_freq_hz
    }

    fn set_dial_freq_hz(&self, freq_hz: f64) -> (bool, String) {
        if !freq_hz.is_finite() || freq_hz <= 0.0 {
            return (false, "Invalid frequency".to_owned());
        }
        let mut st = self.state.lock().unwrap();
        st.dial_freq_hz = Some(freq_hz);
        let detail = if st.live_cat { "cat" } else { "manual" };
        drop(st);
        self.hub.update_dial_freq(&self.name, Some(freq_hz));
        (true, detail.to_owned())
    }

    fn has_live_cat_freq(&self) -> bool {
        let st = self.state.lock().unwrap();
        st.live_cat && st.dial_freq_hz.is_some_and(|f| f > 0.0)
    }

    fn get_tx_gain(&self) -> f64 {
        self.state.lock().unwrap().tx_gain
    }

    fn set_tx_gain(&self, gain: f64) -> f64 {
        let clamped = gain.clamp(0.05, 5.0);
        self.state.lock().unwrap().tx_gain = clamped;
        clamped
    }

    fn get_tx_timeout_sec(&self) -> f64 {
        self.state.lock().unwrap().tx_timeout_sec
    }

    fn reset_busy_baseline(&self, band: Option<&str>) {
        let mut st = self.state.lock().unwrap();
        st.busy_resets += 1;
        st.last_reset_band = band.map(ToOwned::to_owned);
    }

    fn request_busy_band_context(&self, band: &str, initial: bool) {
        self.state
            .lock()
            .unwrap()
            .band_contexts
            .push((band.to_owned(), initial));
    }

    fn request_busy_sensitivity(
        &self,
        offset_db: f64,
        votes_needed: usize,
        votes_window: usize,
    ) -> bool {
        self.state.lock().unwrap().applied_busy_sensitivity =
            Some((offset_db, votes_needed, votes_window));
        true
    }

    fn get_narrow_slots_hz(&self) -> Vec<f32> {
        self.state.lock().unwrap().narrow_slots_hz.clone()
    }

    fn set_narrow_slots_hz(&self, slots_hz: &[f64]) -> Option<Vec<f32>> {
        let mut clean: Vec<f32> = Vec::new();
        for &f in slots_hz {
            if !f.is_finite() || !(250.0..=2800.0).contains(&f) {
                continue;
            }
            let f32v = f as f32;
            if clean.iter().any(|&x| (x - f32v).abs() < 1.0) {
                continue;
            }
            clean.push(f32v);
            if clean.len() >= 8 {
                break;
            }
        }
        let mut st = self.state.lock().unwrap();
        st.narrow_slots_hz = clean.clone();
        Some(clean)
    }

    fn cat_status(&self) -> CatStatusSnapshot {
        let st = self.state.lock().unwrap();
        if st.live_cat {
            CatStatusSnapshot {
                cat_live: Some(true),
                cat_rig_model: Some(1),
                cat_rig_name: Some("SimRig".to_owned()),
            }
        } else {
            CatStatusSnapshot::default()
        }
    }
}
