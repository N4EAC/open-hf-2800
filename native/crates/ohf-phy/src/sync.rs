//! Asynchronous self-synchronizing LFSR preamble detector, CFO estimator, and UW CFO/SRO tracker.
//!
//! Direct port of `bench/open_hf_bench/sync.py`, using `Complex32` cached FFT templates and a
//! single reused scratch buffer in the 2D delay-frequency search for low CPU / SBC budgets.

use std::collections::HashMap;
use std::f64::consts::PI;
use std::sync::{Arc, Mutex, OnceLock};

use num_complex::{Complex32, Complex64};

use crate::filters::{
    fast_matched_filter_bb, fft_c32, fft_c64, ifft_c32_in_place, ifft_c64, kaiser_lpf,
    plan_ifft_c32, rrc_upsample_filter,
};
use crate::linalg::{median_f64, thin_qr_q, uw_toeplitz_matrix};
use crate::simd::{
    c64_dot_conj_b, c64_freq_shift, mul_c32, mul_c32_inplace, norm_sqr_weighted_acc_c32,
    norm_sqr_weighted_argmax_c32,
};
use crate::tables::{lfsr_preamble_symbols, zadoff_chu_sequence};

/// Output of asynchronous preamble acquisition.
#[derive(Debug, Clone)]
pub struct SyncAcquisition {
    pub detected: bool,
    pub metric_z: f64,
    pub threshold_z: f64,
    pub cfo_hz: f64,
    pub start_sample_bb: f64,
    pub payload_start_sample_bb: f64,
    pub narrow_mode: bool,
}

/// Fine CFO and Sample-Rate Offset (SRO) measured from periodic Unique Words.
#[derive(Debug, Clone)]
pub struct TrackingEstimate {
    pub fine_cfo_hz: f64,
    pub sro_ppm: f64,
    pub uw_snr_db: f64,
    pub uw_peaks_offset_sym: Vec<f64>,
    pub uw_coherence: f64,
}

#[inline]
fn parabolic_peak_offset(y_m1: f64, y_0: f64, y_p1: f64) -> f64 {
    let denom = y_m1 - 2.0 * y_0 + y_p1;
    if denom.abs() < 1e-18 {
        return 0.0;
    }
    (0.5 * (y_m1 - y_p1) / denom).clamp(-0.5, 0.5)
}

#[inline]
fn vdot_c64(a: &[Complex64], b: &[Complex64]) -> Complex64 {
    // sum(a[i].conj() * b[i]) == sum(b[i] * a[i].conj())
    c64_dot_conj_b(b, a)
}

fn cached_preamble_2x(narrow_mode: bool) -> &'static (Vec<Complex64>, f64) {
    static WIDE: OnceLock<(Vec<Complex64>, f64)> = OnceLock::new();
    static NARROW: OnceLock<(Vec<Complex64>, f64)> = OnceLock::new();
    let lock = if narrow_mode { &NARROW } else { &WIDE };
    lock.get_or_init(|| {
        let alpha = if narrow_mode { 0.18 } else { 0.15 };
        let pre_syms = lfsr_preamble_symbols(narrow_mode);
        let pre_full = rrc_upsample_filter(&pre_syms, 2, alpha, 12);
        let trim = 24;
        let pre_2x = pre_full[trim..pre_full.len() - trim].to_vec();
        let e_pre: f64 = pre_2x.iter().map(|v| v.norm_sqr()).sum();
        (pre_2x, e_pre)
    })
}

type DecimLpfKey = (i64, usize, i32, usize);
type DecimLpfVal = (Arc<Vec<Complex32>>, f64);
type DecimLpfCache = Mutex<HashMap<DecimLpfKey, DecimLpfVal>>;
type PreambleFftCache = Mutex<HashMap<(bool, usize), Arc<Vec<Complex32>>>>;
type SegFftCacheVal = (Arc<Vec<Vec<Complex32>>>, Arc<Vec<f64>>);
type SegFftCache = Mutex<HashMap<(bool, usize, usize), SegFftCacheVal>>;
const MAX_CACHED_SYNC_FFT_LEN: usize = 1 << 18;

