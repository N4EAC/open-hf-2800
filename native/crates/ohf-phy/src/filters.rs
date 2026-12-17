//! RRC pulse shaping, Kaiser FIR filters, FFT convolution, Hilbert USB conversion & SRO resampling.
//!
//! Direct bit-exact port of `sim/open_hf_sim/filters.py` and `bench/open_hf_bench/audio_io.py`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::f64::consts::PI;
use std::sync::{Arc, Mutex, OnceLock};

use num_complex::{Complex32, Complex64};
use ohf_proto::{AUDIO_FS_HZ, BASEBAND_FS_HZ};
use realfft::RealFftPlanner;
use rustfft::{Fft, FftPlanner};

use crate::simd::{c64_freq_shift, c64_real_axpy, mul_c64};

thread_local! {
    static FFT_PLANNER_64: RefCell<FftPlanner<f64>> = RefCell::new(FftPlanner::new());
    static FFT_PLANNER_32: RefCell<FftPlanner<f32>> = RefCell::new(FftPlanner::new());
    static RFFT_PLANNER_64: RefCell<RealFftPlanner<f64>> = RefCell::new(RealFftPlanner::new());
}

/// Forward complex FFT (`f64`, zero-padded or truncated to `n_fft`).
pub fn fft_c64(input: &[Complex64], n_fft: usize) -> Vec<Complex64> {
    let mut buf = vec![Complex64::new(0.0, 0.0); n_fft];
    let n_copy = input.len().min(n_fft);
    buf[..n_copy].copy_from_slice(&input[..n_copy]);
    FFT_PLANNER_64.with(|p| {
        let fft = p.borrow_mut().plan_fft_forward(n_fft);
        fft.process(&mut buf);
    });
    buf
}

/// Inverse complex FFT (`f64`, normalized by `1 / n_fft` to match NumPy `np.fft.ifft`).
pub fn ifft_c64(input: &[Complex64], n_fft: usize) -> Vec<Complex64> {
    let mut buf = vec![Complex64::new(0.0, 0.0); n_fft];
    let n_copy = input.len().min(n_fft);
    buf[..n_copy].copy_from_slice(&input[..n_copy]);
    FFT_PLANNER_64.with(|p| {
        let fft = p.borrow_mut().plan_fft_inverse(n_fft);
        fft.process(&mut buf);
    });
    let inv_n = 1.0 / (n_fft as f64);
    for v in &mut buf {
        *v *= inv_n;
    }
    buf
}

/// Forward complex FFT (`f32`, zero-padded or truncated to `n_fft`).
pub fn fft_c32(input: &[Complex32], n_fft: usize) -> Vec<Complex32> {
    let mut buf = vec![Complex32::new(0.0, 0.0); n_fft];
    let n_copy = input.len().min(n_fft);
    buf[..n_copy].copy_from_slice(&input[..n_copy]);
    FFT_PLANNER_32.with(|p| {
        let fft = p.borrow_mut().plan_fft_forward(n_fft);
        fft.process(&mut buf);
    });
    buf
}

/// Return a cached thread-local inverse `f32` FFT plan of length `n_fft`.
pub(crate) fn plan_ifft_c32(n_fft: usize) -> Arc<dyn Fft<f32>> {
    FFT_PLANNER_32.with(|p| p.borrow_mut().plan_fft_inverse(n_fft))
}

/// Inverse complex FFT (`f32`, normalized by `1 / n_fft`) operating in-place on `buf`.
pub fn ifft_c32_in_place(buf: &mut [Complex32]) {
    let n_fft = buf.len();
    FFT_PLANNER_32.with(|p| {
        let fft = p.borrow_mut().plan_fft_inverse(n_fft);
        fft.process(buf);
    });
    let inv_n = 1.0f32 / (n_fft as f32);
    for v in buf.iter_mut() {
        *v *= inv_n;
    }
}

/// Real-to-complex FFT (`f64`, length `n_fft` -> `n_fft / 2 + 1` complex bins).
pub fn rfft_f64(input: &[f64], n_fft: usize) -> Vec<Complex64> {
    let mut in_buf = vec![0.0f64; n_fft];
    let n_copy = input.len().min(n_fft);
    in_buf[..n_copy].copy_from_slice(&input[..n_copy]);
    RFFT_PLANNER_64.with(|p| {
        let r2c = p.borrow_mut().plan_fft_forward(n_fft);
        let mut out = r2c.make_output_vec();
        r2c.process(&mut in_buf, &mut out)
            .expect("rfft_f64 length mismatch");
        out
    })
}

