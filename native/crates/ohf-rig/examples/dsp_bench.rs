//! Reproducible DSP hot-path microbenchmark for `ohf-phy` and `ohf-rig`.
//!
//! Run on build host (`random`):
//!   `native/build_on_random.sh run --release -p ohf-rig --example dsp_bench`

use std::f64::consts::PI;
use std::hint::black_box;
use std::time::Instant;

use num_complex::Complex64;
use ohf_phy::constellations::{demap_llr_max_log, get_constellation, soft_symbols_from_llrs};
use ohf_phy::equalizer::equalize_and_decode_blocks;
use ohf_phy::filters::{convolve_full_real_fir, fast_matched_filter_bb, kaiser_lpf};
use ohf_phy::harq::get_ir_harq_codec;
use ohf_phy::ldpc::get_ldpc_code;
use ohf_phy::modem::{DecodeMode, HarqPhyModem};
use ohf_phy::sync::acquire_preamble;
use ohf_phy::tables::{mode_geom, CodeRate, ConstellationId};
use ohf_proto::{GearId, AUDIO_FS_HZ, BASEBAND_FS_HZ, DEFAULT_NARROW_SLOTS_HZ, USB_CARRIER_HZ};
use ohf_rig::audio::SincResampler;
use ohf_rig::detector::MultiSlotBurstDetector;

struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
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

fn bench<F: FnMut()>(name: &str, iters: usize, mut f: F) {
    // Warmup
    f();
    let t0 = Instant::now();
    for _ in 0..iters {
        f();
    }
    let elapsed = t0.elapsed();
    let per_iter_us = (elapsed.as_secs_f64() * 1e6) / (iters as f64);
    println!("{name:<44} {per_iter_us:10.2} us/iter  ({iters} iters, total {:.1} ms)", elapsed.as_secs_f64() * 1e3);
}

