//! Asymmetric bidirectional HF link (`DuplexHfLink`) implementing `ohf_l2::L2RigBackend`
//! on a shared deterministic `SimClock`, with exact ground-truth channel logging per burst.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use num_complex::Complex64;
use ohf_l2::{CatStatusSnapshot, L2RigBackend, RxBurstPacket, SimClock};
use ohf_phy::DecodeMode;
use ohf_proto::{BASEBAND_FS_HZ, USB_CARRIER_HZ};
use serde::{Deserialize, Serialize};

use crate::capacity::shannon::{shannon_fading_bps, REF_NOISE_BW_HZ};
use crate::channel::empirical::EmpiricalChannelTrace;
use crate::channel::impairments::{
    add_cw_qrm, apply_if_passband_filter, apply_rf_impairments, if_filter_power_response,
    CwQrmConfig, IfFilterConfig, QsbProfile,
};
use crate::channel::pa::{apply_rapp_pa, PaPreset};
use crate::channel::prng::Rng64;
use crate::channel::qrn::{generate_noise, pep_noise_variance_per_sample, QrnConfig, QrnPreset};
use crate::channel::watterson::{ChannelConfig, ChannelPreset, WattersonPath};

/// Direction of a burst across a two-station `DuplexHfLink`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinkDirection {
    AToB,
    BToA,
}

/// Complete physical RF path configuration for one direction of a two-station HF QSO.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathProfile {
    /// Mean PEP-referenced SNR in 2500 Hz reference bandwidth (dB).
    pub snr_pep_db: f64,
    pub pa: PaPreset,
    pub channel: ChannelConfig,
    pub qrn: QrnConfig,
    pub qsb: QsbProfile,
    /// Carrier frequency offset (Hz) between TX and RX dials.
    pub cfo_hz: f64,
    /// Soundcard sample-rate offset (ppm).
    pub sro_ppm: f64,
    /// Optional multiplicative mains hum `(freq_hz, linear_depth)`.
    pub hum: Option<(f64, f64)>,
    /// Optional SSB transceiver IF passband filter (e.g. narrow 2.2 kHz crystal/DSP filter).
    #[serde(default)]
    pub if_filter: Option<IfFilterConfig>,
    /// Optional active in-band CW (Morse) QRM interferer inside the passband.
    #[serde(default)]
    pub cw_qrm: Option<CwQrmConfig>,
    /// Half-duplex PTT/relay turnaround time before this station starts keying (seconds).
    pub ptt_turnaround_sec: f64,
    /// One-way ionospheric flight time (seconds).
    pub prop_delay_sec: f64,
    /// Optional external QRM / busy-channel windows `(start_sec, end_sec)` in virtual RF time.
    pub external_busy_windows: Vec<(f64, f64)>,
    /// Occupied signal bandwidth used for ground-truth Shannon capacity integration (Hz).
    pub occ_bw_hz: f64,
}

impl PathProfile {
    pub fn new(snr_pep_db: f64, channel: ChannelPreset, pa: PaPreset) -> Self {
        Self {
            snr_pep_db,
            pa,
            channel: channel.config(),
            qrn: QrnPreset::Clean.config(),
            qsb: QsbProfile::Static,
            cfo_hz: 0.0,
            sro_ppm: 0.0,
            hum: None,
            if_filter: None,
            cw_qrm: None,
            ptt_turnaround_sec: 0.25,
            prop_delay_sec: 0.015,
            external_busy_windows: Vec::new(),
            occ_bw_hz: 2400.0,
        }
    }

    pub fn with_qrn(mut self, qrn: QrnPreset) -> Self {
        self.qrn = qrn.config();
        self
    }

    pub fn with_qsb(mut self, qsb: QsbProfile) -> Self {
        self.qsb = qsb;
        self
    }

    pub fn with_cfo_sro(mut self, cfo_hz: f64, sro_ppm: f64) -> Self {
        self.cfo_hz = cfo_hz;
        self.sro_ppm = sro_ppm;
        self
    }

    pub fn with_occ_bw(mut self, occ_bw_hz: f64) -> Self {
        self.occ_bw_hz = occ_bw_hz;
        self
    }