/// Modified Bessel function of the first kind `I_0(x)` (Cephes/Abramowitz-Stegun polynomial, `< 1e-14` error).
pub fn bessel_i0(x: f64) -> f64 {
    let ax = x.abs();
    if ax < 15.0 {
        let mut sum = 1.0f64;
        let mut term = 1.0f64;
        let half_x2 = 0.25 * ax * ax;
        for k in 1..=40 {
            let kf = k as f64;
            term *= half_x2 / (kf * kf);
            sum += term;
            if term <= sum * 1e-16 {
                break;
            }
        }
        sum
    } else {
        // Asymptotic expansion for large |x|
        let inv = 1.0 / (8.0 * ax);
        let mut sum = 1.0f64;
        let mut term = 1.0f64;
        for k in 1..=12 {
            let m = (2 * k - 1) as f64;
            term *= (m * m) * inv / (k as f64);
            sum += term;
        }
        (ax.exp() / (2.0 * PI * ax).sqrt()) * sum
    }
}

/// Normalized sinc function matching `numpy.sinc(x) = sin(pi * x) / (pi * x)`.
#[inline]
pub fn sinc_norm(x: f64) -> f64 {
    if x.abs() < 1e-15 {
        1.0
    } else {
        let px = PI * x;
        px.sin() / px
    }
}

/// Linear-phase Kaiser-windowed sinc lowpass FIR (`sum(h) == 1.0`, matching `_kaiser_lpf`).
pub fn kaiser_lpf(cutoff_norm: f64, n_taps: usize, beta: f64) -> Vec<f64> {
    let denom = bessel_i0(beta);
    let mid = (n_taps - 1) as f64 / 2.0;
    let mut h = Vec::with_capacity(n_taps);
    let mut sum = 0.0f64;
    for i in 0..n_taps {
        let n = (i as f64) - mid;
        let ratio = if n_taps > 1 {
            (2.0 * (i as f64) / ((n_taps - 1) as f64)) - 1.0
        } else {
            0.0
        };
        let arg = (1.0 - ratio * ratio).max(0.0).sqrt();
        let win = bessel_i0(beta * arg) / denom;
        let v = 2.0 * cutoff_norm * sinc_norm(2.0 * cutoff_norm * n) * win;
        h.push(v);
        sum += v;
    }
    if sum.abs() > 1e-18 {
        for v in &mut h {
            *v /= sum;
        }
    }
    h
}

/// Design unit-energy Root-Raised-Cosine FIR taps (`len = span_symbols * sps + 1`, `sum(h^2) == 1.0`).
pub fn design_rrc_taps(sps: usize, alpha: f64, span_symbols: usize) -> Vec<f64> {
    let n_taps = span_symbols * sps + 1;
    let mid = (n_taps - 1) as f64 / 2.0;
    let sps_f = sps as f64;
    let mut h = vec![0.0f64; n_taps];

    for (idx, slot) in h.iter_mut().enumerate() {
        let ti = ((idx as f64) - mid) / sps_f;
        if ti.abs() < 1e-12 {
            *slot = 1.0 - alpha + 4.0 * alpha / PI;
        } else if alpha > 0.0 && (ti.abs() - 1.0 / (4.0 * alpha)).abs() < 1e-12 {
            let ang = PI / (4.0 * alpha);
            *slot = (alpha / 2.0f64.sqrt())
                * ((1.0 + 2.0 / PI) * ang.sin() + (1.0 - 2.0 / PI) * ang.cos());
        } else {
            let num = (PI * ti * (1.0 - alpha)).sin()
                + 4.0 * alpha * ti * (PI * ti * (1.0 + alpha)).cos();
            let den = PI * ti * (1.0 - (4.0 * alpha * ti).powi(2));
            *slot = num / den;
        }
    }
    let norm = h.iter().map(|v| v * v).sum::<f64>().sqrt();
    for v in &mut h {
        *v /= norm;
    }
    h
}

type RrcTapCache = Mutex<HashMap<(usize, u64, usize), Arc<Vec<f64>>>>;
type RrcFftCache = Mutex<HashMap<(usize, u64, usize, usize), Arc<Vec<Complex64>>>>;
const MAX_CACHED_FFT_LEN: usize = 1 << 18; // 262,144 bins (>13 s @ 19.2 kHz); avoid pinning huge captures

