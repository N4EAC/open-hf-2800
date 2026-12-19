//! Attenuated upstream rail-clipping detector for the startup RX audio probe.
//!
//! Some setups clip at a digital rail upstream (e.g. a virtual audio cable fed above 0 dBFS) and a
//! later volume control scales the flat tops down, so the capture peaks far below 0.95 but has the
//! EVM ceiling of a clipped signal (M9IAN, issue #88: rails at +/-826/32768).
//!
//! The signature is a per-LSB pile-up at each polarity's peak: hard clipping puts every sample
//! that would have exceeded the rail *on* it, so the rail holds several times more samples per
//! LSB than the wider band just below it (`max(5% RMS, 3 LSB)` wide, normalized by `width / LSB`).
//! Clean noise thins out towards its peak, and a clean sine has at most about as many samples per
//! LSB at the top as just under it.
//!
//! Run it on the device's raw capture: band-limited resampling rings around flat tops and removes
//! the pile-up (the sample-rate converter is downstream of the probe for that reason).
//!
//! Strongly tonal windows are skipped. A quantized tone whose period is a whole number of samples
//! (1500 Hz at 48 kHz repeats every 32 samples) has only a handful of distinct values, so any
//! amplitude-histogram test sees a pile-up at its peak. A clipped pure tone is therefore not
//! reported either; startup RX audio is normally band noise, where clipping is what matters.
//! Python parity: `rig_io.detect_upstream_rail_clipping` implements the same rules.

use ohf_l2::RxRailClipReport;
use realfft::RealFftPlanner;

/// Minimum samples in a window (shorter windows are never judged).
pub const RAIL_CLIP_MIN_SAMPLES: usize = 256;
/// Peaks below this (about -46 dBFS) are too quiet to judge.
pub const RAIL_CLIP_MIN_PEAK: f64 = 0.005;
/// Minimum samples on the rails before clipping is reported.
pub const RAIL_CLIP_MIN_RAIL_SAMPLES: usize = 20;
/// `rail / near-rail` count ratio at or above which the window is clipped.
pub const RAIL_CLIP_MIN_RATIO: f64 = 2.5;
/// Share of energy in the 4 strongest spectral peaks at or above which the window is skipped.
pub const RAIL_CLIP_TONAL_SKIP: f64 = 0.95;

const LSB_16: f64 = 1.0 / 32768.0;

/// Share of the window's energy in its 4 strongest spectral peaks (each +/-3 bins, Hann window).
fn tonal_fraction(x: &[f64]) -> f64 {
    let n = x.len();
    let mean = x.iter().sum::<f64>() / n as f64;
    let mut planner = RealFftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(n);
    let mut input: Vec<f64> = x
        .iter()
        .enumerate()
        .map(|(i, &v)| {
            let w = 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / (n - 1) as f64).cos();
            (v - mean) * w
        })
        .collect();
    let mut spec = fft.make_output_vec();
    if fft.process(&mut input, &mut spec).is_err() {
        return 0.0;
    }
    let mut p: Vec<f64> = spec.iter().map(|c| c.norm_sqr()).collect();
    let total: f64 = p.iter().sum();
    if total <= 0.0 || !total.is_finite() {
        return 0.0;
    }
    let mut top = 0.0;
    for _ in 0..4 {
        let (k, _) = p
            .iter()
            .enumerate()
            .fold((0, f64::NEG_INFINITY), |acc, (i, &v)| if v > acc.1 { (i, v) } else { acc });
        let lo = k.saturating_sub(3);
        let hi = (k + 4).min(p.len());
        for v in &mut p[lo..hi] {
            top += *v;
            *v = 0.0;
        }
    }
    top / total
}