    pub fn with_channel(mut self, channel: ChannelConfig) -> Self {
        self.channel = channel;
        self
    }

    pub fn with_hum(mut self, freq_hz: f64, linear_depth: f64) -> Self {
        self.hum = Some((freq_hz, linear_depth));
        self
    }

    pub fn with_busy_windows(mut self, windows: Vec<(f64, f64)>) -> Self {
        self.external_busy_windows = windows;
        self
    }

    pub fn with_if_filter(mut self, passband_bw_hz: f64, center_offset_hz: f64) -> Self {
        self.if_filter = Some(IfFilterConfig {
            passband_bw_hz,
            center_offset_hz,
        });
        self
    }

    pub fn with_cw_qrm(mut self, offset_hz: f64, sir_pep_db: f64, wpm: f64) -> Self {
        self.cw_qrm = Some(CwQrmConfig {
            offset_hz,
            sir_pep_db,
            wpm,
        });
        self
    }
}

/// Exact ground-truth RF channel record captured on every transmitted burst.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BurstChannelTruth {
    pub burst_index: usize,
    pub direction: LinkDirection,
    pub sender: String,
    pub t_start_sec: f64,
    pub t_end_sec: f64,
    pub duration_sec: f64,
    pub turnaround_sec: f64,
    pub pa_obo_db: f64,
    pub pa_evm_db: f64,
    /// True instantaneous PEP-referenced SNR (including QSB) in 2500 Hz BW (dB).
    pub pep_snr_true_db: f64,
    /// True received average-signal SNR (post-PA, post-QSB, post-fading) in 2500 Hz BW (dB).
    pub rx_snr_true_db: f64,
    /// Effective post-blanker SNR in 2500 Hz BW (equals `rx_snr_true_db` for AWGN; includes
    /// ideal signal-aware impulsive blanker gain on Middleton Class A QRN / empirical crashes).
    pub post_blanker_snr_db: f64,
    pub true_delay_spread_ms: f64,
    pub true_doppler_hz: f64,
    pub h_power_bins: Vec<f64>,
    /// Rung 1A: Exact fading Shannon capacity at actual received power (bps).
    pub shannon_rx_bps: f64,
    /// Rung 1B: Exact fading Shannon capacity at rated 100 W PEP reference (bps).
    pub shannon_pep_bps: f64,
}

fn measure_burst_papr_999_db(iq: &[Complex64]) -> f64 {
    if iq.len() < 64 {
        return 5.0;
    }
    // Trim leading/trailing ramp edges
    let trim = (iq.len() / 12).min(256);
    let slice = &iq[trim..iq.len() - trim];
    let mut pwrs: Vec<f64> = slice.iter().map(|c| c.norm_sqr()).collect();
    let mean_p = (pwrs.iter().sum::<f64>() / (pwrs.len().max(1) as f64)).max(1e-12);
    pwrs.sort_by(|a, b| a.total_cmp(b));
    let idx = ((pwrs.len() as f64) * 0.999).floor() as usize;
    let p999 = pwrs[idx.min(pwrs.len() - 1)];
    10.0 * (p999 / mean_p).max(1.0).log10()
}

fn ibo_from_papr(pa: PaPreset, papr_999_db: f64) -> f64 {
    let base = match pa {
        PaPreset::LinearBypass => papr_999_db,
        PaPreset::Tier1ClassAb | PaPreset::OverdrivenAlc => papr_999_db + 1.65,
        PaPreset::Tier2Dpd => (papr_999_db - 1.05).max(2.5),
    };
    (base - pa.config().overdrive_db).max(1.0)
}