fn cached_rrc_taps(sps: usize, alpha: f64, span_symbols: usize) -> Arc<Vec<f64>> {
    static CACHE: OnceLock<RrcTapCache> = OnceLock::new();
    let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (sps, alpha.to_bits(), span_symbols);
    if let Ok(guard) = map.lock() {
        if let Some(hit) = guard.get(&key) {
            return Arc::clone(hit);
        }
    }
    let taps = Arc::new(design_rrc_taps(sps, alpha, span_symbols));
    if let Ok(mut guard) = map.lock() {
        if guard.len() > 32 {
            guard.clear();
        }
        guard.insert(key, Arc::clone(&taps));
    }
    taps
}

fn cached_rrc_fft(sps: usize, alpha: f64, span_symbols: usize, n_fft: usize) -> Arc<Vec<Complex64>> {
    static CACHE: OnceLock<RrcFftCache> = OnceLock::new();
    let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (sps, alpha.to_bits(), span_symbols, n_fft);
    if let Ok(guard) = map.lock() {
        if let Some(hit) = guard.get(&key) {
            return Arc::clone(hit);
        }
    }
    let taps = cached_rrc_taps(sps, alpha, span_symbols);
    let h_c: Vec<Complex64> = taps.iter().map(|&v| Complex64::new(v, 0.0)).collect();
    let hf = Arc::new(fft_c64(&h_c, n_fft));
    if n_fft <= MAX_CACHED_FFT_LEN {
        if let Ok(mut guard) = map.lock() {
            if guard.len() > 64 {
                guard.clear();
            }
            guard.insert(key, Arc::clone(&hf));
        }
    }
    hf
}

/// Exact linear convolution (`full`) of complex signal `x` with real FIR `h`.
pub fn convolve_full_real_fir(x: &[Complex64], h: &[f64]) -> Vec<Complex64> {
    let nx = x.len();
    let nh = h.len();
    if nx == 0 || nh == 0 {
        return Vec::new();
    }
    let out_len = nx + nh - 1;
    if nh <= 64 || nx.saturating_mul(nh) < 200_000 {
        let mut out = vec![Complex64::new(0.0, 0.0); out_len];
        for (j, &hj) in h.iter().enumerate() {
            c64_real_axpy(hj, x, &mut out[j..j + nx]);
        }
        return out;
    }
    let n_fft = out_len.next_power_of_two();
    let xf = fft_c64(x, n_fft);
    let h_c: Vec<Complex64> = h.iter().map(|&v| Complex64::new(v, 0.0)).collect();
    let hf = fft_c64(&h_c, n_fft);
    let mut prod = vec![Complex64::new(0.0, 0.0); n_fft];
    mul_c64(&xf, &hf, &mut prod);
    let mut y = ifft_c64(&prod, n_fft);
    y.truncate(out_len);
    y
}

/// Upsample complex symbols by `sps` and pulse-shape with unit-energy RRC filter (`full` transients).
pub fn rrc_upsample_filter(
    symbols: &[Complex64],
    sps: usize,
    alpha: f64,
    span_symbols: usize,
) -> Vec<Complex64> {
    let h = cached_rrc_taps(sps, alpha, span_symbols);
    let scale = (sps as f64).sqrt();
    let mut up = vec![Complex64::new(0.0, 0.0); symbols.len() * sps];
    for (i, &s) in symbols.iter().enumerate() {
        up[i * sps] = s * scale;
    }
    convolve_full_real_fir(&up, &h)
}

/// Unit-energy RRC matched filter at full 19.2 kHz baseband rate (`same` centered alignment).
pub fn fast_matched_filter_bb(
    rx_bb: &[Complex64],
    sps: usize,
    alpha: f64,
    span_symbols: usize,
) -> Vec<Complex64> {
    let nx = rx_bb.len();
    if nx == 0 {
        return Vec::new();
    }
    let h = cached_rrc_taps(sps, alpha, span_symbols);
    let nh = h.len();
    let out_len = nx + nh - 1;
    let half = (nh - 1) / 2;
    let inv_sqrt_sps = 1.0 / (sps as f64).sqrt();

    let full = if nh <= 64 || nx.saturating_mul(nh) < 200_000 {
        convolve_full_real_fir(rx_bb, &h)
    } else {
        let n_fft = out_len.next_power_of_two();
        let xf = fft_c64(rx_bb, n_fft);
        let hf = cached_rrc_fft(sps, alpha, span_symbols, n_fft);
        let mut prod = vec![Complex64::new(0.0, 0.0); n_fft];
        mul_c64(&xf, &hf, &mut prod);
        let mut y = ifft_c64(&prod, n_fft);
        y.truncate(out_len);
        y
    };

    full[half..half + nx]
        .iter()
        .map(|&v| v * inv_sqrt_sps)
        .collect()
}

