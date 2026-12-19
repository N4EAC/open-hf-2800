//! Comprehensive unit & integration tests for `ohf-rig`:
//! - `ChannelBusyDetector` (`fix10` + `fix11`: white floor guardrails, lumpy DAX noise, 80 m QRN
//!   static crashes, slow contrast weak-signal detection, per-band memory + floor restart,
//!   hold-on-lapse, live sensitivity shifts, level invariance, NaN/clipping robustness, WAV replay)
//! - `MultiSlotBurstDetector` wide + 500 Hz narrow slot capture
//! - `PttWatchdog`, `RigctldPtt` + `CatPoller` (mock TCP `rigctld`), `FlrigPtt` (mock HTTP XML-RPC)
//! - CI-V BCD, Kenwood FA, frequency parser, `SincResampler`, and two-station `UdpAudioBackend`

use std::f64::consts::PI;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ohf_l2::{EngineConfig, LinkState, OpenHFLinkEngine};
use ohf_phy::{DecodeMode, HarqPhyModem};
use ohf_proto::{GearId, AUDIO_FS_HZ, USB_CARRIER_HZ};
use ohf_rig::{
    civ_addr_rig_name, decode_civ_bcd_freq, encode_civ_bcd_freq, format_kenwood_fa_set,
    parse_freq_input_hz, parse_kenwood_fa_response, parse_rigctld_caps, read_wav_mono,
    replay_busy, BusyDetectorConfig, CatPoller, ChannelBusyDetector, FlrigPtt,
    MultiSlotBurstDetector, PttDriver, PttError, PttWatchdog, RigctldPtt, SincResampler,
    StatBaseline, UdpAudioBackend,
};
use realfft::RealFftPlanner;

const FS: usize = AUDIO_FS_HZ as usize;

/// Simple deterministic PRNG (xorshift64* + Box-Muller) for reproducible synthetic RF tests.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn uniform(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    fn normal(&mut self) -> f64 {
        let u1 = self.uniform().max(1e-12);
        let u2 = self.uniform();
        (-2.0 * u1.ln()).sqrt() * (2.0 * PI * u2).cos()
    }
}

fn bandpass(x: &[f64], lo_hz: f64, hi_hz: f64) -> Vec<f64> {
    let n = x.len();
    let n_fft = n.next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(n_fft);
    let c2r = planner.plan_fft_inverse(n_fft);
    let mut input = vec![0.0_f64; n_fft];
    input[..n].copy_from_slice(x);
    let mut spec = r2c.make_output_vec();
    let mut scratch_f = r2c.make_scratch_vec();
    let _ = r2c.process_with_scratch(&mut input, &mut spec, &mut scratch_f);
    let df = (FS as f64) / (n_fft as f64);
    for (k, bin) in spec.iter_mut().enumerate() {
        let f = (k as f64) * df;
        if f < lo_hz || f > hi_hz {
            *bin = num_complex::Complex64::new(0.0, 0.0);
        }
    }
    let mut out = c2r.make_output_vec();
    let mut scratch_i = c2r.make_scratch_vec();
    let _ = c2r.process_with_scratch(&mut spec, &mut out, &mut scratch_i);
    let scale = 1.0 / (n_fft as f64);
    out.into_iter().take(n).map(|v| v * scale).collect()
}

fn synth_floor(rng: &mut Rng, secs: f64, dbfs: f64) -> Vec<f64> {
    let n = (secs * (FS as f64)) as usize;
    let raw: Vec<f64> = (0..n).map(|_| rng.normal()).collect();
    let mut bp = bandpass(&raw, 300.0, 2700.0);
    let rms = (bp.iter().map(|&v| v * v).sum::<f64>() / (bp.len() as f64)).sqrt().max(1e-12);
    let target = 10.0_f64.powf(dbfs / 20.0);
    for v in &mut bp {
        *v = (*v / rms) * target;
    }
    bp
}

fn synth_crashes(rng: &mut Rng, n: usize, rms: f64, rate_hz: f64, lo_db: f64, hi_db: f64) -> Vec<f64> {
    let mut out = vec![0.0_f64; n];
    let count = (rate_hz * (n as f64) / (FS as f64)).round() as usize;
    for _ in 0..count {
        let t0 = (rng.uniform() * (n as f64)) as usize;
        let tau = 0.004 + rng.uniform() * 0.036;
        let m = ((6.0 * tau * (FS as f64)) as usize).min(n.saturating_sub(t0));
        if m < 8 {
            continue;
        }
        let gain = rms * 10.0_f64.powf((lo_db + rng.uniform() * (hi_db - lo_db)) / 20.0);
        for k in 0..m {
            out[t0 + k] += gain * (-(k as f64) / (tau * (FS as f64))).exp() * rng.normal();
        }
    }
    bandpass(&out, 300.0, 2700.0)
}