fn post_blanker_gain_db(rx_burst: &[Complex64], clean_sig: &[Complex64], raw_noise_var: f64) -> f64 {
    if rx_burst.len() != clean_sig.len() || rx_burst.len() < 64 || raw_noise_var <= 1e-18 {
        return 0.0;
    }
    let mut mags: Vec<f64> = rx_burst.iter().map(|c| c.norm()).collect();
    let mid = mags.len() / 2;
    let (_, med_ref, _) = mags.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
    let thresh_sq = (3.5 * (*med_ref).max(1e-9)).powi(2);
    let mut err_sum = 0.0f64;
    let mut n_blanked = 0usize;
    for (&r, &s) in rx_burst.iter().zip(clean_sig.iter()) {
        if r.norm_sqr() > thresh_sq {
            n_blanked += 1;
            err_sum += s.norm_sqr();
        } else {
            err_sum += (r - s).norm_sqr();
        }
    }
    if n_blanked == 0 {
        return 0.0;
    }
    let err_var = (err_sum / (rx_burst.len() as f64)).max(1e-18);
    // Cap at physical RRC-bandlimited impulsive blanker ceiling (~6 dB net SNR gain over total-power QRN)
    (10.0 * (raw_noise_var / err_var).log10()).clamp(0.0, 6.0)
}

struct DirectionalState {
    profile: PathProfile,
    watterson: WattersonPath,
    empirical: Option<EmpiricalChannelTrace>,
    rng: Rng64,
}

struct DuplexInner {
    a_name: String,
    b_name: String,
    a_to_b: DirectionalState,
    b_to_a: DirectionalState,
    a_rx: VecDeque<RxBurstPacket>,
    b_rx: VecDeque<RxBurstPacket>,
    last_tx_dir: Option<LinkDirection>,
    burst_truths: Vec<BurstChannelTruth>,
    dial_freq_hz: f64,
    mode_hint: DecodeMode,
}

/// Shared bidirectional RF medium connecting two `DuplexStationBackend` endpoints on `SimClock`.
#[derive(Clone)]
pub struct DuplexHfLink {
    pub clock: Arc<SimClock>,
    inner: Arc<Mutex<DuplexInner>>,
}

impl DuplexHfLink {
    pub fn new(
        clock: Arc<SimClock>,
        a_name: impl Into<String>,
        b_name: impl Into<String>,
        a_to_b: PathProfile,
        b_to_a: PathProfile,
        seed: u64,
    ) -> Self {
        let mut rng_a = Rng64::from_seed(seed ^ 0x000A_11CE_0001);
        let mut rng_b = Rng64::from_seed(seed ^ 0x000B_0B00_0002);
        let w_a = WattersonPath::new(a_to_b.channel.clone(), &mut rng_a);
        let w_b = WattersonPath::new(b_to_a.channel.clone(), &mut rng_b);
        Self {
            clock,
            inner: Arc::new(Mutex::new(DuplexInner {
                a_name: a_name.into(),
                b_name: b_name.into(),
                a_to_b: DirectionalState {
                    profile: a_to_b,
                    watterson: w_a,
                    empirical: None,
                    rng: rng_a,
                },
                b_to_a: DirectionalState {
                    profile: b_to_a,
                    watterson: w_b,
                    empirical: None,
                    rng: rng_b,
                },
                a_rx: VecDeque::new(),
                b_rx: VecDeque::new(),
                last_tx_dir: None,
                burst_truths: Vec::new(),
                dial_freq_hz: 14_105_000.0,
                mode_hint: DecodeMode::Auto,
            })),
        }
    }

    pub fn set_empirical_traces(
        &self,
        a_to_b: Option<EmpiricalChannelTrace>,
        b_to_a: Option<EmpiricalChannelTrace>,
    ) {
        let mut g = self.inner.lock().unwrap();
        g.a_to_b.empirical = a_to_b;
        g.b_to_a.empirical = b_to_a;
    }

    pub fn set_dial_freq_hz(&self, freq_hz: f64) {
        self.inner.lock().unwrap().dial_freq_hz = freq_hz;
    }

    pub fn set_mode_hint(&self, mode: DecodeMode) {
        self.inner.lock().unwrap().mode_hint = mode;
    }

    /// Create the pair of `L2RigBackend` endpoints `(backend_a, backend_b)`.
    pub fn endpoints(&self) -> (Arc<DuplexStationBackend>, Arc<DuplexStationBackend>) {
        let (a_name, b_name) = {
            let g = self.inner.lock().unwrap();
            (g.a_name.clone(), g.b_name.clone())
        };
        let a = Arc::new(DuplexStationBackend::new(self.clone(), LinkDirection::AToB, a_name));
        let b = Arc::new(DuplexStationBackend::new(self.clone(), LinkDirection::BToA, b_name));
        (a, b)
    }