/// Exact rational resampler (`up / down`) via zero-insertion + FFT Kaiser LPF + decimation.
pub fn resample_exact_rational(x: &[Complex64], up: usize, down: usize) -> Vec<Complex64> {
    if up == down {
        return x.to_vec();
    }
    let n = x.len();
    let n_up = n * up;
    let mut y_up = vec![Complex64::new(0.0, 0.0); n_up];
    let up_f = up as f64;
    for (i, &v) in x.iter().enumerate() {
        y_up[i * up] = v * up_f;
    }
    let m = up.max(down);
    let cutoff = 0.45 / (m as f64);
    let n_taps = 24 * m + 1;
    let h = kaiser_lpf(cutoff, n_taps, 8.0);
    let y_filt = convolve_full_real_fir(&y_up, &h);
    let half = (n_taps - 1) / 2;
    let y_same = &y_filt[half..half + n_up];
    y_same.iter().step_by(down).copied().collect()
}

/// 16-tap Hann-windowed sinc fractional Sample-Rate Offset (SRO) resampler.
pub fn resample_fractional_sro(x: &[Complex64], rate_ratio: f64) -> Vec<Complex64> {
    if (rate_ratio - 1.0).abs() < 1e-8 || x.is_empty() {
        return x.to_vec();
    }
    let n = x.len();
    let n_out = (((n - 1) as f64) / rate_ratio).floor() as isize;
    if n_out <= 0 {
        return x.to_vec();
    }
    let n_out = n_out as usize;
    let radius = 8isize;
    let radius_f = radius as f64;
    let mut out = Vec::with_capacity(n_out);

    for k in 0..n_out {
        let t = (k as f64) * rate_ratio;
        let k0 = t.floor() as isize;
        let frac = t - (k0 as f64);
        let mut weights = [0.0f64; 16];
        let mut wsum = 0.0f64;
        for (ti, off) in (-radius + 1..=radius).enumerate() {
            let dt = frac - (off as f64);
            let w = if dt.abs() < radius_f {
                0.5 * (1.0 + (PI * dt / radius_f).cos()) * sinc_norm(dt)
            } else {
                0.0
            };
            weights[ti] = w;
            wsum += w;
        }
        let inv_w = 1.0 / wsum.max(1e-12);
        let mut acc = Complex64::new(0.0, 0.0);
        for (ti, off) in (-radius + 1..=radius).enumerate() {
            let idx = (k0 + off).clamp(0, (n - 1) as isize) as usize;
            acc += x[idx] * (weights[ti] * inv_w);
        }
        out.push(acc);
    }
    out
}

/// Upconvert complex baseband (19.2 kHz) -> real 48 kHz USB-DATA audio centered at `carrier_hz`.
pub fn baseband_to_usb_audio(x_bb: &[Complex64], carrier_hz: f64, peak_dbfs: f64) -> Vec<f64> {
    let x_48 = resample_exact_rational(x_bb, 5, 2);
    let fs_audio = AUDIO_FS_HZ as f64;
    let w = 2.0 * PI * carrier_hz / fs_audio;
    let mut audio = Vec::with_capacity(x_48.len());
    let mut peak = 0.0f64;
    for (i, &s) in x_48.iter().enumerate() {
        let ang = w * (i as f64);
        let val = s.re * ang.cos() - s.im * ang.sin();
        let a = val.abs();
        if a > peak {
            peak = a;
        }
        audio.push(val);
    }
    if peak > 1e-12 {
        let scale = 10.0f64.powf(peak_dbfs / 20.0) / peak;
        for v in &mut audio {
            *v *= scale;
        }
    }
    audio
}

/// Arbitrary-rate complex baseband FFT resampler.
pub fn resample_fft_arbitrary(x: &[Complex64], fs_in: f64, fs_out: f64) -> Vec<Complex64> {
    if (fs_in - fs_out).abs() < 1e-3 || x.is_empty() {
        return x.to_vec();
    }
    let n = x.len();
    let pad = (n / 16).clamp(64, 512);
    let n_in = n + pad;
    let n_out_pad = ((n_in as f64) * fs_out / fs_in).round() as usize;
    let n_out = ((n as f64) * fs_out / fs_in).round() as usize;

    let xf = fft_c64(x, n_in);
    let mut yf = vec![Complex64::new(0.0, 0.0); n_out_pad];
    let n_keep = n_in.min(n_out_pad);
    let n_pos = n_keep.div_ceil(2);
    let n_neg = n_keep - n_pos;
    yf[..n_pos].copy_from_slice(&xf[..n_pos]);
    if n_neg > 0 {
        yf[n_out_pad - n_neg..].copy_from_slice(&xf[n_in - n_neg..]);
    }
    let scale = (n_out_pad as f64) / (n_in as f64);
    let mut y = ifft_c64(&yf, n_out_pad);
    y.truncate(n_out);
    for v in &mut y {
        *v *= scale;
    }
    y
}