fn cached_decim_lpf_fft(
    cutoff_key: i64,
    n_taps: usize,
    beta_key: i32,
    n_fft_in: usize,
) -> DecimLpfVal {
    static CACHE: OnceLock<DecimLpfCache> = OnceLock::new();
    let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (cutoff_key, n_taps, beta_key, n_fft_in);
    if let Ok(guard) = map.lock() {
        if let Some((h, enbw)) = guard.get(&key) {
            return (Arc::clone(h), *enbw);
        }
    }
    let cutoff = (cutoff_key as f64) * 1e-6;
    let beta = (beta_key as f64) * 0.1;
    let h_lp = kaiser_lpf(cutoff, n_taps, beta);
    let sum_h: f64 = h_lp.iter().sum();
    let sum_h2: f64 = h_lp.iter().map(|v| v * v).sum();
    let enbw_ratio = sum_h2 / (sum_h * sum_h).max(1e-18);
    let h_c: Vec<Complex64> = h_lp.iter().map(|&v| Complex64::new(v, 0.0)).collect();
    let h_fft_64 = fft_c64(&h_c, n_fft_in);
    let h_fft_32 = Arc::new(
        h_fft_64
            .iter()
            .map(|v| Complex32::new(v.re as f32, v.im as f32))
            .collect::<Vec<_>>(),
    );
    if n_fft_in <= MAX_CACHED_SYNC_FFT_LEN {
        if let Ok(mut guard) = map.lock() {
            if guard.len() > 48 {
                guard.clear();
            }
            guard.insert(key, (Arc::clone(&h_fft_32), enbw_ratio));
        }
    }
    (h_fft_32, enbw_ratio)
}

fn cached_preamble_fft_doubled_c32(narrow_mode: bool, n_fft: usize) -> Arc<Vec<Complex32>> {
    static CACHE: OnceLock<PreambleFftCache> = OnceLock::new();
    let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (narrow_mode, n_fft);
    if let Ok(guard) = map.lock() {
        if let Some(hit) = guard.get(&key) {
            return Arc::clone(hit);
        }
    }
    let (pre_2x, _) = cached_preamble_2x(narrow_mode);
    let pf = fft_c64(pre_2x, n_fft);
    let mut doubled = Vec::with_capacity(2 * n_fft);
    for v in &pf {
        doubled.push(Complex32::new(v.re as f32, (-v.im) as f32));
    }
    let first_half = doubled.clone();
    doubled.extend_from_slice(&first_half);
    let arc = Arc::new(doubled);
    if n_fft <= MAX_CACHED_SYNC_FFT_LEN {
        if let Ok(mut guard) = map.lock() {
            if guard.len() > 32 {
                guard.clear();
            }
            guard.insert(key, Arc::clone(&arc));
        }
    }
    arc
}

fn cached_seg_ffts_c32(narrow_mode: bool, n_fft: usize, n_segs: usize) -> SegFftCacheVal {
    static CACHE: OnceLock<SegFftCache> = OnceLock::new();
    let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = (narrow_mode, n_fft, n_segs);
    if let Ok(guard) = map.lock() {
        if let Some((segs, e)) = guard.get(&key) {
            return (Arc::clone(segs), Arc::clone(e));
        }
    }
    let (pre_2x, _) = cached_preamble_2x(narrow_mode);
    let seg_len = pre_2x.len() / n_segs;
    let mut segs_doubled = Vec::with_capacity(n_segs);
    let mut segs_e = Vec::with_capacity(n_segs);
    for s in 0..n_segs {
        let seg = &pre_2x[s * seg_len..(s + 1) * seg_len];
        let sf = fft_c64(seg, n_fft);
        let mut doubled = Vec::with_capacity(2 * n_fft);
        for v in &sf {
            doubled.push(Complex32::new(v.re as f32, (-v.im) as f32));
        }
        let first_half = doubled.clone();
        doubled.extend_from_slice(&first_half);
        let e: f64 = seg.iter().map(|v| v.norm_sqr()).sum::<f64>().max(1e-18);
        segs_doubled.push(doubled);
        segs_e.push(e);
    }
    let segs_arc = Arc::new(segs_doubled);
    let e_arc = Arc::new(segs_e);
    if n_fft <= MAX_CACHED_SYNC_FFT_LEN {
        if let Ok(mut guard) = map.lock() {
            if guard.len() > 32 {
                guard.clear();
            }
            guard.insert(key, (Arc::clone(&segs_arc), Arc::clone(&e_arc)));
        }
    }
    (segs_arc, e_arc)
}