fn synth_qrn80_night(rng: &mut Rng, secs: f64) -> Vec<f64> {
    let mut x = synth_floor(rng, secs, -55.0);
    let rms = (x.iter().map(|&v| v * v).sum::<f64>() / (x.len() as f64)).sqrt();
    let crashes = synth_crashes(rng, x.len(), rms, 12.0, 6.0, 25.0);
    for (a, b) in x.iter_mut().zip(crashes.iter()) {
        *a += *b;
    }
    x
}

fn synth_ft8(n: usize, amp: f64, rng: &mut Rng, f0: f64) -> Vec<f64> {
    let sym = (0.16 * (FS as f64)) as usize;
    let mut out = Vec::with_capacity(n);
    let mut phase = 0.0_f64;
    let mut f = f0;
    for i in 0..n {
        if i % sym == 0 {
            let tone = (rng.next_u64() % 8) as f64;
            f = f0 + 6.25 * tone;
        }
        phase += 2.0 * PI * f / (FS as f64);
        out.push(amp * phase.sin());
    }
    out
}

fn subband_amp(noise: &[f64], snr_db: f64) -> f64 {
    let var = noise.iter().map(|&v| v * v).sum::<f64>() / (noise.len().max(1) as f64);
    (2.0 * var / 2400.0 * 70.3 * 10.0_f64.powf(snr_db / 10.0)).sqrt()
}

fn feed_detector(det: &mut ChannelBusyDetector, x: &[f64]) -> Vec<bool> {
    let hop = det.hop;
    let n = x.len() / hop;
    let mut busy = Vec::with_capacity(n);
    for j in 0..n {
        det.push(&x[j * hop..(j + 1) * hop]);
        busy.push(det.is_busy());
    }
    busy
}

#[test]
fn busy_white_floor_guardrails_never_drop_below_fixed_defaults() {
    let mut rng = Rng::new(82);
    let x = synth_floor(&mut rng, 90.0, -70.0);
    let mut det = ChannelBusyDetector::new(BusyDetectorConfig::default());
    let busy = feed_detector(&mut det, &x);
    assert!(det.adapt_ready, "adaptive noise model should become ready within 90 s");
    assert!(det.tonal_thresh_db >= det.tonal_base_db);
    assert!(det.peak_thresh_db >= det.peak_base_db);
    let tail_start = (60.0 / det.hop_sec) as usize;
    let tail_busy = busy[tail_start..].iter().filter(|&&b| b).count() as f64
        / (busy.len() - tail_start) as f64;
    assert!(tail_busy <= 0.02, "white noise false BUSY too high: {tail_busy:.3}");
}

#[test]
fn busy_80m_night_static_crashes_mostly_clear_while_ft8_is_caught() {
    let mut rng = Rng::new(81);
    let mut x = synth_qrn80_night(&mut rng, 115.0);
    let amp = subband_amp(&x[10 * FS..60 * FS], 8.0);
    let (a_s, b_s) = (80.0, 92.6);
    let (ia, ib) = ((a_s * FS as f64) as usize, (b_s * FS as f64) as usize);
    let ft8 = synth_ft8(ib - ia, amp, &mut rng, 1250.0);
    for (dst, src) in x[ia..ib].iter_mut().zip(ft8.iter()) {
        *dst += *src;
    }

    let mut det = ChannelBusyDetector::new(BusyDetectorConfig::default());
    let busy = feed_detector(&mut det, &x);

    let q0 = (60.0 / det.hop_sec) as usize;
    let q1 = (78.0 / det.hop_sec) as usize;
    let quiet_share = busy[q0..q1].iter().filter(|&&b| b).count() as f64 / (q1 - q0) as f64;
    assert!(
        quiet_share <= 0.15,
        "80 m static read BUSY {:.1}% of quiet window",
        100.0 * quiet_share
    );

    let s0 = ((a_s + 1.0) / det.hop_sec) as usize;
    let s1 = (b_s / det.hop_sec) as usize;
    let sig_share = busy[s0..s1].iter().filter(|&&b| b).count() as f64 / (s1 - s0) as f64;
    assert!(
        sig_share >= 0.80,
        "+8 dB FT8 on 80 m static only read BUSY {:.1}%",
        100.0 * sig_share
    );
}