    pub fn burst_truths(&self) -> Vec<BurstChannelTruth> {
        self.inner.lock().unwrap().burst_truths.clone()
    }

    pub fn has_pending_rx(&self) -> bool {
        let g = self.inner.lock().unwrap();
        !g.a_rx.is_empty() || !g.b_rx.is_empty()
    }

    fn is_busy_for(&self, dir: LinkDirection) -> bool {
        let t = self.clock.elapsed_sec();
        let g = self.inner.lock().unwrap();
        let windows = match dir {
            LinkDirection::AToB => &g.a_to_b.profile.external_busy_windows,
            LinkDirection::BToA => &g.b_to_a.profile.external_busy_windows,
        };
        windows.iter().any(|&(lo, hi)| t >= lo && t <= hi)
    }

    fn transmit_burst(&self, dir: LinkDirection, sender: &str, baseband_iq: &[Complex64]) {
        if baseband_iq.is_empty() {
            return;
        }
        let fs_bb = BASEBAND_FS_HZ as f64;
        let dur_sec = (baseband_iq.len() as f64) / fs_bb;

        let (turnaround, prop_delay, mode_hint) = {
            let g = self.inner.lock().unwrap();
            let prof = match dir {
                LinkDirection::AToB => &g.a_to_b.profile,
                LinkDirection::BToA => &g.b_to_a.profile,
            };
            let turn = if g.last_tx_dir.is_some_and(|prev| prev != dir) {
                prof.ptt_turnaround_sec
            } else {
                0.0
            };
            (turn, prof.prop_delay_sec, g.mode_hint)
        };

        if turnaround > 0.0 {
            self.clock.advance_secs_f64(turnaround);
        }
        let t_start = self.clock.elapsed_sec();

        let mut g = self.inner.lock().unwrap();
        let burst_idx = g.burst_truths.len();
        let ds = match dir {
            LinkDirection::AToB => &mut g.a_to_b,
            LinkDirection::BToA => &mut g.b_to_a,
        };

        // 1. Rapp SSPA PA model scaled by burst 99.9% PAPR
        let pa_cfg = ds.profile.pa.config();
        let papr_db = measure_burst_papr_999_db(baseband_iq);
        let ibo_db = ibo_from_papr(ds.profile.pa, papr_db);
        let pa_out = apply_rapp_pa(baseband_iq, &pa_cfg, ibo_db);

        // 2. Continuous-time Watterson multipath (or empirical captured CIR)
        let (mut faded, mut h_power_bins, mean_ch_gain, true_tau_ms, true_dop_hz) =
            if let Some(emp) = &ds.empirical {
                let (y_e, hp) = emp.apply(&pa_out.y, fs_bb, t_start, ds.profile.occ_bw_hz, 64);
                (
                    y_e,
                    hp,
                    1.0,
                    emp.median_delay_spread_ms,
                    emp.median_doppler_hz,
                )
            } else {
                let w_out =
                    ds.watterson
                        .apply(&pa_out.y, fs_bb, t_start, ds.profile.occ_bw_hz, 64);
                (
                    w_out.y,
                    w_out.h_power_bins,
                    w_out.mean_power_gain,
                    w_out.rms_delay_spread_ms,
                    w_out.doppler_spread_hz,
                )
            };

        // 3. Slow QSB envelope
        let qsb_pwr_factor = ds.profile.qsb.apply_to_signal(&mut faded, fs_bb, t_start);
        let qsb_db = 10.0 * qsb_pwr_factor.max(1e-12).log10();

        // 4. CFO, SRO, optional mains hum, and optional narrow SSB IF passband filter
        let mut impaired = apply_rf_impairments(
            &faded,
            fs_bb,
            t_start,
            ds.profile.cfo_hz,
            ds.profile.sro_ppm,
            ds.profile.hum,
        );
        if let Some(if_cfg) = &ds.profile.if_filter {
            impaired = apply_if_passband_filter(&impaired, fs_bb, if_cfg);
            let h_if = if_filter_power_response(if_cfg, ds.profile.occ_bw_hz, h_power_bins.len());
            for (h, g_if) in h_power_bins.iter_mut().zip(h_if.iter()) {
                *h *= *g_if;
            }
        }

        // 5. Add leading/trailing noise cushion (60 ms each side) + AWGN/QRN + optional CW QRM
        let pad_samp = (0.060 * fs_bb).round() as usize;
        let total_len = impaired.len() + 2 * pad_samp;
        let sigma2_nom = pep_noise_variance_per_sample(
            ds.profile.snr_pep_db,
            fs_bb,
            REF_NOISE_BW_HZ,
            pa_cfg.a_sat,
        );
        let noise = if let Some(emp) = &ds.empirical {
            emp.sample_noise(total_len, sigma2_nom, &mut ds.rng)
        } else {
            generate_noise(total_len, sigma2_nom, &ds.profile.qrn, &mut ds.rng).0
        };

        let mut rx_bb = noise;
        for (i, &s) in impaired.iter().enumerate() {
            rx_bb[pad_samp + i] += s;
        }
        if let Some(cw_cfg) = &ds.profile.cw_qrm {
            add_cw_qrm(
                &mut rx_bb,
                fs_bb,
                (t_start - 0.060).max(0.0),
                pa_cfg.a_sat,
                cw_cfg,
            );
        }

        // 6. Compute exact ground-truth RX SNR, post-blanker SNR, PEP SNR, and Rung 1 Shannon capacities
        let pep_snr_true_db = ds.profile.snr_pep_db + qsb_db;
        let rx_snr_true_db = pep_snr_true_db - pa_out.obo_db
            + 10.0 * mean_ch_gain.max(1e-12).log10();
        let blanker_gain_db = if ds.profile.qrn.enabled || ds.empirical.is_some() {
            post_blanker_gain_db(
                &rx_bb[pad_samp..pad_samp + impaired.len()],
                &impaired,
                sigma2_nom,
            )
        } else {
            0.0
        };
        let post_blanker_snr_db = rx_snr_true_db + blanker_gain_db;
        let occ_bw = ds.profile.occ_bw_hz;
        // Convert SNR from 2500 Hz reference bandwidth into occupied bandwidth for Shannon integral:
        // SNR_in_occ = SNR_2500 * (2500 / occ_bw)
        let bw_shift_db = 10.0 * (REF_NOISE_BW_HZ / occ_bw.max(1.0)).log10();
        let shannon_rx_bps = shannon_fading_bps(occ_bw, rx_snr_true_db + bw_shift_db, &h_power_bins);
        let shannon_pep_bps =
            shannon_fading_bps(occ_bw, pep_snr_true_db + bw_shift_db, &h_power_bins);

        let truth = BurstChannelTruth {
            burst_index: burst_idx,
            direction: dir,
            sender: sender.to_owned(),
            t_start_sec: t_start,
            t_end_sec: t_start + dur_sec,
            duration_sec: dur_sec,
            turnaround_sec: turnaround,
            pa_obo_db: pa_out.obo_db,
            pa_evm_db: pa_out.pa_evm_db,
            pep_snr_true_db,
            rx_snr_true_db,
            post_blanker_snr_db,
            true_delay_spread_ms: true_tau_ms,
            true_doppler_hz: true_dop_hz,
            h_power_bins,
            shannon_rx_bps,
            shannon_pep_bps,
        };
        g.burst_truths.push(truth);
        g.last_tx_dir = Some(dir);

        let pkt = RxBurstPacket::from_baseband(rx_bb, USB_CARRIER_HZ as f64, mode_hint);
        match dir {
            LinkDirection::AToB => g.b_rx.push_back(pkt),
            LinkDirection::BToA => g.a_rx.push_back(pkt),
        }
        drop(g);

        // Advance virtual RF clock by exact burst air time + one-way propagation delay
        self.clock.advance_secs_f64(dur_sec + prop_delay);
    }