/// Asynchronous 2D delay-frequency matched-filter acquisition of the LFSR preamble.
pub fn acquire_preamble(
    rx_bb: &[Complex64],
    fs_hz: f64,
    narrow_mode: bool,
    max_cfo_hz: f64,
    threshold_z: f64,
) -> SyncAcquisition {
    let baud = if narrow_mode { 400.0 } else { 2400.0 };
    let alpha = if narrow_mode { 0.18 } else { 0.15 };
    let sps = (fs_hz / baud).round() as usize;
    let pre_syms = lfsr_preamble_symbols(narrow_mode);
    let n_pre = pre_syms.len();

    let decim = sps / 2;
    let fs_2x = fs_hz / (decim as f64);
    let (pre_2x, e_pre) = cached_preamble_2x(narrow_mode);
    let l_2x = pre_2x.len();

    let n_in = rx_bb.len();
    let n_2x = n_in / decim;
    if n_2x < l_2x + 4 {
        return SyncAcquisition {
            detected: false,
            metric_z: 0.0,
            threshold_z,
            cfo_hz: 0.0,
            start_sample_bb: 0.0,
            payload_start_sample_bb: 0.0,
            narrow_mode,
        };
    }

    let bw_keep = if narrow_mode {
        (0.41 * fs_2x).min(0.55 * baud + max_cfo_hz)
    } else {
        (0.45 * fs_2x).min(0.60 * baud + max_cfo_hz + 150.0)
    };
    let n_taps_lp = if narrow_mode { 513 } else { 65 };
    let beta_key = if narrow_mode { 90 } else { 80 };
    let out_len = n_in + n_taps_lp - 1;
    let n_fft_in = out_len.next_power_of_two();
    let cutoff_key = ((bw_keep / fs_hz) * 1e6).round() as i64;
    let (h_lp_fft, enbw_ratio) = cached_decim_lpf_fft(cutoff_key, n_taps_lp, beta_key, n_fft_in);

    let sig_c32: Vec<Complex32> = rx_bb
        .iter()
        .map(|v| Complex32::new(v.re as f32, v.im as f32))
        .collect();
    let mut sig_lp = fft_c32(&sig_c32, n_fft_in);
    mul_c32_inplace(&mut sig_lp, &h_lp_fft);
    ifft_c32_in_place(&mut sig_lp);

    let half_lp = (n_taps_lp - 1) / 2;
    let mut rx_2x = Vec::with_capacity(n_2x);
    for i in 0..n_2x {
        let v = sig_lp[half_lp + i * decim];
        rx_2x.push(Complex64::new(v.re as f64, v.im as f64));
    }

    let mut csum = Vec::with_capacity(n_2x + 1);
    csum.push(0.0f64);
    let mut sum_pwr_2x = 0.0f64;
    for v in &rx_2x {
        sum_pwr_2x += v.norm_sqr();
        csum.push(sum_pwr_2x);
    }
    let valid_len = n_2x - l_2x + 1;
    let mean_pwr_2x = sum_pwr_2x / (n_2x as f64);
    let in_pwr = rx_bb.iter().map(|v| v.norm_sqr()).sum::<f64>() / (n_in as f64);
    let e_floor = 1e-12f64
        .max(1e-6 * mean_pwr_2x * (l_2x as f64))
        .max(1e-4 * in_pwr * (l_2x as f64));

    let enbw_hz = fs_hz * enbw_ratio;
    let norm_factor = (enbw_hz / fs_2x) * (l_2x as f64) / e_pre.max(1e-18);
    let inv_win_energy: Vec<f32> = (0..valid_len)
        .map(|i| {
            let we = (csum[i + l_2x] - csum[i]).max(e_floor);
            (norm_factor / we) as f32
        })
        .collect();

    let n_fft = (n_2x + l_2x).next_power_of_two();
    let df_fft = fs_2x / (n_fft as f64);
    let t_pre = (n_pre as f64) / baud;
    let mut step_hz = df_fft.max((0.35 / t_pre).min(3.5));
    let step_bins = (step_hz / df_fft).round().max(1.0) as isize;
    let max_bins = (max_cfo_hz / df_fft).ceil() as isize;

    let rx_2x_c32: Vec<Complex32> = rx_2x
        .iter()
        .map(|v| Complex32::new(v.re as f32, v.im as f32))
        .collect();
    let rx_f_c32 = fft_c32(&rx_2x_c32, n_fft);
    let pre_doubled = cached_preamble_fft_doubled_c32(narrow_mode, n_fft);

    let ifft_plan = plan_ifft_c32(n_fft);
    let mut fft_scratch = vec![Complex32::new(0.0, 0.0); ifft_plan.get_inplace_scratch_len()];
    let inv_n_fft2 = 1.0f32 / ((n_fft as f32) * (n_fft as f32));

    let mut scratch = vec![Complex32::new(0.0, 0.0); n_fft];
    let mut best_z = -1.0f64;
    let mut best_idx_2x = 0usize;
    let mut best_cfo_coarse = 0.0f64;

    let mut b_sh = -max_bins;
    while b_sh <= max_bins {
        let start = ((n_fft as isize) - b_sh.rem_euclid(n_fft as isize)) as usize % n_fft;
        let pre_view = &pre_doubled[start..start + n_fft];
        mul_c32(pre_view, &rx_f_c32, &mut scratch);
        ifft_plan.process_with_scratch(&mut scratch, &mut fft_scratch);
        let (row_max, row_idx) =
            norm_sqr_weighted_argmax_c32(&scratch[..valid_len], &inv_win_energy, inv_n_fft2);
        let z = row_max as f64;
        if z > best_z {
            best_z = z;
            best_idx_2x = row_idx;
            best_cfo_coarse = (b_sh as f64) * df_fft;
        }
        b_sh += step_bins;
    }

    let mut use_segmented = false;
    let n_segs = 4usize;
    let seg_len = l_2x / n_segs;
    let seg_threshold_z = threshold_z + 20.5;

    if best_z < threshold_z && narrow_mode && seg_len >= 16 {
        let t_seg = ((seg_len as f64) / 2.0) / baud;
        let step_hz_s = df_fft.max((0.35 / t_seg).min(3.5));
        let step_bins_s = (step_hz_s / df_fft).round().max(1.0) as isize;
        let (segs_doubled, seg_e) = cached_seg_ffts_c32(narrow_mode, n_fft, n_segs);
        let norm_s = (enbw_hz / fs_2x) * (seg_len as f64);
        let inv_seg_e: Vec<Vec<f32>> = (0..n_segs)
            .map(|s| {
                let fl = e_floor / (n_segs as f64);
                (0..valid_len)
                    .map(|col| {
                        let e_w = (csum[(s + 1) * seg_len + col] - csum[s * seg_len + col]).max(fl);
                        ((norm_s / (e_w * seg_e[s])) as f32) * inv_n_fft2
                    })
                    .collect()
            })
            .collect();

        let mut z_sum = vec![0.0f32; valid_len];
        let mut best_zs = -1.0f64;
        let mut best_idx_s = 0usize;
        let mut best_cfo_s = 0.0f64;

        let mut b_sh_s = -max_bins;
        while b_sh_s <= max_bins {
            z_sum.fill(0.0);
            let start = ((n_fft as isize) - b_sh_s.rem_euclid(n_fft as isize)) as usize % n_fft;
            for s in 0..n_segs {
                let view = &segs_doubled[s][start..start + n_fft];
                mul_c32(view, &rx_f_c32, &mut scratch);
                ifft_plan.process_with_scratch(&mut scratch, &mut fft_scratch);
                let off = s * seg_len;
                norm_sqr_weighted_acc_c32(
                    &scratch[off..off + valid_len],
                    &inv_seg_e[s],
                    &mut z_sum,
                );
            }
            for (col, &z_f32) in z_sum.iter().enumerate().take(valid_len) {
                let z = z_f32 as f64;
                if z > best_zs {
                    best_zs = z;
                    best_idx_s = col;
                    best_cfo_s = (b_sh_s as f64) * df_fft;
                }
            }
            b_sh_s += step_bins_s;
        }

        if best_zs >= seg_threshold_z {
            best_z = best_zs;
            best_idx_2x = best_idx_s;
            best_cfo_coarse = best_cfo_s;
            step_hz = step_hz_s;
            use_segmented = true;
        }
    }

    if !use_segmented && best_z < threshold_z {
        let start_bb = (best_idx_2x * decim) as f64;
        return SyncAcquisition {
            detected: false,
            metric_z: best_z,
            threshold_z,
            cfo_hz: best_cfo_coarse,
            start_sample_bb: start_bb,
            payload_start_sample_bb: start_bb + (n_pre * sps) as f64,
            narrow_mode,
        };
    }

    // --- Stage 2: Fine CFO refinement around best_cfo_coarse (+- 1.5 * step_hz in 17 steps) ---
    let seg_2x = &rx_2x[best_idx_2x..best_idx_2x + l_2x];
    let n_fine = 17usize;
    let f_lo = best_cfo_coarse - 1.5 * step_hz;
    let df_fine = (3.0 * step_hz) / ((n_fine - 1) as f64);
    let mut fine_scores = [0.0f64; 17];
    let mut derot = vec![Complex64::new(0.0, 0.0); l_2x];
    for (idx_f, score_slot) in fine_scores.iter_mut().enumerate().take(n_fine) {
        let f_cand = f_lo + (idx_f as f64) * df_fine;
        let w = -2.0 * PI * f_cand / fs_2x;
        for i in 0..l_2x {
            let ang = w * (i as f64);
            derot[i] = seg_2x[i] * Complex64::new(ang.cos(), ang.sin());
        }
        *score_slot = if use_segmented {
            let mut acc = 0.0f64;
            for s in 0..n_segs {
                let c = vdot_c64(
                    &pre_2x[s * seg_len..(s + 1) * seg_len],
                    &derot[s * seg_len..(s + 1) * seg_len],
                );
                acc += c.norm_sqr();
            }
            acc
        } else {
            vdot_c64(pre_2x, &derot).norm_sqr()
        };
    }
    let mut f_best_i = 0usize;
    for i in 1..n_fine {
        if fine_scores[i] > fine_scores[f_best_i] {
            f_best_i = i;
        }
    }
    let mut cfo_refined = f_lo + (f_best_i as f64) * df_fine;
    if f_best_i > 0 && f_best_i + 1 < n_fine {
        cfo_refined += parabolic_peak_offset(
            fine_scores[f_best_i - 1],
            fine_scores[f_best_i],
            fine_scores[f_best_i + 1],
        ) * df_fine;
    }

    // --- Stage 3: Full-rate (19.2 kHz) fractional sample timing & earliest multipath lock ---
    let coarse_samp = best_idx_2x * decim;
    let search_rad = 24usize.max(14 * sps);
    let win_lo = coarse_samp.saturating_sub(search_rad);
    let win_hi = n_in.min(coarse_samp + (n_pre + 16) * sps + search_rad);
    let local_bb = &rx_bb[win_lo..win_hi];
    let local_derot = c64_freq_shift(local_bb, cfo_refined, fs_hz);

    let mf_loc = fast_matched_filter_bb(&local_derot, sps, alpha, 24);
    let start_exact = if mf_loc.len() <= (n_pre - 1) * sps + 4 {
        coarse_samp as f64
    } else {
        let n_valid_loc = mf_loc.len() - (n_pre - 1) * sps;
        let mag2: Vec<f64> = if use_segmented {
            let seg_syms = n_pre / n_segs;
            let tmpl_len = (seg_syms - 1) * sps + 1;
            let n_fft_loc = (mf_loc.len() + tmpl_len).next_power_of_two();
            let mf_f = fft_c64(&mf_loc, n_fft_loc);
            let mut acc = vec![0.0f64; n_valid_loc];
            for s in 0..n_segs {
                let mut tmpl = vec![Complex64::new(0.0, 0.0); tmpl_len];
                for j in 0..seg_syms {
                    tmpl[j * sps] = pre_syms[s * seg_syms + j];
                }
                let tf = fft_c64(&tmpl, n_fft_loc);
                let prod: Vec<Complex64> =
                    mf_f.iter().zip(tf.iter()).map(|(&a, &b)| a * b.conj()).collect();
                let c_s = ifft_c64(&prod, n_fft_loc);
                let off = s * seg_syms * sps;
                for i in 0..n_valid_loc {
                    acc[i] += c_s[off + i].norm_sqr();
                }
            }
            acc
        } else {
            let tmpl_len = (n_pre - 1) * sps + 1;
            let mut tmpl = vec![Complex64::new(0.0, 0.0); tmpl_len];
            for j in 0..n_pre {
                tmpl[j * sps] = pre_syms[j];
            }
            let n_fft_loc = (mf_loc.len() + tmpl_len).next_power_of_two();
            let mf_f = fft_c64(&mf_loc, n_fft_loc);
            let tf = fft_c64(&tmpl, n_fft_loc);
            let prod: Vec<Complex64> =
                mf_f.iter().zip(tf.iter()).map(|(&a, &b)| a * b.conj()).collect();
            let c_loc = ifft_c64(&prod, n_fft_loc);
            c_loc[..n_valid_loc].iter().map(|v| v.norm_sqr()).collect()
        };

        let mut pk_max = 0usize;
        for i in 1..n_valid_loc {
            if mag2[i] > mag2[pk_max] {
                pk_max = i;
            }
        }
        let val_max = mag2[pk_max];
        let earl_rad = (if narrow_mode { 4 } else { 12 }) * sps;
        let earl_lo = pk_max.saturating_sub(earl_rad).max(1);
        let mut chosen = pk_max;
        for idx_c in earl_lo..=pk_max {
            let next_i = (idx_c + 1).min(n_valid_loc - 1);
            if mag2[idx_c] >= 0.22 * val_max
                && mag2[idx_c] >= mag2[idx_c - 1]
                && mag2[idx_c] >= mag2[next_i]
            {
                chosen = idx_c;
                break;
            }
        }
        let frac_off = if chosen > 0 && chosen + 1 < n_valid_loc {
            parabolic_peak_offset(
                mag2[chosen - 1].sqrt(),
                mag2[chosen].sqrt(),
                mag2[chosen + 1].sqrt(),
            )
        } else {
            0.0
        };
        ((win_lo + chosen) as f64) + frac_off
    };

    SyncAcquisition {
        detected: true,
        metric_z: best_z,
        threshold_z,
        cfo_hz: cfo_refined,
        start_sample_bb: start_exact,
        payload_start_sample_bb: start_exact + (n_pre * sps) as f64,
        narrow_mode,
    }
}