/// Downconvert real USB-DATA audio (default 48 kHz, or any `fs_audio >= 8 kHz`) -> 19.2 kHz baseband.
pub fn usb_audio_to_baseband(audio: &[f64], fs_audio: f64, carrier_hz: f64) -> Vec<Complex64> {
    let fs_bb = BASEBAND_FS_HZ as f64;
    let n = audio.len();
    if n == 0 {
        return Vec::new();
    }
    if (fs_audio - 48_000.0).abs() < 1e-3 {
        let min_n = n + 512;
        let k = (((min_n as f64) / 5.0).log2().ceil() as u32).max(8);
        let n_fft_in = 5usize * (1usize << k);
        let n_fft_out = 2usize * (1usize << k);
        let n_out = (n * 2).div_ceil(5);
        let a_f = rfft_f64(audio, n_fft_in);
        let half_out = n_fft_out / 2;
        let mut z_f = vec![Complex64::new(0.0, 0.0); n_fft_out];
        let scale = (n_fft_out as f64) / (n_fft_in as f64);
        z_f[0] = a_f[0] * scale;
        for i in 1..half_out {
            z_f[i] = a_f[i] * (2.0 * scale);
        }
        let taper_lo = (0.875 * (half_out as f64)).round() as usize;
        let taper_n = half_out.saturating_sub(taper_lo);
        if taper_n > 1 {
            for j in 0..taper_n {
                let w = 0.5 * (1.0 + (PI * (j as f64) / (taper_n as f64)).cos());
                z_f[taper_lo + j] *= w;
            }
        }
        let z_an = ifft_c64(&z_f, n_fft_out);
        return c64_freq_shift(&z_an[..n_out], carrier_hz, fs_bb);
    }

    let n_fft = (n + 512).next_power_of_two();
    let a_c: Vec<Complex64> = audio.iter().map(|&v| Complex64::new(v, 0.0)).collect();
    let mut a_f = fft_c64(&a_c, n_fft);
    for v in &mut a_f[1..n_fft / 2] {
        *v *= 2.0;
    }
    for v in &mut a_f[(n_fft / 2 + 1)..] {
        *v = Complex64::new(0.0, 0.0);
    }
    let z_an = ifft_c64(&a_f, n_fft);
    let z_bb = c64_freq_shift(&z_an[..n], carrier_hz, fs_audio);
    resample_fft_arbitrary(&z_bb, fs_audio, fs_bb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rrc_taps_have_unit_energy_and_symmetry() {
        for &(sps, alpha) in &[(8usize, 0.15), (48usize, 0.18)] {
            let h = design_rrc_taps(sps, alpha, 24);
            assert_eq!(h.len(), 24 * sps + 1);
            let e: f64 = h.iter().map(|v| v * v).sum();
            assert!((e - 1.0).abs() < 1e-12);
            for i in 0..h.len() / 2 {
                assert!((h[i] - h[h.len() - 1 - i]).abs() < 1e-12);
            }
        }
    }

    #[test]
    fn resample_fractional_sro_tracks_tone_frequency_precisely() {
        let fs = 19_200.0;
        let f_tone = 1234.0;
        let n = 4096usize;
        let x: Vec<Complex64> = (0..n)
            .map(|k| {
                let ang = 2.0 * PI * f_tone * (k as f64) / fs;
                Complex64::new(ang.cos(), ang.sin())
            })
            .collect();

        // Identity pass-through
        let same = resample_fractional_sro(&x, 1.0);
        assert_eq!(same, x);

        // +100 ppm fast RX clock compensated by rate_ratio = 1 + 1e-4 -> output tone moves to f_tone * rate_ratio
        for &ppm in &[100.0f64, -100.0f64] {
            let ratio = 1.0 + ppm * 1e-6;
            let y = resample_fractional_sro(&x, ratio);
            assert!(y.len() > n - 8);
            // Check interior samples away from 8-tap boundary against exact analytical tone
            let mut max_err = 0.0f64;
            for (k, &yk) in y.iter().enumerate().take(y.len() - 24).skip(24) {
                let ang = 2.0 * PI * f_tone * ratio * (k as f64) / fs;
                let expected = Complex64::new(ang.cos(), ang.sin());
                max_err = max_err.max((yk - expected).norm());
            }
            assert!(max_err < 2e-3, "SRO {ppm} ppm max tone error={max_err}");
        }
    }
}