    fn receive_burst(&self, dir: LinkDirection) -> Option<RxBurstPacket> {
        let mut g = self.inner.lock().unwrap();
        match dir {
            LinkDirection::AToB => g.a_rx.pop_front(),
            LinkDirection::BToA => g.b_rx.pop_front(),
        }
    }
}

/// One station's `L2RigBackend` attached to a `DuplexHfLink`.
pub struct DuplexStationBackend {
    link: DuplexHfLink,
    dir: LinkDirection,
    name: String,
    tx_inhibit: AtomicBool,
    tx_stopped: AtomicBool,
    abort_flag: AtomicBool,
    was_aborted: AtomicBool,
    was_keyed: AtomicBool,
    tx_gain: Mutex<f64>,
    cw_air_sec: Mutex<f64>,
}

impl DuplexStationBackend {
    fn new(link: DuplexHfLink, dir: LinkDirection, name: String) -> Self {
        Self {
            link,
            dir,
            name,
            tx_inhibit: AtomicBool::new(false),
            tx_stopped: AtomicBool::new(false),
            abort_flag: AtomicBool::new(false),
            was_aborted: AtomicBool::new(false),
            was_keyed: AtomicBool::new(false),
            tx_gain: Mutex::new(1.0),
            cw_air_sec: Mutex::new(0.0),
        }
    }