#[allow(clippy::too_many_arguments)]
fn uw_fit_residual(
    mf_bb: &[Complex64],
    start_sample: f64,
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    sps: usize,
    l_pre: usize,
    l_post: usize,
    zc_root: usize,
) -> f64 {
    let (u, n_obs, n_taps, n_start) = uw_toeplitz_matrix(n_uw, l_pre, l_post, zc_root);
    let q = thin_qr_q(&u, n_obs, n_taps);
    let n_block = n_data + n_uw;
    let max_idx = (mf_bb.len().saturating_sub(1)) as isize;
    let start_i = start_sample.round() as isize;

    let mut total_y2 = 0.0f64;
    let mut total_proj2 = 0.0f64;
    let mut y = vec![Complex64::new(0.0, 0.0); n_obs];

    for k in 0..=n_blocks {
        let base = start_i + ((k * n_block + n_start) * sps) as isize;
        for (i, y_slot) in y.iter_mut().enumerate().take(n_obs) {
            let idx = (base + (i * sps) as isize).clamp(0, max_idx) as usize;
            let sample = mf_bb[idx];
            *y_slot = sample;
            total_y2 += sample.norm_sqr();
        }
        for col in 0..n_taps {
            let mut dot = Complex64::new(0.0, 0.0);
            for row in 0..n_obs {
                dot += y[row] * q[row * n_taps + col].conj();
            }
            total_proj2 += dot.norm_sqr();
        }
    }
    total_y2 - total_proj2
}