#[test]
fn busy_per_band_memory_and_hold_on_lapse_and_live_sensitivity() {
    let mut rng = Rng::new(85);
    let mut det = ChannelBusyDetector::new(BusyDetectorConfig::default());
    det.request_band_context(Some("40m"), true);
    let x40 = synth_floor(&mut rng, 80.0, -55.0);
    feed_detector(&mut det, &x40);
    assert!(det.adapt_ready);
    let on40 = (det.tonal_thresh_db, det.peak_thresh_db);

    // Hold-on-lapse when learning slots are starved
    det.clear_adapt_slots();
    det.update_adaptive_thresholds();
    assert!(det.adapt_ready && det.adapt_held);

    // Live sensitivity shift keeps adaptive learning and shifts thresholds by +3 dB
    det.request_sensitivity(3.0, 7, 9);
    let short_hop = synth_floor(&mut rng, 0.1, -55.0);
    feed_detector(&mut det, &short_hop);
    assert!((det.wideband_thresh_db - 9.0).abs() < 1e-6);
    assert_eq!(det.votes_needed, 7);
    assert_eq!(det.votes_window, 9);

    // Reset offset back to 0 before checking per-band memory round-trip
    det.request_sensitivity(0.0, 5, 7);
    feed_detector(&mut det, &short_hop);

    // QSY 40m -> 10m (11 dB louder floor) restarts floor history cleanly
    det.request_band_context(Some("10m"), false);
    det.request_adaptive_reset();
    let x10 = synth_floor(&mut rng, 3.0, -44.0);
    let b10 = feed_detector(&mut det, &x10);
    assert!(!det.adapt_ready && !det.band_restored);
    let b10_share = b10.iter().filter(|&&b| b).count() as f64 / b10.len() as f64;
    assert!(
        b10_share <= 0.10,
        "40m->10m +11 dB floor jump should not stick wideband BUSY (got {:.1}%)",
        100.0 * b10_share
    );

    // QSY back to 40m restores parked noise statistics immediately
    det.request_band_context(Some("40m"), false);
    det.request_adaptive_reset();
    feed_detector(&mut det, &short_hop);
    assert!(det.band_restored && det.adapt_ready);
    assert!((det.tonal_thresh_db - on40.0).abs() < 1.0);
    assert!((det.peak_thresh_db - on40.1).abs() < 1.0);
}