    pub fn cw_air_sec(&self) -> f64 {
        *self.cw_air_sec.lock().unwrap()
    }
}

impl L2RigBackend for DuplexStationBackend {
    fn transmit(&self, baseband_iq: &[Complex64], _usb_audio: &[f64]) {
        if self.tx_stopped.load(Ordering::SeqCst) || self.tx_inhibit.load(Ordering::SeqCst) {
            self.was_aborted.store(true, Ordering::SeqCst);
            self.was_keyed.store(false, Ordering::SeqCst);
            return;
        }
        self.abort_flag.store(false, Ordering::SeqCst);
        self.was_aborted.store(false, Ordering::SeqCst);
        self.was_keyed.store(true, Ordering::SeqCst);
        self.link.transmit_burst(self.dir, &self.name, baseband_iq);
    }

    fn transmit_cw(&self, cw_audio: &[f64]) -> bool {
        if self.tx_stopped.load(Ordering::SeqCst) || self.tx_inhibit.load(Ordering::SeqCst) {
            self.was_aborted.store(true, Ordering::SeqCst);
            self.was_keyed.store(false, Ordering::SeqCst);
            return false;
        }
        let dur = (cw_audio.len() as f64) / (ohf_proto::AUDIO_FS_HZ as f64);
        *self.cw_air_sec.lock().unwrap() += dur;
        self.link.clock.advance_secs_f64(dur);
        self.was_aborted.store(false, Ordering::SeqCst);
        self.was_keyed.store(true, Ordering::SeqCst);
        true
    }

    fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
        // Virtual-time harness drives ticks synchronously; never block on real wall time.
        self.link.receive_burst(self.dir)
    }

    fn is_channel_busy(&self) -> bool {
        self.link.is_busy_for(self.dir)
    }

    fn was_tx_aborted(&self) -> bool {
        self.was_aborted.load(Ordering::SeqCst)
    }

    fn was_tx_keyed(&self) -> bool {
        self.was_keyed.load(Ordering::SeqCst)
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
    }

    fn get_dial_freq_hz(&self) -> Option<f64> {
        Some(self.link.inner.lock().unwrap().dial_freq_hz)
    }

    fn set_dial_freq_hz(&self, freq_hz: f64) -> (bool, String) {
        if !freq_hz.is_finite() || freq_hz <= 0.0 {
            return (false, "Invalid frequency".to_owned());
        }
        self.link.set_dial_freq_hz(freq_hz);
        (true, "sim".to_owned())
    }

    fn has_live_cat_freq(&self) -> bool {
        true
    }

    fn get_tx_gain(&self) -> f64 {
        *self.tx_gain.lock().unwrap()
    }

    fn set_tx_gain(&self, gain: f64) -> f64 {
        let clamped = gain.clamp(0.05, 5.0);
        *self.tx_gain.lock().unwrap() = clamped;
        clamped
    }

    fn cat_status(&self) -> CatStatusSnapshot {
        CatStatusSnapshot {
            cat_live: Some(true),
            cat_rig_model: Some(1),
            cat_rig_name: Some("DuplexHfSim".to_owned()),
        }
    }
}