/// Measure averaged UW multipath delay profile across all UWs and re-center onto earliest path.
#[allow(clippy::too_many_arguments)]
pub fn refine_earliest_path_from_uws(
    mf_bb: &[Complex64],
    payload_start_sample: f64,
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    sps: usize,
    l_pre: usize,
    l_post: usize,
    zc_root: usize,
) -> f64 {
    let n_block = n_data + n_uw;
    let n_uws = n_blocks + 1;
    if n_uws < 2 || mf_bb.is_empty() {
        return payload_start_sample;
    }
    let uw = zadoff_chu_sequence(n_uw, zc_root);
    let max_shift_sym = l_post.clamp(3, 12) as isize;
    let shifts: Vec<isize> = (-max_shift_sym..=2).collect();
    let mut pdp = vec![0.0f64; shifts.len()];

    for (i_s, &sh_sym) in shifts.iter().enumerate() {
        let mut acc = 0.0f64;
        let mut count = 0usize;
        for k in 0..n_uws {
            let base = (payload_start_sample + (((k * n_block) as isize + sh_sym) as f64) * (sps as f64))
                .round() as isize;
            let last = base + ((n_uw - 1) * sps) as isize;
            if base < 0 || last >= mf_bb.len() as isize {
                continue;
            }
            let mut c = Complex64::new(0.0, 0.0);
            for j in 0..n_uw {
                c += uw[j].conj() * mf_bb[(base as usize) + j * sps];
            }
            acc += c.norm_sqr();
            count += 1;
        }
        pdp[i_s] = acc / (count.max(1) as f64);
    }

    let pk_val = pdp.iter().copied().fold(0.0f64, f64::max);
    if pk_val <= 1e-12 {
        return payload_start_sample;
    }
    let floor_val = median_f64(&pdp);
    let thresh = (0.15 * pk_val).max(6.0 * floor_val);
    let mut chosen_sym = 0isize;
    for (i_s, &sh_sym) in shifts.iter().enumerate() {
        if pdp[i_s] >= thresh {
            let left_ok = i_s == 0 || pdp[i_s] >= pdp[i_s - 1];
            let right_ok = i_s + 1 == shifts.len() || pdp[i_s] >= pdp[i_s + 1];
            if left_ok && right_ok {
                chosen_sym = sh_sym;
                break;
            }
        }
    }

    if chosen_sym < -((l_pre as isize) - 1) || chosen_sym > 1 {
        let shifted = payload_start_sample + (chosen_sym * (sps as isize)) as f64;
        let r_new = uw_fit_residual(mf_bb, shifted, n_blocks, n_data, n_uw, sps, l_pre, l_post, zc_root);
        let r_old = uw_fit_residual(
            mf_bb,
            payload_start_sample,
            n_blocks,
            n_data,
            n_uw,
            sps,
            l_pre,
            l_post,
            zc_root,
        );
        if r_new < r_old {
            return shifted;
        }
    }
    payload_start_sample
}

