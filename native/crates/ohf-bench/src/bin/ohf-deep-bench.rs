//! Monte Carlo RF/DSP verification harness for `OHFD30` / `OHFD60` / `OHFD120`.
//!
//! Measures 50%/90% decode SNR thresholds (`SNR_2500` dB), BP vs. OSD share,
//! ITU-R F.1487 Watterson Doppler ceilings, Si5351 `0.01 Hz` quantization + crystal
//! drift tolerance, decode CPU time, and pure-noise false-decode rate.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use clap::Parser;
use num_complex::Complex64;
use ohf_bench::channel::prng::Rng64;
use ohf_bench::channel::watterson::{ChannelPreset, WattersonPath};
use ohf_phy::{
    decimate_audio_to_ohfd_baseband, decode_ohfd_baseband, encode_ohfd_symbols,
    modulate_ohfd_audio, modulate_ohfd_complex, HarqPhyModem, OhfdDecoderStage, OhfdFrame,
    OhfdModConfig, OhfdPayload, OhfdRxConfig, OhfdTier, OHFD_BASEBAND_FS_HZ,
    OHFD_DEFAULT_CENTER_HZ,
};
use ohf_proto::GearId;

#[derive(Parser, Debug)]
#[command(name = "ohf-deep-bench", about = "OHFD30/60/120 Monte Carlo PHY benchmark")]
struct Args {
    /// Trials per SNR point (default 40; use 100 for publication-grade curves).
    #[arg(long, default_value_t = 40)]
    trials: usize,

    /// Pure-noise async windows per tier for false-decode stress testing.
    #[arg(long, default_value_t = 200)]
    noise_trials: usize,

    /// Number of worker threads (0 = available parallelism).
    #[arg(long, default_value_t = 0)]
    threads: usize,

    /// Skip Watterson / drift sweeps and run only AWGN + noise test.
    #[arg(long)]
    awgn_only: bool,

    /// Run QRM, crowding, adjacent-channel splatter, and full-waterfall CPU benchmarks.
    #[arg(long)]
    qrm: bool,

    /// Run only the QRM/crowding/CPU benchmarks (skip standard AWGN/Watterson sweeps).
    #[arg(long)]
    qrm_only: bool,

    /// Run only the extended on-air stress probe (wideband bursts, AGC, cross-tier, Doppler, SRO, drifting CW, IF tilt).
    #[arg(long)]
    stress_only: bool,
}

#[derive(Debug, Clone)]
struct PointStats {
    snr_db: f64,
    trials: usize,
    decoded: usize,
    bp_hits: usize,
    osd_hits: usize,
    false_decodes: usize,
    mean_ms: f64,
}

impl PointStats {
    fn pct(&self) -> f64 {
        100.0 * (self.decoded as f64) / (self.trials.max(1) as f64)
    }
}