/// Detect digital rail clipping even when a later volume control attenuated it below 0.95.
pub fn detect_upstream_rail_clipping(samples: &[f64]) -> RxRailClipReport {
    let mut rep = RxRailClipReport {
        clipped: false,
        skipped_tonal: false,
        rail_peak: 0.0,
        rail_samples: 0,
        near_rail_samples: 0,
        density_ratio: 0.0,
        tonal_fraction: 0.0,
    };
    if samples.len() < RAIL_CLIP_MIN_SAMPLES {
        return rep;
    }
    let x: Vec<f64> = samples
        .iter()
        .map(|&v| if v.is_finite() { v } else { 0.0 })
        .collect();
    let pos = x.iter().copied().fold(0.0_f64, f64::max);
    let neg = x.iter().copied().fold(0.0_f64, |a, v| a.max(-v));
    let pk = pos.max(neg);
    rep.rail_peak = pk;
    if pk < RAIL_CLIP_MIN_PEAK {
        return rep;
    }
    rep.tonal_fraction = tonal_fraction(&x);
    if rep.tonal_fraction >= RAIL_CLIP_TONAL_SKIP {
        rep.skipped_tonal = true;
        return rep;
    }
    let rms = (x.iter().map(|v| v * v).sum::<f64>() / x.len() as f64).sqrt();
    let eps = (0.5 * LSB_16).min(1e-3 * pk);
    let width = (0.05 * rms).max(3.0 * LSB_16);
    let (mut rail, mut band) = (0usize, 0usize);
    for (sign, top) in [(1.0_f64, pos), (-1.0, neg)] {
        // A polarity far below the overall peak can't be on a shared rail.
        if top < 0.5 * pk {
            continue;
        }
        for &v in &x {
            let a = sign * v;
            if a >= top - eps {
                rail += 1;
            } else if a >= top - eps - width {
                band += 1;
            }
        }
    }
    rep.rail_samples = rail;
    rep.near_rail_samples = band;
    // Normalize the wider near-rail band back to a 1-LSB bin so it compares apples-to-apples with
    // the rail bin (without this, M9IAN's real ~2.3σ clipping at 0.0252 with an 18-21 LSB band
    // scored 0.47-0.97x and missed all 5/5 failed-burst WAVs).
    let eff_bins = (width / LSB_16).max(1.0);
    let band_per_lsb = (band as f64) / eff_bins;
    rep.density_ratio = (rail as f64) / band_per_lsb.max(1.0);
    rep.clipped = rail >= RAIL_CLIP_MIN_RAIL_SAMPLES && rep.density_ratio >= RAIL_CLIP_MIN_RATIO;
    rep
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    struct Rng(u64);
    impl Rng {
        fn uniform(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            ((self.0 >> 11) as f64 / (1u64 << 53) as f64).clamp(1e-12, 1.0 - 1e-12)
        }
        fn normal(&mut self) -> f64 {
            let (u1, u2) = (self.uniform(), self.uniform());
            (-2.0 * u1.ln()).sqrt() * (TAU * u2).cos()
        }
    }

    fn quant(v: f64) -> f64 {
        (v * 32768.0).round() / 32768.0
    }

    /// Gaussian noise band-limited to 300..2700 Hz (like SSB receiver audio), unit RMS.
    fn band_noise(rng: &mut Rng, n: usize, fs: f64) -> Vec<f64> {
        let mut planner = RealFftPlanner::<f64>::new();
        let fwd = planner.plan_fft_forward(n);
        let inv = planner.plan_fft_inverse(n);
        let mut x: Vec<f64> = (0..n).map(|_| rng.normal()).collect();
        let mut spec = fwd.make_output_vec();
        fwd.process(&mut x, &mut spec).unwrap();
        for (k, c) in spec.iter_mut().enumerate() {
            let f = k as f64 * fs / n as f64;
            if !(300.0..=2700.0).contains(&f) {
                *c = num_complex::Complex64::new(0.0, 0.0);
            }
        }
        spec[0].im = 0.0;
        if n.is_multiple_of(2) {
            let last = spec.len() - 1;
            spec[last].im = 0.0;
        }
        let mut y = inv.make_output_vec();
        inv.process(&mut spec, &mut y).unwrap();
        let rms = (y.iter().map(|v| v * v).sum::<f64>() / n as f64).sqrt();
        y.iter().map(|v| v / rms).collect()
    }

    /// PR #92 review: clean steady tones (any amplitude/phase, including 1500 Hz, whose 32-sample
    /// period defeated the first detector) and clean noise must never be reported as clipped.
    #[test]
    fn clean_tones_and_noise_are_never_reported_as_upstream_clipping() {
        let fs = 48_000.0;
        let n = 24_000;
        for f in [50.0, 300.0, 1000.0, 1500.0, 2000.0, 2700.0] {
            for i in 0..60 {
                let amp = 0.004 * (150.0_f64).powf(i as f64 / 59.0);
                for ph in [0.0, 0.3, 1.1] {
                    let x: Vec<f64> = (0..n)
                        .map(|k| quant(amp * (TAU * f * k as f64 / fs + ph).sin()))
                        .collect();
                    let rep = detect_upstream_rail_clipping(&x);
                    assert!(!rep.clipped, "clean {f} Hz amp {amp:.5} ph {ph}: {rep:?}");
                }
            }
        }
        // Two and three commensurate tones (few distinct sample values).
        for amp in [0.006, 0.02, 0.1, 0.3] {
            let x: Vec<f64> = (0..n)
                .map(|k| {
                    let t = k as f64 / fs;
                    quant(amp * ((TAU * 500.0 * t).sin() + (TAU * 1000.0 * t + 0.7).sin()
                        + (TAU * 1500.0 * t + 1.4).sin()) / 3.0)
                })
                .collect();
            assert!(!detect_upstream_rail_clipping(&x).clipped, "3 tones amp {amp}");
        }
        let mut rng = Rng(0x1234_5678_9abc_def0);
        for amp in [0.003, 0.01, 0.05, 0.3] {
            let white: Vec<f64> = (0..n).map(|_| quant(amp * rng.normal())).collect();
            assert!(!detect_upstream_rail_clipping(&white).clipped, "white amp {amp}");
            let band: Vec<f64> = band_noise(&mut rng, n, fs).iter().map(|v| quant(amp * v)).collect();
            assert!(!detect_upstream_rail_clipping(&band).clipped, "band amp {amp}");
            let mix: Vec<f64> = band_noise(&mut rng, n, fs)
                .iter()
                .enumerate()
                .map(|(k, v)| quant(amp * (v + (TAU * 1500.0 * k as f64 / fs).sin())))
                .collect();
            assert!(!detect_upstream_rail_clipping(&mix).clipped, "noise+tone amp {amp}");
        }
        assert!(!detect_upstream_rail_clipping(&vec![0.0; n]).clipped);
    }

    /// The M9IAN pattern: noise hard-clipped at a rail, then scaled down. Caught for white and
    /// SSB-band noise, at 48 and 44.1 kHz, from light (3 sigma) to heavy (1 sigma) clipping.
    #[test]
    fn attenuated_clipped_noise_is_detected_at_48k_and_44k1() {
        let mut rng = Rng(0xdead_beef_cafe_babe);
        for fs in [48_000.0, 44_100.0] {
            let n = (fs / 2.0) as usize;
            for clip_sigma in [1.0, 1.5, 2.0, 2.5, 3.0] {
                for att in [826.0 / 32768.0, 0.05, 0.2, 0.6] {
                    for band in [false, true] {
                        let s: Vec<f64> = if band {
                            band_noise(&mut rng, n, fs)
                        } else {
                            (0..n).map(|_| rng.normal()).collect()
                        };
                        let x: Vec<f64> = s
                            .iter()
                            .map(|v| quant(att * (v / clip_sigma).clamp(-1.0, 1.0)))
                            .collect();
                        let rep = detect_upstream_rail_clipping(&x);
                        assert!(
                            rep.clipped,
                            "missed fs {fs} clip {clip_sigma} sigma att {att} band {band}: {rep:?}"
                        );
                    }
                }
            }
        }
    }

    /// Rust/Python parity: the same xorshift vector as `modem/tests/test_m3_review_hardening.py`
    /// `rail_clip_parity_vector()` must give the same counts in both ports.
    #[test]
    fn python_parity_vector_counts_match() {
        let mut rng = Rng(0x0BAD_5EED_1234_5678);
        let x: Vec<f64> = (0..24_000)
            .map(|_| quant(826.0 / 32768.0 * (rng.normal() / 2.0).clamp(-1.0, 1.0)))
            .collect();
        let rep = detect_upstream_rail_clipping(&x);
        assert_eq!(
            (rep.rail_samples, rep.near_rail_samples, rep.clipped),
            (1149, 142, true),
            "{rep:?}"
        );
        assert!(rep.density_ratio > 150.0, "{rep:?}");
    }

    #[test]
    fn m9ian_level_2p6_sigma_clipped_noise_is_detected() {
        // Real M9IAN WAVs had ~63-87 rail samples vs ~70-186 samples across an 18-21 LSB band.
        let mut rng = Rng(0x51A7_1234_9876_FEDC);
        let x: Vec<f64> = (0..24_000)
            .map(|_| quant(826.0 / 32768.0 * (rng.normal() / 2.6).clamp(-1.0, 1.0)))
            .collect();
        let rep = detect_upstream_rail_clipping(&x);
        assert!(rep.clipped, "missed ~2.6 sigma attenuated clipping: {rep:?}");
        assert!(rep.rail_samples >= RAIL_CLIP_MIN_RAIL_SAMPLES);
        assert!(rep.density_ratio >= RAIL_CLIP_MIN_RATIO);
    }

    #[test]
    fn tone_dominated_windows_are_skipped_not_judged() {
        let x: Vec<f64> = (0..24_000)
            .map(|k| quant(0.0252 * (1.25 * (TAU * 1000.0 * k as f64 / 48_000.0).sin()).clamp(-1.0, 1.0)))
            .collect();
        let rep = detect_upstream_rail_clipping(&x);
        assert!(rep.skipped_tonal && !rep.clipped, "{rep:?}");
    }
}