/// Measure residual fine CFO (<0.05 Hz) and Sample-Rate Offset (SRO in ppm) across periodic UWs.
#[allow(clippy::too_many_arguments)]
pub fn track_fine_cfo_and_sro_from_uws(
    rx_bb_derot: &[Complex64],
    payload_start_sample: f64,
    n_total_blocks: usize,
    n_data: usize,
    n_uw: usize,
    baud: f64,
    alpha: f64,
    fs_hz: f64,
    zc_root: usize,
) -> TrackingEstimate {
    let sps = (fs_hz / baud).round() as usize;
    let n_block = n_data + n_uw;
    let uw = zadoff_chu_sequence(n_uw, zc_root);
    let mf = fast_matched_filter_bb(rx_bb_derot, sps, alpha, 24);

    let n_uws = n_total_blocks + 1;
    let search_half = (1.5 * (sps as f64)).round().max(6.0) as isize;
    let n_sh = (2 * search_half + 1) as usize;
    let mut uw_peaks_samp = vec![0.0f64; n_uws];
    let mut uw_corrs = vec![Complex64::new(0.0, 0.0); n_uws];
    let mut uw_weights = vec![1e-12f64; n_uws];
    let mut mags = vec![0.0f64; n_sh];

    for k in 0..n_uws {
        let nom_f = payload_start_sample + ((k * n_block * sps) as f64);
        let nom = nom_f.round() as isize;
        let mut best_m2 = -1.0f64;
        let mut best_c = Complex64::new(0.0, 0.0);
        let mut best_sh_i = 0usize;
        mags.fill(0.0);

        for (i_s, mag_slot) in mags.iter_mut().enumerate().take(n_sh) {
            let sh = -search_half + (i_s as isize);
            let base = nom + sh;
            let last = base + ((n_uw - 1) * sps) as isize;
            if base < 0 || last >= mf.len() as isize {
                continue;
            }
            let mut c = Complex64::new(0.0, 0.0);
            for j in 0..n_uw {
                c += uw[j].conj() * mf[(base as usize) + j * sps];
            }
            let m2 = c.norm_sqr();
            *mag_slot = m2.sqrt();
            if m2 > best_m2 {
                best_m2 = m2;
                best_c = c;
                best_sh_i = i_s;
            }
        }

        let frac = if best_sh_i > 0 && best_sh_i + 1 < n_sh {
            parabolic_peak_offset(mags[best_sh_i - 1], mags[best_sh_i], mags[best_sh_i + 1])
        } else {
            0.0
        };
        let best_sh = -search_half + (best_sh_i as isize);
        uw_peaks_samp[k] = ((nom + best_sh) as f64) + frac - nom_f;
        uw_corrs[k] = best_c;
        uw_weights[k] = best_m2.max(1e-12);
    }

    let mut mean_adj = Complex64::new(0.0, 0.0);
    let mut adj_den = 0.0f64;
    for k in 0..(n_uws.saturating_sub(1)) {
        mean_adj += uw_corrs[k].conj() * uw_corrs[k + 1];
        adj_den += uw_corrs[k].norm() * uw_corrs[k + 1].norm();
    }
    let uw_coherence = (mean_adj.norm() / adj_den.max(1e-12)).clamp(0.0, 1.0);
    let dt_block = (n_block as f64) / baud;
    let fine_cfo_hz = mean_adj.im.atan2(mean_adj.re) / (2.0 * PI * dt_block);

    let sro_ppm = if n_uws >= 3 {
        let w_sum: f64 = uw_weights.iter().sum::<f64>().max(1e-18);
        let w: Vec<f64> = uw_weights.iter().map(|&v| v / w_sum).collect();
        let k_bar: f64 = (0..n_uws).map(|k| w[k] * (k as f64)).sum();
        let y_bar: f64 = (0..n_uws).map(|k| w[k] * uw_peaks_samp[k]).sum();
        let mut num = 0.0f64;
        let mut den = 0.0f64;
        for k in 0..n_uws {
            let dk = (k as f64) - k_bar;
            num += w[k] * dk * (uw_peaks_samp[k] - y_bar);
            den += w[k] * dk * dk;
        }
        let slope = num / den.max(1e-12);
        ((slope / ((n_block * sps) as f64)) * 1e6).clamp(-250.0, 250.0)
    } else {
        0.0
    };

    let mean_w = uw_weights.iter().sum::<f64>() / (n_uws.max(1) as f64);
    let sig_pwr = mean_w / ((n_uw * n_uw) as f64);
    let tot_pwr = if mf.is_empty() {
        1e-12
    } else {
        (mf.iter().map(|v| v.norm_sqr()).sum::<f64>() / (mf.len() as f64)).max(1e-12)
    };
    let snr_lin = (sig_pwr / (tot_pwr - sig_pwr).max(1e-6)).max(1e-3);
    let uw_snr_db = 10.0 * snr_lin.log10();

    TrackingEstimate {
        fine_cfo_hz,
        sro_ppm,
        uw_snr_db,
        uw_peaks_offset_sym: uw_peaks_samp.iter().map(|&v| v / (sps as f64)).collect(),
        uw_coherence,
    }
}