#[test]
fn busy_level_invariance_non_finite_resilience_and_wav_replay() {
    let mut rng = Rng::new(87);
    let mut x = synth_floor(&mut rng, 40.0, -55.0);
    let tone_amp = 0.05;
    for (i, sample) in x.iter_mut().enumerate().take(35 * FS).skip(30 * FS) {
        *sample += tone_amp * (2.0 * PI * 1000.0 * (i as f64) / (FS as f64)).sin();
    }

    // Write a stereo 16-bit WAV and verify read_wav_mono + replay_busy
    let tmp_dir = std::env::temp_dir();
    let wav_path = tmp_dir.join(format!("ohf_rig_busy_replay_{}.wav", std::process::id()));
    {
        let mut pcm = Vec::with_capacity(x.len() * 4);
        for &s in &x {
            let q = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            pcm.extend_from_slice(&q.to_le_bytes());
            pcm.extend_from_slice(&q.to_le_bytes());
        }
        let mut wav = Vec::with_capacity(44 + pcm.len());
        let data_len = pcm.len() as u32;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
        wav.extend_from_slice(&(FS as u32).to_le_bytes());
        wav.extend_from_slice(&((FS * 4) as u32).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.extend_from_slice(&pcm);
        std::fs::write(&wav_path, &wav).unwrap();
    }
    let (y, rate) = read_wav_mono(&wav_path).unwrap();
    let _ = std::fs::remove_file(&wav_path);
    assert_eq!(rate, AUDIO_FS_HZ);
    assert_eq!(y.len(), x.len());

    let (summary, rows) = replay_busy(&y, rate, "normal", 0.0, None, 1.0);
    assert!(
        summary.busy_share > 0.08 && summary.busy_share < 0.25,
        "unexpected busy share: {}",
        summary.busy_share
    );
    assert_eq!(summary.flips, 2);
    assert!((39..=41).contains(&rows.len()));

    // NaN / Inf resilience
    let mut det = ChannelBusyDetector::new(BusyDetectorConfig::default());
    feed_detector(&mut det, &x[..10 * FS]);
    let mut bad = vec![f64::NAN; 4096];
    for i in (0..bad.len()).step_by(2) {
        bad[i] = f64::INFINITY;
    }
    det.push(&bad);
    assert!(det.tonal_thresh_db.is_finite());
    assert!(det.peak_thresh_db.is_finite());
    assert!(det.slow_thresh_db.is_finite());
    assert!(det.last_crest_db.is_finite());

    // StatBaseline threshold fit sanity
    let mut st = StatBaseline::new(4000, 100, 2.6, 99.0);
    for _ in 0..500 {
        st.add(10.0 + 2.0 * rng.normal());
    }
    assert!(st.recompute().is_some());
    let thr = det.fit_threshold(&st, 9.0, 6.0, 19.0);
    assert!((9.0..=19.0).contains(&thr));
}

#[test]
fn busy_excludes_ohfd_subband_only_when_configured_for_narrow_mode() {
    let mut rng = Rng::new(99);
    let noise = |n: usize, r: &mut Rng| -> Vec<f64> {
        (0..n).map(|_| 0.01 * r.normal()).collect()
    };
    let with_tone = |freq_hz: f64, amp: f64, n: usize, r: &mut Rng| -> Vec<f64> {
        (0..n)
            .map(|i| {
                0.01 * r.normal()
                    + amp * (std::f64::consts::TAU * freq_hz * (i as f64) / (FS as f64)).sin()
            })
            .collect()
    };

    // Warm up on 3 s of receiver noise, then inject a strong 2600 Hz OHFD beacon tone.
    let mut det = ChannelBusyDetector::new(BusyDetectorConfig::default());
    feed_detector(&mut det, &noise(3 * FS, &mut rng));
    let ohfd_burst = with_tone(2600.0, 0.03, 2 * FS, &mut rng);

    // Wide mode (no exclusion): OHFD beacon trips BUSY so a 2.8 kHz TX won't wipe it out.
    feed_detector(&mut det, &ohfd_burst);
    assert!(det.is_busy(), "OHFD beacon at 2600 Hz must trip BUSY in Wide mode");

    // Narrow mode with OHFD guard (2480..=2720 Hz): BUSY clears for 350-2500 Hz QSO slots.
    det.set_exclude_band_hz(Some((2480.0, 2720.0)));
    feed_detector(&mut det, &ohfd_burst);
    assert!(
        !det.is_busy(),
        "OHFD beacon at 2600 Hz must not block Narrow QSO slots (2480-2720 Hz excluded)"
    );

    // A real narrowband signal inside slot S2 (1150 Hz) must STILL trip BUSY.
    let s2_qrm = with_tone(1150.0, 0.03, 2 * FS, &mut rng);
    feed_detector(&mut det, &s2_qrm);
    assert!(det.is_busy(), "1150 Hz QRM inside S2 must still trip BUSY in Narrow mode");
}

#[test]
fn busy_crest_db_ignores_muted_zero_blocks_after_unkey() {
    let mut rng = Rng::new(77);
    let mut det = ChannelBusyDetector::new(BusyDetectorConfig::default());
    // Feed 1 s of steady receiver noise (~0.01 RMS) so `blk_hist` is warmed up.
    let noise: Vec<f64> = (0..FS).map(|_| 0.01 * rng.normal()).collect();
    feed_detector(&mut det, &noise);
    assert!(
        det.last_crest_db < 15.0,
        "warm-up noise crest unexpectedly high: {}",
        det.last_crest_db
    );
    // Simulate TX blanking / exact-zero muted audio frames (0.2 s) followed by noise.
    // Without the guard, p20 drops to 0.0 and `last_crest_db` jumps to ~160 dB.
    let zeros = vec![0.0_f64; FS / 5];
    feed_detector(&mut det, &zeros);
    feed_detector(&mut det, &noise[..FS / 10]);
    assert!(
        det.last_crest_db < 20.0,
        "muted zero blocks poisoned crest_db: {}",
        det.last_crest_db
    );
}

#[test]
fn streaming_multislot_detector_captures_wide_and_narrow_slot_bursts() {
    let mut phy = HarqPhyModem::default();
    let tx_wide = phy
        .encode_harq_burst(b"HELLO WIDE STREAM", GearId::G2, "NT7S", 7, 0, 1500.0, -3.0)
        .unwrap();
    let tx_narrow = phy
        .encode_harq_burst(b"HELLO SLOT 1700", GearId::N1, "W1AW", 9, 0, 1700.0, -3.0)
        .unwrap();

    let mut det = MultiSlotBurstDetector::new(
        AUDIO_FS_HZ as f64,
        USB_CARRIER_HZ as f64,
        &[600.0, 1150.0, 1700.0, 2250.0],
        true,
        0.25,
        None,
    );

    let mut stream_audio = vec![0.0_f64; FS]; // 1 s lead silence
    stream_audio.extend_from_slice(&tx_wide.usb_audio);
    stream_audio.resize(stream_audio.len() + FS, 0.0); // 1 s gap
    stream_audio.extend_from_slice(&tx_narrow.usb_audio);
    stream_audio.resize(stream_audio.len() + FS, 0.0); // 1 s tail

    let mut captured = Vec::new();
    for blk in stream_audio.chunks(2400) {
        captured.extend(det.push(blk, false));
    }

    assert!(
        captured.len() >= 2,
        "expected both wide and narrow slot bursts, got {}",
        captured.len()
    );
    let mut got_wide = false;
    let mut got_narrow = false;
    for pkt in &captured {
        let rx = phy.decode_harq_usb_audio(
            &pkt.audio,
            pkt.fs_hz,
            pkt.carrier_hz,
            pkt.mode_hint,
            250.0,
            None,
            3,
        );
        if rx.payload_ok {
            if rx.payload == b"HELLO WIDE STREAM" && pkt.mode_hint == DecodeMode::Wide {
                got_wide = true;
            }
            if rx.payload == b"HELLO SLOT 1700" && (pkt.carrier_hz - 1700.0).abs() < 1.0 {
                got_narrow = true;
            }
        }
    }
    assert!(got_wide, "failed to capture & decode wide G2 burst");
    assert!(got_narrow, "failed to capture & decode 1700 Hz narrow N1 burst");
}

struct MockPtt {
    keyed: AtomicBool,
    unkey_count: AtomicUsize,
}

impl PttDriver for MockPtt {
    fn set_ptt(&self, on: bool) -> Result<bool, PttError> {
        self.keyed.store(on, Ordering::SeqCst);
        if !on {
            self.unkey_count.fetch_add(1, Ordering::SeqCst);
        }
        Ok(true)
    }
}

fn wait_for_watchdog_trip(wd: &PttWatchdog, target_trips: u64, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if wd.trip_count() >= target_trips {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "watchdog did not reach {target_trips} trip(s) within {timeout:?} (got {})",
        wd.trip_count()
    );
}

#[test]
fn ptt_watchdog_forces_unkey_on_timeout() {
    let mock = Arc::new(MockPtt {
        keyed: AtomicBool::new(false),
        unkey_count: AtomicUsize::new(0),
    });
    let cb_fired = Arc::new(AtomicBool::new(false));
    let cb_c = Arc::clone(&cb_fired);
    let wd = PttWatchdog::new(
        mock.clone(),
        0.25,
        Some(Arc::new(move || {
            cb_c.store(true, Ordering::SeqCst);
        })),
    )
    .expect("watchdog starts");
    assert!(wd.set_ptt(true).unwrap());
    assert!(mock.keyed.load(Ordering::SeqCst));
    wait_for_watchdog_trip(&wd, 1, Duration::from_secs(3));
    assert!(!mock.keyed.load(Ordering::SeqCst), "watchdog failed to unkey");
    assert!(cb_fired.load(Ordering::SeqCst));
    assert_eq!(wd.trip_count(), 1);
    wd.close();
}

/// Driver whose PTT-off panics on the first call only (e.g. an `unwrap` on a transient error).
struct PanicOnFirstUnkeyPtt {
    keyed: AtomicBool,
    unkey_calls: AtomicUsize,
}

impl PttDriver for PanicOnFirstUnkeyPtt {
    fn set_ptt(&self, on: bool) -> Result<bool, PttError> {
        if !on && self.unkey_calls.fetch_add(1, Ordering::SeqCst) == 0 {
            panic!("simulated driver panic on PTT OFF");
        }
        self.keyed.store(on, Ordering::SeqCst);
        Ok(true)
    }
}

/// A panicking timeout callback or driver must not kill the TOT: later trips still unkey, and `set_ptt`/`close`
/// keep working afterwards (Python's watchdog swallows the same failures).
#[test]
fn ptt_watchdog_survives_panicking_callback_and_driver() {
    // 1. Callback panics on every trip: PTT is still forced off, twice.
    let mock = Arc::new(MockPtt {
        keyed: AtomicBool::new(false),
        unkey_count: AtomicUsize::new(0),
    });
    let wd = PttWatchdog::new(
        mock.clone(),
        0.2,
        Some(Arc::new(|| panic!("simulated on_timeout panic"))),
    )
    .expect("watchdog starts");
    for trip in 1..=2u64 {
        assert!(wd.set_ptt(true).unwrap());
        wait_for_watchdog_trip(&wd, trip, Duration::from_secs(3));
        assert!(!mock.keyed.load(Ordering::SeqCst), "trip {trip}: PTT left keyed after callback panic");
        assert_eq!(wd.trip_count(), trip);
    }
    wd.close();

    // 2. Driver panics on the forced PTT-off: the monitor survives and the next trip unkeys.
    let flaky = Arc::new(PanicOnFirstUnkeyPtt {
        keyed: AtomicBool::new(false),
        unkey_calls: AtomicUsize::new(0),
    });
    let wd = PttWatchdog::new(flaky.clone(), 0.2, None).expect("watchdog starts");
    assert!(wd.set_ptt(true).unwrap());
    wait_for_watchdog_trip(&wd, 1, Duration::from_secs(3));
    assert_eq!(wd.trip_count(), 1);
    assert!(wd.set_ptt(true).unwrap(), "set_ptt must still work after the monitor caught a panic");
    wait_for_watchdog_trip(&wd, 2, Duration::from_secs(3));
    assert_eq!(wd.trip_count(), 2, "monitor thread died after the driver panic");
    assert!(!flaky.keyed.load(Ordering::SeqCst), "second trip must unkey");
    wd.close();
}

#[test]
fn rigctld_ptt_cat_poller_and_flrig_xmlrpc_work_against_mock_servers() {
    // 1. Mock rigctld TCP server
    let rig_srv = TcpListener::bind("127.0.0.1:0").unwrap();
    let rig_port = rig_srv.local_addr().unwrap().port();
    let stop_rig = Arc::new(AtomicBool::new(false));
    let stop_rig_c = Arc::clone(&stop_rig);
    let rig_freq = Arc::new(std::sync::Mutex::new(14_115_000_i64));
    let rig_freq_c = Arc::clone(&rig_freq);
    let rig_thread = thread::spawn(move || {
        rig_srv.set_nonblocking(true).unwrap();
        while !stop_rig_c.load(Ordering::Relaxed) {
            match rig_srv.accept() {
                Ok((mut s, _)) => {
                    let rf = Arc::clone(&rig_freq_c);
                    thread::spawn(move || {
                        let _ = s.set_nonblocking(false);
                        let _ = s.set_read_timeout(Some(Duration::from_millis(400)));
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 256];
                        while let Ok(n) = s.read(&mut tmp) {
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                            while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                                let line = String::from_utf8_lossy(&buf[..pos]).trim().to_owned();
                                buf.drain(..=pos);
                                if line == "T 1" || line == "T 0" {
                                    let _ = s.write_all(b"RPRT 0\n");
                                } else if line == "+\\dump_caps" {
                                    let _ = s.write_all(
                                        b"Caps dump for model: 3073\nModel name: IC-7300\nMfg name: Icom\nRPRT 0\n",
                                    );
                                } else if line == "+f" {
                                    let hz = *rf.lock().unwrap();
                                    let _ = s.write_all(
                                        format!("get_freq:\nFrequency: {hz}\nRPRT 0\n").as_bytes(),
                                    );
                                } else if let Some(rest) = line.strip_prefix("+F ") {
                                    if let Ok(hz) = rest.trim().parse::<i64>() {
                                        *rf.lock().unwrap() = hz;
                                    }
                                    let _ = s.write_all(b"set_freq:\nRPRT 0\n");
                                }
                            }
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
    });

    let ptt = Arc::new(RigctldPtt::new("127.0.0.1", rig_port, 1.0));
    assert!(ptt.set_ptt(true).unwrap());
    assert!(ptt.set_ptt(false).unwrap());
    let poller = CatPoller::with_params(ptt.clone(), 0.05, 0.2, 2);
    assert_eq!(poller.refresh(false), Some(14_115_000.0));
    let st = poller.status();
    assert_eq!(st.cat_live, Some(true));
    assert_eq!(st.cat_rig_model, Some(3073));
    assert_eq!(st.cat_rig_name.as_deref(), Some("Icom IC-7300"));
    assert!(poller.set_freq(7_088_000.0, false));
    assert_eq!(*rig_freq.lock().unwrap(), 7_088_000);
    ptt.close();
    stop_rig.store(true, Ordering::SeqCst);
    let _ = rig_thread.join();

    // 2. Mock FLRIG HTTP XML-RPC server
    let fl_srv = TcpListener::bind("127.0.0.1:0").unwrap();
    let fl_port = fl_srv.local_addr().unwrap().port();
    let stop_fl = Arc::new(AtomicBool::new(false));
    let stop_fl_c = Arc::clone(&stop_fl);
    let fl_thread = thread::spawn(move || {
        fl_srv.set_nonblocking(true).unwrap();
        while !stop_fl_c.load(Ordering::Relaxed) {
            match fl_srv.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_millis(400)));
                    let mut req = vec![0u8; 2048];
                    let n = s.read(&mut req).unwrap_or(0);
                    let text = String::from_utf8_lossy(&req[..n]);
                    let body = if text.contains("rig.get_vfo") {
                        "<?xml version=\"1.0\"?><methodResponse><params><param><value><string>3581000</string></value></param></params></methodResponse>"
                    } else if text.contains("rig.get_xcvr") {
                        "<?xml version=\"1.0\"?><methodResponse><params><param><value><string>Yaesu FT-710</string></value></param></params></methodResponse>"
                    } else {
                        "<?xml version=\"1.0\"?><methodResponse><params><param><value><i4>0</i4></value></param></params></methodResponse>"
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = s.write_all(resp.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
    });

    let fl = FlrigPtt::new("127.0.0.1", fl_port);
    assert!(fl.set_ptt(true).unwrap());
    assert!(fl.set_ptt(false).unwrap());
    assert_eq!(fl.get_dial_freq_hz(), Some(3_581_000.0));
    assert_eq!(fl.rig_info(), (None, Some("Yaesu FT-710".to_owned())));
    assert!(fl.set_dial_freq_hz(5_357_000.0));
    stop_fl.store(true, Ordering::SeqCst);
    let _ = fl_thread.join();
}

#[test]
fn civ_kenwood_caps_freq_parser_and_resampler_helpers() {
    let bcd = encode_civ_bcd_freq(14_115_250.0).unwrap();
    assert_eq!(decode_civ_bcd_freq(&bcd), Some(14_115_250.0));
    assert_eq!(civ_addr_rig_name(0x94), "Icom IC-7300 (CI-V 0x94)");
    assert_eq!(civ_addr_rig_name(0xA4), "Icom IC-705 (CI-V 0xA4)");
    assert_eq!(civ_addr_rig_name(0x42), "Icom CI-V (0x42)");
    assert_eq!(civ_addr_rig_name(0x8E), "Icom IC-7850/7851 (CI-V 0x8E)");
    assert_eq!(civ_addr_rig_name(0x96), "Icom IC-R8600 (CI-V 0x96)");

    let fa = format_kenwood_fa_set(7_088_000.0).unwrap();
    assert_eq!(fa, b"FA00007088000;");
    assert_eq!(
        parse_kenwood_fa_response("IF...;FA00007088000;"),
        Some(7_088_000.0)
    );

    let (m, name) = parse_rigctld_caps(&[
        "Caps dump for model: 1".into(),
        "Model name: Dummy".into(),
        "Mfg name: Hamlib".into(),
    ]);
    assert_eq!(m, Some(1));
    assert_eq!(name.as_deref(), Some("Hamlib Dummy"));

    assert_eq!(parse_freq_input_hz("80m").unwrap(), 3_581_000.0);
    assert_eq!(parse_freq_input_hz("60m1").unwrap(), 5_330_500.0);
    assert_eq!(parse_freq_input_hz("14.115").unwrap(), 14_115_000.0);
    assert_eq!(parse_freq_input_hz("7088").unwrap(), 7_088_000.0);
    assert_eq!(parse_freq_input_hz("14115000Hz").unwrap(), 14_115_000.0);

    // SincResampler 44.1 kHz -> 48 kHz tone accuracy
    let n_in = 4410; // 100 ms
    let sine_44k: Vec<f64> = (0..n_in)
        .map(|i| (2.0 * PI * 1000.0 * (i as f64) / 44_100.0).sin())
        .collect();
    let resampled = SincResampler::resample_buffer(&sine_44k, 44_100, 48_000);
    assert!((resampled.len() as isize - 4800).abs() <= 64);
    let mid = &resampled[500..4300];
    let rms = (mid.iter().map(|&v| v * v).sum::<f64>() / (mid.len() as f64)).sqrt();
    assert!(
        (rms - std::f64::consts::FRAC_1_SQRT_2).abs() < 0.03,
        "resampled RMS drift: {rms}"
    );
}

#[test]
fn udp_audio_backends_run_two_station_l2_session_end_to_end() {
    // Bind two ephemeral UDP sockets to reserve ports, retrying on a transient AddrInUse race.
    let (be_a, be_b) = (0..4)
        .find_map(|_| {
            let probe_a = std::net::UdpSocket::bind("127.0.0.1:0").ok()?;
            let probe_b = std::net::UdpSocket::bind("127.0.0.1:0").ok()?;
            let port_a = probe_a.local_addr().ok()?.port();
            let port_b = probe_b.local_addr().ok()?.port();
            drop(probe_a);
            drop(probe_b);

            let a = UdpAudioBackend::bind(
                &format!("127.0.0.1:{port_a}"),
                &format!("127.0.0.1:{port_b}"),
            )
            .ok()?;
            let b = UdpAudioBackend::bind(
                &format!("127.0.0.1:{port_b}"),
                &format!("127.0.0.1:{port_a}"),
            )
            .ok()?;
            Some((Arc::new(a), Arc::new(b)))
        })
        .expect("bind paired UdpAudioBackend sockets");

    let mut cfg_a = EngineConfig::new("NT7S");
    cfg_a.cw_id_enabled = false;
    cfg_a.initial_gear = GearId::G2;
    let mut cfg_b = EngineConfig::new("K7ABC");
    cfg_b.cw_id_enabled = false;
    cfg_b.initial_gear = GearId::G2;

    let eng_a = OpenHFLinkEngine::new(cfg_a, be_a.clone(), None, None).unwrap();
    let eng_b = OpenHFLinkEngine::new(cfg_b, be_b.clone(), None, None).unwrap();

    let rx_data = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let rx_c = Arc::clone(&rx_data);
    eng_b.update_callbacks(|cbs| {
        cbs.on_stream_data = Some(Arc::new(move |sid, _off, data, _fin| {
            if sid == 1 {
                rx_c.lock().unwrap().extend_from_slice(&data);
            }
        }));
    });

    eng_a.start();
    eng_b.start();

    eng_a.connect("K7ABC", Some(GearId::G2), None).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if eng_a.link_state() == LinkState::Connected && eng_b.link_state() == LinkState::Connected
        {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(eng_a.link_state(), LinkState::Connected);
    assert_eq!(eng_b.link_state(), LinkState::Connected);

    eng_a.open_stream(1, "chat", true, true, 0);
    eng_a
        .send_stream_data(1, b"Hello over UDP 48kHz audio!", true, Some(true), None)
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if rx_data.lock().unwrap().as_slice() == b"Hello over UDP 48kHz audio!" {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        rx_data.lock().unwrap().as_slice(),
        b"Hello over UDP 48kHz audio!"
    );

    eng_a.disconnect();
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if eng_a.link_state() == LinkState::Idle && eng_b.link_state() == LinkState::Idle {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(eng_a.link_state(), LinkState::Idle);
    assert_eq!(eng_b.link_state(), LinkState::Idle);

    eng_a.stop();
    eng_b.stop();
}

/// Scripted FLRIG mock: `rig.get_vfo` fails while `vfo_down` is set, and the first
/// `xcvr_errors` calls to `rig.get_xcvr` get an HTTP 500 before it answers `xcvr_name`.
fn spawn_scripted_flrig(
    vfo_down: Arc<AtomicBool>,
    xcvr_errors: Arc<std::sync::atomic::AtomicU32>,
    xcvr_name: Arc<Mutex<String>>,
    xcvr_calls: Arc<std::sync::atomic::AtomicU32>,
    stop: Arc<AtomicBool>,
) -> (u16, thread::JoinHandle<()>) {
    let srv = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = srv.local_addr().unwrap().port();
    let h = thread::spawn(move || {
        srv.set_nonblocking(true).unwrap();
        while !stop.load(Ordering::Relaxed) {
            match srv.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_millis(400)));
                    let mut req = vec![0u8; 2048];
                    let n = s.read(&mut req).unwrap_or(0);
                    let text = String::from_utf8_lossy(&req[..n]);
                    let ok = |v: &str| {
                        format!("<?xml version=\"1.0\"?><methodResponse><params><param><value>{v}</value></param></params></methodResponse>")
                    };
                    let body = if text.contains("rig.get_vfo") {
                        (!vfo_down.load(Ordering::SeqCst)).then(|| ok("<string>14070000</string>"))
                    } else if text.contains("rig.get_xcvr") {
                        xcvr_calls.fetch_add(1, Ordering::SeqCst);
                        let left = xcvr_errors.load(Ordering::SeqCst);
                        if left > 0 {
                            xcvr_errors.store(left - 1, Ordering::SeqCst);
                            None
                        } else {
                            Some(ok(&format!("<string>{}</string>", xcvr_name.lock().unwrap())))
                        }
                    } else {
                        Some(ok("<i4>0</i4>"))
                    };
                    let resp = match body {
                        Some(b) => format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                            b.len()
                        ),
                        None => "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
                    };
                    let _ = s.write_all(resp.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    (port, h)
}

#[test]
fn flrig_rig_name_retries_failed_probes_and_follows_reconnects() {
    use std::sync::atomic::AtomicU32;
    let vfo_down = Arc::new(AtomicBool::new(false));
    let xcvr_errors = Arc::new(AtomicU32::new(1));
    let xcvr_name = Arc::new(Mutex::new("Yaesu FT-710".to_owned()));
    let xcvr_calls = Arc::new(AtomicU32::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let (port, h) = spawn_scripted_flrig(
        Arc::clone(&vfo_down),
        Arc::clone(&xcvr_errors),
        Arc::clone(&xcvr_name),
        Arc::clone(&xcvr_calls),
        Arc::clone(&stop),
    );
    let fl = FlrigPtt::new("127.0.0.1", port);

    // A failed get_xcvr is retried on the next poll.
    assert_eq!(fl.get_dial_freq_hz(), Some(14_070_000.0));
    assert_eq!(fl.rig_info().1, None);
    assert_eq!(fl.get_dial_freq_hz(), Some(14_070_000.0));
    assert_eq!(fl.rig_info().1.as_deref(), Some("Yaesu FT-710"));
    // Once answered, it is not asked again while the link stays up.
    let calls = xcvr_calls.load(Ordering::SeqCst);
    assert_eq!(fl.get_dial_freq_hz(), Some(14_070_000.0));
    assert_eq!(xcvr_calls.load(Ordering::SeqCst), calls);

    // One failed poll keeps the name (no flapping) ...
    vfo_down.store(true, Ordering::SeqCst);
    assert_eq!(fl.get_dial_freq_hz(), None);
    assert_eq!(fl.rig_info().1.as_deref(), Some("Yaesu FT-710"));
    // ... and the next answer re-reads it, in case the operator switched rigs.
    *xcvr_name.lock().unwrap() = "Icom IC-7300".to_owned();
    vfo_down.store(false, Ordering::SeqCst);
    assert_eq!(fl.get_dial_freq_hz(), Some(14_070_000.0));
    assert_eq!(fl.rig_info().1.as_deref(), Some("Icom IC-7300"));

    // A FLRIG that keeps failing get_xcvr is given up on after a few tries.
    vfo_down.store(true, Ordering::SeqCst);
    let _ = fl.get_dial_freq_hz();
    vfo_down.store(false, Ordering::SeqCst);
    xcvr_errors.store(100, Ordering::SeqCst);
    let before = xcvr_calls.load(Ordering::SeqCst);
    for _ in 0..6 {
        assert_eq!(fl.get_dial_freq_hz(), Some(14_070_000.0));
    }
    assert_eq!(xcvr_calls.load(Ordering::SeqCst) - before, 3);

    // CatPoller reports the name only while CAT is live.
    let fl = Arc::new(fl);
    let poller = CatPoller::with_params(fl.clone(), 0.0, 0.0, 1);
    assert_eq!(poller.refresh(false), Some(14_070_000.0));
    assert_eq!(poller.status().cat_rig_name.as_deref(), Some("Icom IC-7300"));
    vfo_down.store(true, Ordering::SeqCst);
    assert_eq!(poller.refresh(false), None);
    let st = poller.status();
    assert_eq!(st.cat_live, Some(false));
    assert_eq!(st.cat_rig_name, None);

    stop.store(true, Ordering::SeqCst);
    let _ = h.join();
}