fn main() {
    println!("=== open-hf-2800 DSP hot-path benchmark ===");
    #[cfg(target_arch = "x86_64")]
    println!(
        "arch=x86_64 avx2={} fma={} sse4.1={}",
        std::arch::is_x86_feature_detected!("avx2"),
        std::arch::is_x86_feature_detected!("fma"),
        std::arch::is_x86_feature_detected!("sse4.1"),
    );
    #[cfg(target_arch = "aarch64")]
    println!("arch=aarch64 neon=true");

    let mut rng = Lcg::new(0x5eed_cafe_1234_5678);

    // 1. QC-LDPC decode_one (hard noisy codewords forcing full 25 iterations + converging noisy)
    for &(rate, label) in &[
        (CodeRate::R1_2, "ldpc_decode_one R1/2 N=576 (25 iters)"),
        (CodeRate::R3_4, "ldpc_decode_one R3/4 N=576 (25 iters)"),
        (CodeRate::R5_6, "ldpc_decode_one R5/6 N=576 (25 iters)"),
    ] {
        let code = get_ldpc_code(rate);
        // Zero-mean small noise forces full 25 iterations deterministically.
        let llrs: Vec<f64> = (0..code.n_bits).map(|_| rng.normal() * 0.5).collect();
        bench(label, 500, || {
            black_box(code.decode_one(black_box(&llrs), 25, 0.75, 20.0));
        });
    }
    {
        let codec = get_ir_harq_codec(CodeRate::R3_4);
        let llrs_j1: Vec<f64> = (0..codec.joint1.n_bits).map(|_| rng.normal() * 0.5).collect();
        bench("ldpc_decode_one R3/4+IR1 N=864 (25 iters)", 300, || {
            black_box(codec.joint1.decode_one(black_box(&llrs_j1), 25, 0.75, 20.0));
        });
        let llrs_j2: Vec<f64> = (0..codec.joint2.n_bits).map(|_| rng.normal() * 0.5).collect();
        bench("ldpc_decode_one R3/4+IR2 N=1152 (25 iters)", 300, || {
            black_box(codec.joint2.decode_one(black_box(&llrs_j2), 25, 0.75, 20.0));
        });
    }

    // 2. Constellation soft demapping & soft symbols
    let syms_1k: Vec<Complex64> = (0..1024)
        .map(|_| Complex64::new(rng.normal() * 0.7, rng.normal() * 0.7))
        .collect();
    let nv_1k = vec![0.05f64; 1024];
    for &(cid, name) in &[
        (ConstellationId::Apsk16, "16-APSK"),
        (ConstellationId::Apsk64, "64-APSK"),
        (ConstellationId::Apsk128, "128-APSK"),
    ] {
        let c = get_constellation(cid);
        bench(&format!("demap_llr_max_log {name} (1024 syms)"), 200, || {
            black_box(demap_llr_max_log(black_box(&syms_1k), black_box(&nv_1k), c, 0, 20.0));
        });
        let llrs: Vec<f64> = (0..1024 * c.bits_per_symbol)
            .map(|_| rng.normal() * 4.0)
            .collect();
        bench(&format!("soft_symbols_from_llrs {name} (1024 syms)"), 100, || {
            black_box(soft_symbols_from_llrs(black_box(&llrs), c, 0));
        });
    }

    // 3. FIR convolution & matched filtering
    let bb_1s: Vec<Complex64> = (0..BASEBAND_FS_HZ as usize)
        .map(|_| Complex64::new(rng.normal(), rng.normal()))
        .collect();
    let fir33 = kaiser_lpf(0.2, 33, 6.0);
    bench("convolve_full_real_fir 33-tap (19200)", 100, || {
        black_box(convolve_full_real_fir(black_box(&bb_1s), black_box(&fir33)));
    });
    bench("fast_matched_filter_bb wide sps=8 (19200)", 50, || {
        black_box(fast_matched_filter_bb(black_box(&bb_1s), 8, 0.15, 24));
    });
    bench("fast_matched_filter_bb narrow sps=48 (19200)", 50, || {
        black_box(fast_matched_filter_bb(black_box(&bb_1s), 48, 0.18, 24));
    });

    // 4. Preamble acquisition (wide & narrow noise scans - 100% duty cycle idle RX cost)
    let bb_wide_scan = &bb_1s[..(0.75 * BASEBAND_FS_HZ as f64) as usize];
    let bb_narrow_scan: Vec<Complex64> = (0..(1.55 * BASEBAND_FS_HZ as f64) as usize)
        .map(|_| Complex64::new(rng.normal(), rng.normal()))
        .collect();
    bench("acquire_preamble wide 0.75s (250 Hz CFO)", 50, || {
        black_box(acquire_preamble(black_box(bb_wide_scan), BASEBAND_FS_HZ as f64, false, 250.0, 28.0));
    });
    bench("acquire_preamble narrow 1.55s (250 Hz CFO)", 20, || {
        black_box(acquire_preamble(black_box(&bb_narrow_scan), BASEBAND_FS_HZ as f64, true, 250.0, 28.0));
    });

    // 5. Equalizer (TV-MMSE narrow + wide fading + FFT-FDE G7)
    {
        let geom_w = mode_geom(false);
        let n_blk = 12usize;
        let n_syms = geom_w.n_uw + n_blk * geom_w.n_block();
        let rx_syms: Vec<Complex64> = (0..n_syms)
            .map(|_| Complex64::new(rng.normal(), rng.normal()))
            .collect();
        bench("equalize_and_decode_blocks G7 3-pass (12 blk)", 15, || {
            black_box(equalize_and_decode_blocks(
                black_box(&rx_syms),
                n_blk,
                geom_w.n_data,
                geom_w.n_uw,
                geom_w.l_pre,
                geom_w.l_post,
                ConstellationId::Apsk128,
                CodeRate::R5_6,
                14,
                0,
                3,
                25,
                20.0,
            ));
        });
    }
    {
        let geom_n = mode_geom(true);
        let n_blk = 24usize;
        let n_syms = geom_n.n_uw + n_blk * geom_n.n_block();
        let rx_syms: Vec<Complex64> = (0..n_syms)
            .map(|_| Complex64::new(rng.normal(), rng.normal()))
            .collect();
        bench("equalize_and_decode_blocks N2 TV-MMSE (24 blk)", 15, || {
            black_box(equalize_and_decode_blocks(
                black_box(&rx_syms),
                n_blk,
                geom_n.n_data,
                geom_n.n_uw,
                geom_n.l_pre,
                geom_n.l_post,
                ConstellationId::Qpsk,
                CodeRate::R1_2,
                2,
                0,
                3,
                25,
                20.0,
            ));
        });
    }

    // 6. End-to-end HarqPhyModem decode_harq_baseband (G4, G7, N2)
    for &(gear, snr_db, payload_len, label) in &[
        (GearId::G4, 14.0f64, 300usize, "modem decode_harq_baseband G4 (300B @ 14dB)"),
        (GearId::G7, 24.0f64, 600usize, "modem decode_harq_baseband G7 (600B @ 24dB)"),
        (GearId::N2, 8.0f64, 96usize, "modem decode_harq_baseband N2 (96B @ 8dB)"),
    ] {
        let tx_modem = HarqPhyModem::new(16);
        let payload: Vec<u8> = (0..payload_len).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
        let burst = tx_modem
            .encode_harq_burst(&payload, gear, "NT7S", 1, 0, USB_CARRIER_HZ as f64, -3.0)
            .expect("encode");
        let sig_pwr = burst.baseband_iq.iter().map(|v| v.norm_sqr()).sum::<f64>()
            / (burst.baseband_iq.len().max(1) as f64);
        let noise_std = (sig_pwr / 10.0f64.powf(snr_db / 10.0) / 2.0).sqrt();
        let mut noisy = vec![Complex64::new(0.0, 0.0); 2400 + burst.baseband_iq.len() + 2400];
        for (i, s) in noisy.iter_mut().enumerate() {
            let base = if i >= 2400 && i < 2400 + burst.baseband_iq.len() {
                burst.baseband_iq[i - 2400]
            } else {
                Complex64::new(0.0, 0.0)
            };
            *s = base + Complex64::new(rng.normal() * noise_std, rng.normal() * noise_std);
        }
        let mode = if gear.is_narrow() {
            DecodeMode::Narrow
        } else {
            DecodeMode::Wide
        };
        let mut rx_modem = HarqPhyModem::new(16);
        let check = rx_modem.decode_harq_baseband(&noisy, mode, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(check.payload_ok, "{label} failed decode sanity check");
        bench(label, 10, || {
            let mut m = HarqPhyModem::new(16);
            black_box(m.decode_harq_baseband(
                black_box(&noisy),
                mode,
                250.0,
                None,
                3,
                USB_CARRIER_HZ as f64,
            ));
        });
    }

    // 7. SincResampler 44.1 kHz -> 48 kHz (1 second of steady-state streaming audio in 50 ms chunks)
    {
        let chunk_44k: Vec<f64> = (0..2205).map(|i| (i as f64 * 0.1).sin()).collect();
        let mut r = SincResampler::new(44_100, AUDIO_FS_HZ);
        bench("SincResampler 44.1k->48k (1.0s audio)", 10, || {
            for _ in 0..20 {
                black_box(r.process(black_box(&chunk_44k)));
            }
        });
    }

    // 8. MultiSlotBurstDetector 100% duty-cycle idle RX (5 seconds of 48 kHz noise, 4 narrow slots + wide)
    {
        let slots: Vec<f64> = DEFAULT_NARROW_SLOTS_HZ.iter().map(|&v| v as f64).collect();
        let chunks: Vec<Vec<f64>> = (0..100)
            .map(|_| (0..2400).map(|_| rng.normal() * 0.01).collect())
            .collect();
        bench("MultiSlotBurstDetector 5.0s idle (wide+4slot)", 3, || {
            let mut det = MultiSlotBurstDetector::new(
                AUDIO_FS_HZ as f64,
                USB_CARRIER_HZ as f64,
                &slots,
                true,
                0.35,
                None,
            );
            for c in &chunks {
                black_box(det.push(black_box(c), false));
            }
        });
    }
}