fn sample_frame(idx: usize) -> OhfdFrame {
    let calls = [
        ("NT7S", 11, "CN85kc", Some(10)),
        ("VK2FABC", 7, "QF56od", Some(-10)),
        ("W0/AA0NT", 13, "DM79lv", Some(20)),
        ("4U1UN", 0, "FN30as", Some(0)),
    ];
    let (call, ssid, grid, pwr) = calls[idx % calls.len()];
    OhfdFrame {
        callsign: call.to_owned(),
        ssid,
        grid: Some(grid.to_owned()),
        power_dbm: pwr,
        seq: (idx & 7) as u8,
        payload: OhfdPayload::Balloon {
            grid8_suffix: Some(((idx * 17) % 100) as u8),
            altitude_m: Some(11_400),
            temp_c: Some(-48),
            voltage_mv: Some(3_480),
            speed_kt: Some(65),
            gps_live: true,
            status_bits: 1,
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn run_point(
    tier: OhfdTier,
    preset: ChannelPreset,
    snr_2500_db: f64,
    async_mode: bool,
    si5351_quant: bool,
    drift_hz_per_min: f64,
    trials: usize,
    seed_base: u64,
    n_threads: usize,
) -> PointStats {
    let fs = OHFD_BASEBAND_FS_HZ;
    let snr_lin = 10f64.powf(snr_2500_db / 10.0);
    // Exact complex noise variance at fs = 800 Hz for unit-power signal at SNR_2500:
    // N_2500 = (sigma^2 / fs) * 2500  =>  sigma^2 = (1 / snr_lin) * (fs / 2500)
    let noise_var = (fs / 2500.0) / snr_lin;

    let decoded_cnt = AtomicUsize::new(0);
    let bp_cnt = AtomicUsize::new(0);
    let osd_cnt = AtomicUsize::new(0);
    let false_cnt = AtomicUsize::new(0);
    let total_us = AtomicUsize::new(0);
    let next_idx = AtomicUsize::new(0);

    std::thread::scope(|s| {
        for _ in 0..n_threads {
            s.spawn(|| loop {
                let i = next_idx.fetch_add(1, Ordering::Relaxed);
                if i >= trials {
                    break;
                }
                let mut rng = Rng64::from_seed(seed_base ^ ((i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)));
                let frame = sample_frame(i);
                let syms = encode_ohfd_symbols(&frame, tier).expect("encode");

                // Random carrier offset inside the 200 Hz sub-band (leaving room for 8 tones + drift)
                let f_off = rng.uniform(-75.0, 75.0 - tier.bandwidth_hz());
                let drift = if drift_hz_per_min > 0.0 {
                    if i.is_multiple_of(2) {
                        drift_hz_per_min
                    } else {
                        -drift_hz_per_min
                    }
                } else {
                    0.0
                };

                let tx = modulate_ohfd_complex(
                    &syms,
                    tier,
                    &OhfdModConfig {
                        fs_hz: fs,
                        carrier_hz: f_off,
                        gfsk_bt: if si5351_quant { None } else { Some(2.0) },
                        freq_quant_hz: if si5351_quant { Some(0.01) } else { None },
                        drift_hz_per_min: drift,
                        edge_ramp_ms: 8.0,
                    },
                );

                // Pass through Watterson channel (unit average power gain)
                let faded = if preset == ChannelPreset::Awgn {
                    tx
                } else {
                    let ch = WattersonPath::new(preset.config(), &mut rng);
                    ch.apply(&tx, fs, rng.uniform(0.0, 1000.0), tier.bandwidth_hz(), 16)
                        .y
                };

                // Async buffer: signal starts anywhere inside [0.5 s, 0.5 s + span_sec]
                let span_sec = if async_mode {
                    (tier.frame_duration_sec() * 0.25).max(8.0)
                } else {
                    3.0
                };
                let pre_sec = rng.uniform(0.5, 0.5 + span_sec);
                let pre_samples = (pre_sec * fs).round() as usize;
                let total_len = ((0.5 + span_sec + 1.0) * fs).round() as usize + faded.len();

                let mut rx = Vec::with_capacity(total_len);
                for _ in 0..total_len {
                    rx.push(rng.complex_normal(noise_var));
                }
                for (k, &v) in faded.iter().enumerate() {
                    rx[pre_samples + k] += v;
                }

                let rx_cfg = OhfdRxConfig {
                    tiers: vec![tier],
                    search_bw_hz: 200.0,
                    max_drift_hz_per_min: if drift_hz_per_min > 0.0 {
                        (drift_hz_per_min + 1.0).max(4.0)
                    } else {
                        2.0
                    },
                    time_window_sec: if async_mode {
                        None
                    } else {
                        Some((0.0, 0.5 + span_sec + 0.5))
                    },
                    osd_order: 3,
                    max_candidates_per_tier: if async_mode { 40 } else { 24 },
                    ..OhfdRxConfig::default()
                };

                let t0 = Instant::now();
                let decs = decode_ohfd_baseband(&rx, &rx_cfg);
                total_us.fetch_add(t0.elapsed().as_micros() as usize, Ordering::Relaxed);

                let mut got_exact = false;
                for d in decs {
                    if d.frame == frame {
                        got_exact = true;
                        match d.decoder_stage {
                            OhfdDecoderStage::Bp => {
                                bp_cnt.fetch_add(1, Ordering::Relaxed);
                            }
                            OhfdDecoderStage::Osd(_) => {
                                osd_cnt.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    } else {
                        false_cnt.fetch_add(1, Ordering::Relaxed);
                    }
                }
                if got_exact {
                    decoded_cnt.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
    });

    PointStats {
        snr_db: snr_2500_db,
        trials,
        decoded: decoded_cnt.load(Ordering::Relaxed),
        bp_hits: bp_cnt.load(Ordering::Relaxed),
        osd_hits: osd_cnt.load(Ordering::Relaxed),
        false_decodes: false_cnt.load(Ordering::Relaxed),
        mean_ms: (total_us.load(Ordering::Relaxed) as f64) / (trials.max(1) as f64) / 1000.0,
    }
}

fn interp_threshold(points: &[PointStats], target_pct: f64) -> Option<f64> {
    // Assumes descending SNR (high to low)
    for w in points.windows(2) {
        let p0 = w[0].pct();
        let p1 = w[1].pct();
        if p0 >= target_pct && p1 <= target_pct && (p0 - p1).abs() > 1e-6 {
            let frac = (p0 - target_pct) / (p0 - p1);
            return Some(w[0].snr_db + frac * (w[1].snr_db - w[0].snr_db));
        }
    }
    None
}

fn print_sweep(title: &str, pts: &[PointStats]) {
    println!("\n=== {title} ===");
    println!(
        "{:>8} | {:>7} | {:>5} | {:>5} | {:>5} | {:>8}",
        "SNR_2500", "Decode%", "BP", "OSD", "False", "Avg ms"
    );
    println!("{}", "-".repeat(54));
    for p in pts {
        println!(
            "{:>6.1} dB | {:>6.1}% | {:>5} | {:>5} | {:>5} | {:>6.1} ms",
            p.snr_db,
            p.pct(),
            p.bp_hits,
            p.osd_hits,
            p.false_decodes,
            p.mean_ms
        );
    }
    let t50 = interp_threshold(pts, 50.0)
        .map(|v| format!("{v:.1} dB"))
        .unwrap_or_else(|| "N/A".to_owned());
    let t90 = interp_threshold(pts, 90.0)
        .map(|v| format!("{v:.1} dB"))
        .unwrap_or_else(|| "N/A".to_owned());
    println!("  --> 50% threshold: {t50}   |   90% threshold: {t90}");
}

fn main() {
    let args = Args::parse();
    let n_threads = if args.threads == 0 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
    } else {
        args.threads
    };
    println!(
        "OHFD30/60/120 Monte Carlo Benchmark (trials={}, noise_trials={}, threads={})",
        args.trials, args.noise_trials, n_threads
    );

    if args.stress_only {
        run_extended_stress_probe(args.trials, n_threads);
        return;
    }
    if args.qrm || args.qrm_only {
        run_qrm_and_cpu_suite(args.trials, n_threads);
    }
    if args.qrm_only {
        return;
    }

    // 1. AWGN Slotted & Async waterfall curves for all 3 tiers
    let awgn_ranges: [(OhfdTier, Vec<f64>); 3] = [
        (OhfdTier::Ohfd30, vec![-19.0, -20.0, -21.0, -22.0, -23.0, -24.0, -25.0]),
        (OhfdTier::Ohfd60, vec![-22.0, -23.0, -24.0, -25.0, -26.0, -27.0, -28.0]),
        (OhfdTier::Ohfd120, vec![-25.0, -26.0, -27.0, -28.0, -29.0, -30.0, -31.0]),
    ];

    for (tier, snrs) in &awgn_ranges {
        let slotted: Vec<PointStats> = snrs
            .iter()
            .enumerate()
            .map(|(k, &snr)| {
                run_point(
                    *tier,
                    ChannelPreset::Awgn,
                    snr,
                    false,
                    false,
                    0.0,
                    args.trials,
                    0x1000 + (tier.idx() as u64) * 100 + k as u64,
                    n_threads,
                )
            })
            .collect();
        print_sweep(&format!("{} AWGN — UTC-Slotted (±1.5s)", tier.mode_name()), &slotted);

        let async_pts: Vec<PointStats> = snrs
            .iter()
            .enumerate()
            .map(|(k, &snr)| {
                run_point(
                    *tier,
                    ChannelPreset::Awgn,
                    snr,
                    true,
                    true, // Si5351 0.01 Hz rectangular CP-8FSK!
                    0.0,
                    args.trials,
                    0x2000 + (tier.idx() as u64) * 100 + k as u64,
                    n_threads,
                )
            })
            .collect();
        print_sweep(
            &format!("{} AWGN — Fully Async + Si5351 (0.01 Hz CP-8FSK)", tier.mode_name()),
            &async_pts,
        );
    }

    if !args.awgn_only {
        // 2. Watterson HF Fading channels (Async + Si5351)
        let fading_cases: [(OhfdTier, ChannelPreset, Vec<f64>); 6] = [
            (OhfdTier::Ohfd30, ChannelPreset::Quiet, vec![-16.0, -18.0, -20.0, -22.0]),
            (OhfdTier::Ohfd30, ChannelPreset::Moderate, vec![-15.0, -17.0, -19.0, -21.0]),
            (OhfdTier::Ohfd30, ChannelPreset::Disturbed, vec![-14.0, -16.0, -18.0, -20.0]),
            (OhfdTier::Ohfd30, ChannelPreset::Nvis, vec![-14.0, -16.0, -18.0, -20.0]),
            (OhfdTier::Ohfd60, ChannelPreset::Quiet, vec![-20.0, -22.0, -24.0, -26.0]),
            (OhfdTier::Ohfd120, ChannelPreset::Quiet, vec![-23.0, -25.0, -27.0, -29.0]),
        ];
        for (idx, (tier, preset, snrs)) in fading_cases.iter().enumerate() {
            let pts: Vec<PointStats> = snrs
                .iter()
                .enumerate()
                .map(|(k, &snr)| {
                    run_point(
                        *tier,
                        *preset,
                        snr,
                        true,
                        true,
                        0.0,
                        args.trials,
                        0x3000 + (idx as u64) * 100 + k as u64,
                        n_threads,
                    )
                })
                .collect();
            print_sweep(
                &format!("{} Watterson {:?} — Async Si5351", tier.mode_name(), preset),
                &pts,
            );
        }

        // 3. Si5351 crystal thermal drift test (OHFD60 @ -22 dB async, 0..=4 Hz/min)
        println!("\n=== OHFD60 Si5351 Crystal Drift Sweep (@ -22.0 dB AWGN Async, 0.01 Hz) ===");
        for (k, &dr) in [0.0, 1.0, 2.0, 3.0, 4.0].iter().enumerate() {
            let p = run_point(
                OhfdTier::Ohfd60,
                ChannelPreset::Awgn,
                -22.0,
                true,
                true,
                dr,
                args.trials,
                0x4000 + k as u64,
                n_threads,
            );
            println!(
                "  drift={:>3.1} Hz/min -> decode={:>5.1}% (BP={}, OSD={}, false={}, avg={:.1} ms)",
                dr,
                p.pct(),
                p.bp_hits,
                p.osd_hits,
                p.false_decodes,
                p.mean_ms
            );
        }
    }

    // 4. Pure-Noise False-Decode Stress Test across all 3 tiers simultaneously!
    println!(
        "\n=== Pure-Noise False-Decode Stress Test ({} windows × all 3 tiers) ===",
        args.noise_trials
    );
    let false_total = AtomicUsize::new(0);
    let next_n = AtomicUsize::new(0);
    let t_noise = Instant::now();
    std::thread::scope(|s| {
        for _ in 0..n_threads {
            s.spawn(|| loop {
                let i = next_n.fetch_add(1, Ordering::Relaxed);
                if i >= args.noise_trials {
                    break;
                }
                let mut rng = Rng64::from_seed(0xBAD0_0000 ^ (i as u64));
                // 36-second pure-noise buffer for OHFD30 + 65s for OHFD60 (test OHFD30 & OHFD60 each trial,
                // and OHFD120 every 4th trial so runtime stays fast)
                let dur_sec = if i.is_multiple_of(4) { 125.0 } else { 65.0 };
                let n_samp = (dur_sec * OHFD_BASEBAND_FS_HZ) as usize;
                let rx: Vec<Complex64> = (0..n_samp).map(|_| rng.complex_normal(1.0)).collect();
                let tiers = if i.is_multiple_of(4) {
                    OhfdTier::ALL.to_vec()
                } else {
                    vec![OhfdTier::Ohfd30, OhfdTier::Ohfd60]
                };
                let cfg = OhfdRxConfig {
                    tiers,
                    search_bw_hz: 200.0,
                    max_drift_hz_per_min: 3.0,
                    time_window_sec: None,
                    osd_order: 3,
                    max_candidates_per_tier: 32,
                    ..OhfdRxConfig::default()
                };
                let decs = decode_ohfd_baseband(&rx, &cfg);
                if !decs.is_empty() {
                    false_total.fetch_add(decs.len(), Ordering::Relaxed);
                }
            });
        }
    });
    let f_tot = false_total.load(Ordering::Relaxed);
    println!(
        "  False decodes on {} pure-noise async windows: {} (elapsed {:.1} s)",
        args.noise_trials,
        f_tot,
        t_noise.elapsed().as_secs_f64()
    );
}

fn make_unique_frame(idx: usize) -> OhfdFrame {
    let prefixes = ["NT7S", "K1JT", "W7AB", "N0CD", "K5PO", "VA3X", "G0UP", "VK2F"];
    let p = prefixes[idx % prefixes.len()];
    OhfdFrame {
        callsign: format!("{p}{}", (idx / prefixes.len()) % 10),
        ssid: (idx % 16) as u8,
        grid: Some("CN85kc".to_owned()),
        power_dbm: Some(10),
        seq: (idx & 7) as u8,
        payload: OhfdPayload::Beacon {
            caps: 0x03,
            tag: format!("S{idx:03}"),
        },
    }
}

fn run_qrm_and_cpu_suite(trials: usize, n_threads: usize) {
    let fs = OHFD_BASEBAND_FS_HZ;
    let t_count = trials.clamp(6, 20);

    println!("\n================================================================");
    println!("QRM, ADJACENT-CHANNEL, CROWDING & WATERFALL CPU BENCHMARK");
    println!("================================================================");

    // --- 1. End-to-end 48 kHz decimator CPU cost ---
    {
        let dur_sec = 60.0;
        let audio = vec![0.01f64; (dur_sec * 48_000.0) as usize];
        let t0 = Instant::now();
        let bb = decimate_audio_to_ohfd_baseband(&audio, OHFD_DEFAULT_CENTER_HZ);
        let dt_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!(
            "\n[CPU] 48 kHz -> 800 Hz 2-stage decimator (60s audio -> {} samples): {:.1} ms ({:.2}% of 1 core realtime)",
            bb.len(),
            dt_ms,
            100.0 * dt_ms / (dur_sec * 1000.0)
        );
    }

    // --- 2. Adjacent-channel Slot 4 (N3 @ 2250 Hz) into OHFD30 @ 2550 Hz & 2600 Hz ---
    println!("\n[ADJ-CH] Slot 4 (N3 @ 2250 Hz, 100% duty cycle) vs OHFD30 @ -18 dB SNR_2500:");
    let modem = HarqPhyModem::default();
    let payload_bytes: Vec<u8> = (0..180).map(|i| (i * 37 + 11) as u8).collect();
    let n3_burst = modem
        .encode_harq_burst(&payload_bytes, GearId::N3, "W7QRM", 1, 0, 2250.0, -3.0)
        .expect("encode N3");
    // Normalize N3 burst RMS to 1.0
    let n3_rms = (n3_burst.usb_audio.iter().map(|x| x * x).sum::<f64>()
        / n3_burst.usb_audio.len() as f64)
        .sqrt()
        .max(1e-9);
    let n3_clean: Vec<f64> = n3_burst.usb_audio.iter().map(|&x| x / n3_rms).collect();
    // Soft-clipping overdrive (models ~-25 dBc IMD3 splatter from an overdriven TX)
    let n3_splatter: Vec<f64> = {
        let drive = 2.5f64;
        let raw: Vec<f64> = n3_clean.iter().map(|&x| (x * drive).tanh()).collect();
        let r = (raw.iter().map(|x| x * x).sum::<f64>() / raw.len() as f64)
            .sqrt()
            .max(1e-9);
        raw.into_iter().map(|x| x / r).collect()
    };

    for &(label, f_ohfd, interferer_db, use_splatter) in &[
        ("Clean N3 +20 dB vs OHFD @ 2600 Hz", 2600.0, 20.0, false),
        ("Clean N3 +30 dB vs OHFD @ 2600 Hz", 2600.0, 30.0, false),
        ("Clean N3 +30 dB vs OHFD @ 2510 Hz (edge!)", 2510.0, 30.0, false),
        ("Overdriven N3 +20 dB vs OHFD @ 2600 Hz", 2600.0, 20.0, true),
        ("Overdriven N3 +30 dB vs OHFD @ 2600 Hz", 2600.0, 30.0, true),
        ("Overdriven N3 +30 dB vs OHFD @ 2510 Hz (edge!)", 2510.0, 30.0, true),
    ] {
        let n3_ref = if use_splatter { &n3_splatter } else { &n3_clean };
        let ok = AtomicUsize::new(0);
        let false_c = AtomicUsize::new(0);
        let next_i = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..n_threads {
                s.spawn(|| loop {
                    let i = next_i.fetch_add(1, Ordering::Relaxed);
                    if i >= t_count {
                        break;
                    }
                    let mut rng = Rng64::from_seed(0xA100_0000 ^ (i as u64) ^ (f_ohfd as u64));
                    let frame = make_unique_frame(i);
                    let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).unwrap();
                    let ohfd_a = modulate_ohfd_audio(&syms, OhfdTier::Ohfd30, f_ohfd, None);
                    // RMS of real sine wave amp 1 is 1/sqrt(2)
                    let ohfd_rms = (ohfd_a.iter().map(|x| x * x).sum::<f64>()
                        / ohfd_a.len() as f64)
                        .sqrt();
                    let pad_pre = 48_000usize;
                    let pad_post = 48_000usize;
                    let total = pad_pre + ohfd_a.len() + pad_post;
                    // Real AWGN noise var for OHFD at SNR_2500 = -18 dB in fs=48 kHz:
                    // P_sig = ohfd_rms^2; N0/2 = P_sig / (2500 * snr_lin) => real var = (N0/2)*48000
                    let snr_lin = 10f64.powf(-18.0 / 10.0);
                    let n_std = ((ohfd_rms * ohfd_rms * (48_000.0 / 2500.0)) / snr_lin).sqrt();
                    let int_gain = ohfd_rms * 10f64.powf(interferer_db / 20.0);

                    let mut rx_audio = Vec::with_capacity(total);
                    for n in 0..total {
                        let mut v = n_std * rng.standard_normal();
                        if n >= pad_pre && n < pad_pre + ohfd_a.len() {
                            v += ohfd_a[n - pad_pre];
                        }
                        v += int_gain * n3_ref[n % n3_ref.len()];
                        rx_audio.push(v);
                    }
                    let bb = decimate_audio_to_ohfd_baseband(&rx_audio, OHFD_DEFAULT_CENTER_HZ);
                    let cfg = OhfdRxConfig {
                        tiers: vec![OhfdTier::Ohfd30],
                        search_bw_hz: 200.0,
                        max_drift_hz_per_min: 2.0,
                        time_window_sec: Some((0.0, 2.5)),
                        osd_order: 3,
                        max_candidates_per_tier: 24,
                        ..OhfdRxConfig::default()
                    };
                    let decs = decode_ohfd_baseband(&bb, &cfg);
                    if decs.iter().any(|d| d.frame == frame) {
                        ok.fetch_add(1, Ordering::Relaxed);
                    }
                    for d in decs {
                        if d.frame != frame {
                            eprintln!("    [DEBUG FALSE] trial={i} label={label} got={:?} expected={:?} f0={:.2} snr={:.2} stage={:?}", d.frame, frame, d.carrier_offset_hz, d.snr_2500_db, d.decoder_stage);
                            false_c.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        println!(
            "  {:<47} -> {:>5.1}% ({}/{}, false={})",
            label,
            100.0 * ok.load(Ordering::Relaxed) as f64 / t_count as f64,
            ok.load(Ordering::Relaxed),
            t_count,
            false_c.load(Ordering::Relaxed)
        );
    }

    // --- 3. In-band CW Carrier / Birdie & Near-Far Overlapping OHFD ---
    println!("\n[QRM] In-band CW Carrier Birdie vs OHFD30 @ -18 dB SNR_2500:");
    for &(label, cw_offset_hz, cw_rel_db) in &[
        ("CW +10 dB, 40 Hz away from OHFD30", 40.0, 10.0),
        ("CW +25 dB, 40 Hz away from OHFD30", 40.0, 25.0),
        ("CW +10 dB, RIGHT ON tone 3 (+18.75 Hz)", 18.75, 10.0),
        ("CW +25 dB, RIGHT ON tone 3 (+18.75 Hz)", 18.75, 25.0),
    ] {
        let ok = AtomicUsize::new(0);
        let next_i = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..n_threads {
                s.spawn(|| loop {
                    let i = next_i.fetch_add(1, Ordering::Relaxed);
                    if i >= t_count {
                        break;
                    }
                    let mut rng = Rng64::from_seed(0xC000_0000 ^ (i as u64));
                    let frame = make_unique_frame(i);
                    let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).unwrap();
                    let tx = modulate_ohfd_complex(
                        &syms,
                        OhfdTier::Ohfd30,
                        &OhfdModConfig {
                            fs_hz: fs,
                            carrier_hz: -20.0,
                            ..OhfdModConfig::default()
                        },
                    );
                    let noise_var = (fs / 2500.0) / 10f64.powf(-18.0 / 10.0);
                    let cw_amp = 10f64.powf(cw_rel_db / 20.0);
                    let cw_f = -20.0 + cw_offset_hz;
                    let pad = (1.5 * fs) as usize;
                    let total = tx.len() + 2 * pad;
                    let mut rx = Vec::with_capacity(total);
                    for n in 0..total {
                        let ph = std::f64::consts::TAU * cw_f * (n as f64) / fs;
                        let mut v = rng.complex_normal(noise_var)
                            + Complex64::new(cw_amp * ph.cos(), cw_amp * ph.sin());
                        if n >= pad && n < pad + tx.len() {
                            v += tx[n - pad];
                        }
                        rx.push(v);
                    }
                    let cfg = OhfdRxConfig {
                        tiers: vec![OhfdTier::Ohfd30],
                        search_bw_hz: 200.0,
                        max_drift_hz_per_min: 2.0,
                        time_window_sec: Some((0.0, 3.0)),
                        osd_order: 3,
                        max_candidates_per_tier: 24,
                        ..OhfdRxConfig::default()
                    };
                    let decs = decode_ohfd_baseband(&rx, &cfg);
                    if decs.iter().any(|d| d.frame == frame) {
                        ok.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        println!(
            "  {:<47} -> {:>5.1}% ({}/{})",
            label,
            100.0 * ok.load(Ordering::Relaxed) as f64 / t_count as f64,
            ok.load(Ordering::Relaxed),
            t_count
        );
    }

    // --- 4. Near-Far Two Overlapping OHFD30 Signals (no SIC yet!) ---
    println!("\n[NEAR-FAR] Weak OHFD30 @ -18 dB + Strong OHFD30 Interferer (same window):");
    for &(label, df_hz, rel_db) in &[
        ("Strong +0 dB, 60 Hz away (non-overlap)", 60.0, 0.0),
        ("Strong +20 dB, 60 Hz away (non-overlap)", 60.0, 20.0),
        ("Strong +20 dB, 25 Hz away (50% overlap)", 25.0, 20.0),
        ("Strong +0 dB, 10 Hz away (80% overlap)", 10.0, 0.0),
        ("Strong +10 dB, 0 Hz (full collision)", 0.0, 10.0),
    ] {
        let weak_ok = AtomicUsize::new(0);
        let strong_ok = AtomicUsize::new(0);
        let next_i = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..n_threads {
                s.spawn(|| loop {
                    let i = next_i.fetch_add(1, Ordering::Relaxed);
                    if i >= t_count {
                        break;
                    }
                    let mut rng = Rng64::from_seed(0xD000_0000 ^ (i as u64));
                    let f_weak = make_unique_frame(i * 2);
                    let f_strong = make_unique_frame(i * 2 + 1);
                    let tx_w = modulate_ohfd_complex(
                        &encode_ohfd_symbols(&f_weak, OhfdTier::Ohfd30).unwrap(),
                        OhfdTier::Ohfd30,
                        &OhfdModConfig {
                            fs_hz: fs,
                            carrier_hz: -30.0,
                            ..OhfdModConfig::default()
                        },
                    );
                    let tx_s = modulate_ohfd_complex(
                        &encode_ohfd_symbols(&f_strong, OhfdTier::Ohfd30).unwrap(),
                        OhfdTier::Ohfd30,
                        &OhfdModConfig {
                            fs_hz: fs,
                            carrier_hz: -30.0 + df_hz,
                            ..OhfdModConfig::default()
                        },
                    );
                    let gain_s = 10f64.powf(rel_db / 20.0);
                    let noise_var = (fs / 2500.0) / 10f64.powf(-18.0 / 10.0);
                    let pad = (1.5 * fs) as usize;
                    let total = tx_w.len() + 2 * pad;
                    let mut rx = Vec::with_capacity(total);
                    for n in 0..total {
                        let mut v = rng.complex_normal(noise_var);
                        if n >= pad && n < pad + tx_w.len() {
                            v += tx_w[n - pad] + tx_s[n - pad] * gain_s;
                        }
                        rx.push(v);
                    }
                    let cfg = OhfdRxConfig {
                        tiers: vec![OhfdTier::Ohfd30],
                        search_bw_hz: 200.0,
                        max_drift_hz_per_min: 2.0,
                        time_window_sec: Some((0.0, 3.0)),
                        osd_order: 3,
                        max_candidates_per_tier: 32,
                        ..OhfdRxConfig::default()
                    };
                    let decs = decode_ohfd_baseband(&rx, &cfg);
                    if decs.iter().any(|d| d.frame == f_weak) {
                        weak_ok.fetch_add(1, Ordering::Relaxed);
                    }
                    if decs.iter().any(|d| d.frame == f_strong) {
                        strong_ok.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        println!(
            "  {:<42} -> weak={:>5.1}%, strong={:>5.1}%",
            label,
            100.0 * weak_ok.load(Ordering::Relaxed) as f64 / t_count as f64,
            100.0 * strong_ok.load(Ordering::Relaxed) as f64 / t_count as f64,
        );
    }

    // --- 5. Crowded Waterfall Benchmark (Single-Core CPU Time & Decode Yield) ---
    println!("\n[CROWDED] Simultaneous OHFD60 signals packed in 200 Hz (async window, 1 core):");
    for &n_sigs in &[1usize, 5, 10, 15, 20] {
        let mut rng = Rng64::from_seed(0xE000_0000 ^ (n_sigs as u64));
        let noise_var = (fs / 2500.0) / 10f64.powf(-22.0 / 10.0); // base SNR = -22 dB
        let dur_sec = 65.0;
        let total = (dur_sec * fs) as usize;
        let mut rx: Vec<Complex64> = (0..total).map(|_| rng.complex_normal(noise_var)).collect();
        let mut frames = Vec::with_capacity(n_sigs);

        for k in 0..n_sigs {
            let f = make_unique_frame(k);
            let f_off = -85.0 + (k as f64) * (145.0 / (n_sigs.max(2) - 1) as f64);
            let t_off = rng.uniform(0.5, 9.0);
            let snr_boost_db = rng.uniform(0.0, 12.0); // -22 to -10 dB mix
            let gain = 10f64.powf(snr_boost_db / 20.0);
            let tx = modulate_ohfd_complex(
                &encode_ohfd_symbols(&f, OhfdTier::Ohfd60).unwrap(),
                OhfdTier::Ohfd60,
                &OhfdModConfig {
                    fs_hz: fs,
                    carrier_hz: f_off,
                    freq_quant_hz: Some(0.01),
                    drift_hz_per_min: rng.uniform(-1.5, 1.5),
                    ..OhfdModConfig::default()
                },
            );
            let s0 = (t_off * fs).round() as usize;
            for (m, &v) in tx.iter().enumerate() {
                if s0 + m < rx.len() {
                    rx[s0 + m] += v * gain;
                }
            }
            frames.push(f);
        }

        let cfg = OhfdRxConfig {
            tiers: vec![OhfdTier::Ohfd60],
            search_bw_hz: 200.0,
            max_drift_hz_per_min: 3.0,
            time_window_sec: None,
            osd_order: 3,
            max_candidates_per_tier: 40,
            ..OhfdRxConfig::default()
        };
        let t0 = Instant::now();
        let decs = decode_ohfd_baseband(&rx, &cfg);
        let dt_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let got = frames
            .iter()
            .filter(|fr| decs.iter().any(|d| &d.frame == *fr))
            .count();
        let false_c = decs
            .iter()
            .filter(|d| !frames.iter().any(|fr| fr == &d.frame))
            .count();
        println!(
            "  n_sigs={:>2} -> decoded {:>2}/{:>2} ({:>5.1}%), false={}, 1-core time={:>6.1} ms ({:.2}% realtime)",
            n_sigs,
            got,
            n_sigs,
            100.0 * got as f64 / n_sigs as f64,
            false_c,
            dt_ms,
            100.0 * dt_ms / (dur_sec * 1000.0)
        );
    }

    // --- 6. Impulsive QRN (heavy lightning crashes) vs OHFD30 @ -18 dB ---
    println!("\n[QRN] Impulsive lightning spikes (5% duty cycle, +25 dB above noise) vs OHFD30 @ -18 dB:");
    {
        let ok = AtomicUsize::new(0);
        let ok_clean = AtomicUsize::new(0);
        let next_i = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..n_threads {
                s.spawn(|| loop {
                    let i = next_i.fetch_add(1, Ordering::Relaxed);
                    if i >= t_count {
                        break;
                    }
                    let mut rng = Rng64::from_seed(0xF000_0000 ^ (i as u64));
                    let frame = make_unique_frame(i);
                    let tx = modulate_ohfd_complex(
                        &encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).unwrap(),
                        OhfdTier::Ohfd30,
                        &OhfdModConfig {
                            fs_hz: fs,
                            carrier_hz: 12.0,
                            ..OhfdModConfig::default()
                        },
                    );
                    let noise_var = (fs / 2500.0) / 10f64.powf(-18.0 / 10.0);
                    let spike_var = noise_var * 10f64.powf(25.0 / 10.0);
                    let pad = (1.5 * fs) as usize;
                    let total = tx.len() + 2 * pad;
                    let mut rx_qrn = Vec::with_capacity(total);
                    let mut rx_clean = Vec::with_capacity(total);
                    // 1-2 short 100 ms QRN bursts per second (~5-10% duty)
                    for n in 0..total {
                        let base_n = rng.complex_normal(noise_var);
                        let sig = if n >= pad && n < pad + tx.len() {
                            tx[n - pad]
                        } else {
                            Complex64::new(0.0, 0.0)
                        };
                        rx_clean.push(base_n + sig);
                        // 5% of symbols hit by a 20 ms crash
                        let in_crash = (n % 320) < 16;
                        let qrn = if in_crash {
                            rng.complex_normal(spike_var)
                        } else {
                            Complex64::new(0.0, 0.0)
                        };
                        rx_qrn.push(base_n + qrn + sig);
                    }
                    let cfg = OhfdRxConfig {
                        tiers: vec![OhfdTier::Ohfd30],
                        search_bw_hz: 200.0,
                        max_drift_hz_per_min: 2.0,
                        time_window_sec: Some((0.0, 3.0)),
                        osd_order: 3,
                        max_candidates_per_tier: 24,
                        ..OhfdRxConfig::default()
                    };
                    if decode_ohfd_baseband(&rx_clean, &cfg).iter().any(|d| d.frame == frame) {
                        ok_clean.fetch_add(1, Ordering::Relaxed);
                    }
                    if decode_ohfd_baseband(&rx_qrn, &cfg).iter().any(|d| d.frame == frame) {
                        ok.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        println!(
            "  Clean baseline: {:>5.1}% ({}/{})  |  With +25 dB QRN crashes: {:>5.1}% ({}/{})",
            100.0 * ok_clean.load(Ordering::Relaxed) as f64 / t_count as f64,
            ok_clean.load(Ordering::Relaxed),
            t_count,
            100.0 * ok.load(Ordering::Relaxed) as f64 / t_count as f64,
            ok.load(Ordering::Relaxed),
            t_count,
        );
    }
}

fn resample_time_stretch(sig: &[Complex64], ppm: f64) -> Vec<Complex64> {
    // Positive ppm means TX clock runs faster -> signal finishes slightly sooner (ratio > 1)
    let ratio = 1.0 + ppm * 1e-6;
    let out_len = ((sig.len() as f64) / ratio).round() as usize;
    let mut out = Vec::with_capacity(out_len);
    for n in 0..out_len {
        let pos = (n as f64) * ratio;
        let idx = pos.floor() as usize;
        if idx + 1 >= sig.len() {
            break;
        }
        let frac = pos - (idx as f64);
        out.push(sig[idx] * (1.0 - frac) + sig[idx + 1] * frac);
    }
    out
}

fn run_extended_stress_probe(trials: usize, n_threads: usize) {
    let fs = OHFD_BASEBAND_FS_HZ;
    let t_count = trials.clamp(6, 20);

    println!("\n================================================================");
    println!("EXTENDED ON-AIR STRESS PROBE (6 SCENARIOS)");
    println!("================================================================");

    // --- 1. In-band 4s wideband burst + AGC pumping dip ---
    println!("\n[1. BURST & AGC] 4 s wideband blast / AGC pump dip mid-frame:");
    for &(label, tier, snr_db, burst_sec, burst_rel_db, agc_dip_db) in &[
        ("OHFD30 @ -18 dB + 4s +20 dB wideband burst", OhfdTier::Ohfd30, -18.0, 4.0, 20.0, 0.0),
        ("OHFD30 @ -18 dB + 4s +30 dB wideband burst", OhfdTier::Ohfd30, -18.0, 4.0, 30.0, 0.0),
        ("OHFD60 @ -21 dB + 5s +25 dB wideband burst", OhfdTier::Ohfd60, -21.0, 5.0, 25.0, 0.0),
        ("OHFD60 @ -21 dB + 10s +25 dB wideband burst", OhfdTier::Ohfd60, -21.0, 10.0, 25.0, 0.0),
        ("OHFD30 @ -18 dB + AGC pump (-20 dB x 2.0s)", OhfdTier::Ohfd30, -18.0, 0.5, 25.0, -20.0),
        ("OHFD60 @ -21 dB + 2x AGC dips (-20 dB x 2s)", OhfdTier::Ohfd60, -21.0, 0.5, 25.0, -20.0),
    ] {
        let ok = AtomicUsize::new(0);
        let next_i = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..n_threads {
                s.spawn(|| loop {
                    let i = next_i.fetch_add(1, Ordering::Relaxed);
                    if i >= t_count {
                        break;
                    }
                    let mut rng = Rng64::from_seed(0xB100_0000 ^ (i as u64) ^ (tier.idx() as u64));
                    let frame = make_unique_frame(i);
                    let tx = modulate_ohfd_complex(
                        &encode_ohfd_symbols(&frame, tier).unwrap(),
                        tier,
                        &OhfdModConfig { fs_hz: fs, carrier_hz: 5.0, ..OhfdModConfig::default() },
                    );
                    let noise_var = (fs / 2500.0) / 10f64.powf(snr_db / 10.0);
                    let burst_var = 10f64.powf(burst_rel_db / 10.0);
                    let pad = (1.5 * fs) as usize;
                    let total = tx.len() + 2 * pad;
                    let b_len = (burst_sec * fs) as usize;
                    let b0 = pad + tx.len() / 3;
                    let b2 = pad + (2 * tx.len()) / 3;
                    let agc_len = (2.0 * fs) as usize;
                    let agc_gain = 10f64.powf(agc_dip_db / 20.0);

                    let mut rx = Vec::with_capacity(total);
                    for n in 0..total {
                        let mut v = rng.complex_normal(noise_var);
                        if n >= pad && n < pad + tx.len() {
                            v += tx[n - pad];
                        }
                        if agc_dip_db < 0.0 {
                            let in_d1 = n >= b0 && n < b0 + agc_len;
                            let in_d2 = tier == OhfdTier::Ohfd60 && n >= b2 && n < b2 + agc_len;
                            if in_d1 || in_d2 {
                                v *= agc_gain;
                            }
                            if n >= b0 && n < b0 + b_len {
                                v += rng.complex_normal(burst_var);
                            }
                        } else if n >= b0 && n < b0 + b_len {
                            v += rng.complex_normal(burst_var);
                        }
                        rx.push(v);
                    }
                    let cfg = OhfdRxConfig {
                        tiers: vec![tier],
                        search_bw_hz: 200.0,
                        max_drift_hz_per_min: 2.0,
                        time_window_sec: Some((0.0, 3.0)),
                        osd_order: 3,
                        max_candidates_per_tier: 24,
                        ..OhfdRxConfig::default()
                    };
                    if decode_ohfd_baseband(&rx, &cfg).iter().any(|d| d.frame == frame) {
                        ok.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        println!(
            "  {:<46} -> {:>5.1}% ({}/{})",
            label,
            100.0 * ok.load(Ordering::Relaxed) as f64 / t_count as f64,
            ok.load(Ordering::Relaxed),
            t_count
        );
    }

    // --- 2. Cross-tier simultaneous collision (OHFD30 + OHFD120) ---
    println!("\n[2. CROSS-TIER] Weak OHFD120 @ -25 dB + Strong OHFD30 in same 200 Hz:");
    for &(label, df_hz, rel_db) in &[
        ("OHFD30 +10 dB, 40 Hz away", 40.0, 10.0),
        ("OHFD30 +20 dB, 15 Hz away (overlap)", 15.0, 20.0),
        ("OHFD30 +15 dB,  0 Hz (dead-on collision)", 0.0, 15.0),
    ] {
        let ok120 = AtomicUsize::new(0);
        let ok30 = AtomicUsize::new(0);
        let next_i = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..n_threads {
                s.spawn(|| loop {
                    let i = next_i.fetch_add(1, Ordering::Relaxed);
                    if i >= t_count {
                        break;
                    }
                    let mut rng = Rng64::from_seed(0xC200_0000 ^ (i as u64));
                    let f120 = make_unique_frame(i * 2);
                    let f30 = make_unique_frame(i * 2 + 1);
                    let tx120 = modulate_ohfd_complex(
                        &encode_ohfd_symbols(&f120, OhfdTier::Ohfd120).unwrap(),
                        OhfdTier::Ohfd120,
                        &OhfdModConfig { fs_hz: fs, carrier_hz: -20.0, ..OhfdModConfig::default() },
                    );
                    let tx30 = modulate_ohfd_complex(
                        &encode_ohfd_symbols(&f30, OhfdTier::Ohfd30).unwrap(),
                        OhfdTier::Ohfd30,
                        &OhfdModConfig { fs_hz: fs, carrier_hz: -20.0 + df_hz, ..OhfdModConfig::default() },
                    );
                    let gain30 = 10f64.powf(rel_db / 20.0);
                    let noise_var = (fs / 2500.0) / 10f64.powf(-25.0 / 10.0);
                    let pad = (2.0 * fs) as usize;
                    let total = tx120.len() + 2 * pad;
                    let s30 = pad + (30.0 * fs) as usize; // OHFD30 lands mid-OHFD120!
                    let mut rx: Vec<Complex64> =
                        (0..total).map(|_| rng.complex_normal(noise_var)).collect();
                    for (k, &v) in tx120.iter().enumerate() {
                        rx[pad + k] += v;
                    }
                    for (k, &v) in tx30.iter().enumerate() {
                        if s30 + k < rx.len() {
                            rx[s30 + k] += v * gain30;
                        }
                    }
                    let cfg = OhfdRxConfig {
                        tiers: vec![OhfdTier::Ohfd30, OhfdTier::Ohfd120],
                        search_bw_hz: 200.0,
                        max_drift_hz_per_min: 2.0,
                        time_window_sec: None,
                        osd_order: 3,
                        max_candidates_per_tier: 32,
                        ..OhfdRxConfig::default()
                    };
                    let decs = decode_ohfd_baseband(&rx, &cfg);
                    if decs.iter().any(|d| d.frame == f120) {
                        ok120.fetch_add(1, Ordering::Relaxed);
                    }
                    if decs.iter().any(|d| d.frame == f30) {
                        ok30.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        println!(
            "  {:<42} -> OHFD120={:>5.1}%, OHFD30={:>5.1}%",
            label,
            100.0 * ok120.load(Ordering::Relaxed) as f64 / t_count as f64,
            100.0 * ok30.load(Ordering::Relaxed) as f64 / t_count as f64,
        );
    }

    // --- 3. OHFD60 & OHFD120 Watterson Doppler Crossover Chart ---
    println!("\n[3. DOPPLER CROSSOVER] OHFD60 & OHFD120 on Watterson Moderate / Disturbed / NVIS:");
    for &(tier, preset, snrs) in &[
        (OhfdTier::Ohfd60, ChannelPreset::Moderate, [-18.0, -20.0, -22.0, -24.0]),
        (OhfdTier::Ohfd60, ChannelPreset::Disturbed, [-16.0, -18.0, -20.0, -22.0]),
        (OhfdTier::Ohfd60, ChannelPreset::Nvis, [-10.0, -14.0, -18.0, -20.0]),
        (OhfdTier::Ohfd120, ChannelPreset::Moderate, [-21.0, -23.0, -25.0, -27.0]),
        (OhfdTier::Ohfd120, ChannelPreset::Disturbed, [-16.0, -19.0, -22.0, -25.0]),
        (OhfdTier::Ohfd120, ChannelPreset::Nvis, [-10.0, -14.0, -18.0, -22.0]),
    ] {
        let mut line = format!("  {} {:<9}:", tier.mode_name(), format!("{preset:?}"));
        for &snr in &snrs {
            let p = run_point(
                tier,
                preset,
                snr,
                false,
                true,
                0.0,
                t_count,
                0xD300_0000 ^ (tier.idx() as u64 * 100) ^ (snr.abs() as u64),
                n_threads,
            );
            line.push_str(&format!("  {:>5.0}dB={:>5.1}%", snr, p.pct()));
        }
        println!("{line}");
    }

    // --- 4. Soundcard SRO / MCU clock-rate mismatch ---
    println!("\n[4. CLOCK / SRO] Linear time-stretch (±ppm) on AWGN (3 dB above 50% floor):");
    for &(tier, snr_db) in &[
        (OhfdTier::Ohfd30, -18.5),
        (OhfdTier::Ohfd60, -21.5),
        (OhfdTier::Ohfd120, -24.5),
    ] {
        let mut line = format!("  {} @ {:>5.1} dB:", tier.mode_name(), snr_db);
        for &ppm in &[0.0, 100.0, 300.0, 500.0, 1000.0] {
            let ok = AtomicUsize::new(0);
            let next_i = AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..n_threads {
                    s.spawn(|| loop {
                        let i = next_i.fetch_add(1, Ordering::Relaxed);
                        if i >= t_count {
                            break;
                        }
                        let mut rng = Rng64::from_seed(0xE400_0000 ^ (i as u64) ^ (ppm as u64));
                        let frame = make_unique_frame(i);
                        let raw_tx = modulate_ohfd_complex(
                            &encode_ohfd_symbols(&frame, tier).unwrap(),
                            tier,
                            &OhfdModConfig { fs_hz: fs, carrier_hz: 10.0, ..OhfdModConfig::default() },
                        );
                        let signed_ppm = if i.is_multiple_of(2) { ppm } else { -ppm };
                        let tx = if ppm > 0.0 {
                            resample_time_stretch(&raw_tx, signed_ppm)
                        } else {
                            raw_tx
                        };
                        let noise_var = (fs / 2500.0) / 10f64.powf(snr_db / 10.0);
                        let pad = (1.5 * fs) as usize;
                        let total = tx.len() + 2 * pad;
                        let mut rx: Vec<Complex64> =
                            (0..total).map(|_| rng.complex_normal(noise_var)).collect();
                        for (k, &v) in tx.iter().enumerate() {
                            rx[pad + k] += v;
                        }
                        let cfg = OhfdRxConfig {
                            tiers: vec![tier],
                            search_bw_hz: 200.0,
                            max_drift_hz_per_min: 2.0,
                            time_window_sec: Some((0.0, 3.0)),
                            osd_order: 3,
                            max_candidates_per_tier: 24,
                            ..OhfdRxConfig::default()
                        };
                        if decode_ohfd_baseband(&rx, &cfg).iter().any(|d| d.frame == frame) {
                            ok.fetch_add(1, Ordering::Relaxed);
                        }
                    });
                }
            });
            line.push_str(&format!(
                "  ±{:>4.0}ppm={:>5.1}%",
                ppm,
                100.0 * ok.load(Ordering::Relaxed) as f64 / t_count as f64
            ));
        }
        println!("{line}");
    }

    // --- 5. Drifting CW / PSU Birdie (+20 dB) ---
    println!("\n[5. DRIFTING CW] +20 dB CW birdie drifting across OHFD60 @ -21 dB:");
    for &drift_hm in &[0.0, 1.0, 2.0, 5.0] {
        let ok = AtomicUsize::new(0);
        let next_i = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..n_threads {
                s.spawn(|| loop {
                    let i = next_i.fetch_add(1, Ordering::Relaxed);
                    if i >= t_count {
                        break;
                    }
                    let mut rng = Rng64::from_seed(0xF500_0000 ^ (i as u64));
                    let frame = make_unique_frame(i);
                    let tx = modulate_ohfd_complex(
                        &encode_ohfd_symbols(&frame, OhfdTier::Ohfd60).unwrap(),
                        OhfdTier::Ohfd60,
                        &OhfdModConfig { fs_hz: fs, carrier_hz: -10.0, ..OhfdModConfig::default() },
                    );
                    let noise_var = (fs / 2500.0) / 10f64.powf(-21.0 / 10.0);
                    let cw_amp = 10.0f64; // +20 dB relative to OHFD60
                    let cw_dr = drift_hm / 60.0;
                    let pad = (1.5 * fs) as usize;
                    let total = tx.len() + 2 * pad;
                    let mut rx = Vec::with_capacity(total);
                    let mut ph = 0.0f64;
                    for n in 0..total {
                        let t = (n as f64) / fs;
                        let f_cw = -10.0 + 12.0 + cw_dr * t;
                        ph += std::f64::consts::TAU * f_cw / fs;
                        let mut v = rng.complex_normal(noise_var)
                            + Complex64::new(cw_amp * ph.cos(), cw_amp * ph.sin());
                        if n >= pad && n < pad + tx.len() {
                            v += tx[n - pad];
                        }
                        rx.push(v);
                    }
                    let cfg = OhfdRxConfig {
                        tiers: vec![OhfdTier::Ohfd60],
                        search_bw_hz: 200.0,
                        max_drift_hz_per_min: 2.0,
                        time_window_sec: Some((0.0, 3.0)),
                        osd_order: 3,
                        max_candidates_per_tier: 24,
                        ..OhfdRxConfig::default()
                    };
                    if decode_ohfd_baseband(&rx, &cfg).iter().any(|d| d.frame == frame) {
                        ok.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        println!(
            "  CW drift {:>3.1} Hz/min -> {:>5.1}% ({}/{})",
            drift_hm,
            100.0 * ok.load(Ordering::Relaxed) as f64 / t_count as f64,
            ok.load(Ordering::Relaxed),
            t_count
        );
    }

    // --- 6. Tilted IF passband roll-off + Back-to-back repeated beacon ---
    println!("\n[6. IF TILT & BACK-TO-BACK]:");
    for &slope_db in &[0.0, 6.0, 12.0, 18.0] {
        let ok = AtomicUsize::new(0);
        let next_i = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..n_threads {
                s.spawn(|| loop {
                    let i = next_i.fetch_add(1, Ordering::Relaxed);
                    if i >= t_count {
                        break;
                    }
                    let mut rng = Rng64::from_seed(0xF600_0000 ^ (i as u64));
                    let frame = make_unique_frame(i);
                    let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).unwrap();
                    let tx = modulate_ohfd_complex(
                        &syms,
                        OhfdTier::Ohfd30,
                        &OhfdModConfig { fs_hz: fs, carrier_hz: 0.0, ..OhfdModConfig::default() },
                    );
                    let sp_sym = OhfdTier::Ohfd30.samples_per_symbol_800hz();
                    let noise_var = (fs / 2500.0) / 10f64.powf(-18.0 / 10.0);
                    let pad = (1.5 * fs) as usize;
                    let total = tx.len() + 2 * pad;
                    let mut rx: Vec<Complex64> =
                        (0..total).map(|_| rng.complex_normal(noise_var)).collect();
                    // Apply per-symbol frequency-dependent attenuation (0 dB @ tone 0 -> -slope_db @ tone 7)
                    for (k, &v) in tx.iter().enumerate() {
                        let sym = (k / sp_sym).min(syms.len() - 1);
                        let tone = syms[sym] as f64;
                        let att_db = -slope_db * (tone / 7.0);
                        rx[pad + k] += v * 10f64.powf(att_db / 20.0);
                    }
                    let cfg = OhfdRxConfig {
                        tiers: vec![OhfdTier::Ohfd30],
                        search_bw_hz: 200.0,
                        max_drift_hz_per_min: 2.0,
                        time_window_sec: Some((0.0, 3.0)),
                        osd_order: 3,
                        max_candidates_per_tier: 24,
                        ..OhfdRxConfig::default()
                    };
                    if decode_ohfd_baseband(&rx, &cfg).iter().any(|d| d.frame == frame) {
                        ok.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        println!(
            "  IF tilt {:>4.1} dB across OHFD30 tones (@ -18 dB) -> {:>5.1}% ({}/{})",
            slope_db,
            100.0 * ok.load(Ordering::Relaxed) as f64 / t_count as f64,
            ok.load(Ordering::Relaxed),
            t_count
        );
    }

    // Back-to-back repeated beacon (same callsign, seq=1 then seq=2, 65s buffer)
    {
        let mut rng = Rng64::from_seed(0xB2B0_0001);
        let mut f1 = make_unique_frame(0);
        f1.seq = 1;
        let mut f2 = f1.clone();
        f2.seq = 2;
        let tx1 = modulate_ohfd_complex(
            &encode_ohfd_symbols(&f1, OhfdTier::Ohfd30).unwrap(),
            OhfdTier::Ohfd30,
            &OhfdModConfig { fs_hz: fs, carrier_hz: 25.0, ..OhfdModConfig::default() },
        );
        let tx2 = modulate_ohfd_complex(
            &encode_ohfd_symbols(&f2, OhfdTier::Ohfd30).unwrap(),
            OhfdTier::Ohfd30,
            &OhfdModConfig { fs_hz: fs, carrier_hz: 25.0, ..OhfdModConfig::default() },
        );
        let noise_var = (fs / 2500.0) / 10f64.powf(-18.0 / 10.0);
        let total = (65.0 * fs) as usize;
        let mut rx: Vec<Complex64> = (0..total).map(|_| rng.complex_normal(noise_var)).collect();
        let s1 = (1.5 * fs) as usize;
        let s2 = (31.5 * fs) as usize;
        for (k, &v) in tx1.iter().enumerate() {
            rx[s1 + k] += v;
        }
        for (k, &v) in tx2.iter().enumerate() {
            rx[s2 + k] += v;
        }
        let cfg = OhfdRxConfig {
            tiers: vec![OhfdTier::Ohfd30],
            search_bw_hz: 200.0,
            max_drift_hz_per_min: 2.0,
            time_window_sec: None,
            osd_order: 3,
            max_candidates_per_tier: 32,
            ..OhfdRxConfig::default()
        };
        let decs = decode_ohfd_baseband(&rx, &cfg);
        let got1 = decs.iter().any(|d| d.frame == f1);
        let got2 = decs.iter().any(|d| d.frame == f2);
        println!(
            "  Back-to-back OHFD30 (same call, seq 1 & 2, 65s buf) -> seq1={got1}, seq2={got2}, total_decs={}",
            decs.len()
        );
    }
}
