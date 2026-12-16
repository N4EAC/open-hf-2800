//! Blind UW LMMSE CIR estimation, adaptive TV-MMSE / FFT Turbo-FDE equalizer & channel metrics.
//!
//! Direct port of `BenchModem._estimate_uw_cirs`, `_build_tv_mmse_blocks`, `equalize_blocks_to_llrs`,
//! `_equalize_and_decode_blocks`, and `measure_uw_channel_metrics` in `bench/open_hf_bench/modem.py`.

use std::f64::consts::PI;

use num_complex::Complex64;

/// Number of quantized in-band frequency bins exported in `HarqRxResult::ch_h_profile_db`.
pub const H_PROFILE_BINS: usize = 16;

/// Summarize `n_blocks x n_block` FFT channel responses `H(f)` into `bins` fftshifted in-band
/// power bins in dB normalized so the median bin is `0.0 dB`.
pub fn summarize_h_profile_db(
    h_blocks: &[Complex64],
    n_blocks: usize,
    n_block: usize,
    bins: usize,
) -> Vec<f32> {
    if n_blocks == 0 || n_block == 0 || bins == 0 || h_blocks.len() < n_blocks * n_block {
        return Vec::new();
    }
    let mut pwr = vec![0.0f64; n_block];
    let inv_k = 1.0 / (n_blocks as f64);
    for k in 0..n_blocks {
        let row = &h_blocks[k * n_block..(k + 1) * n_block];
        for f in 0..n_block {
            pwr[f] += row[f].norm_sqr() * inv_k;
        }
    }
    // fftshift so bins run monotonically from -baud/2 to +baud/2
    let half = n_block / 2;
    let mut shifted = Vec::with_capacity(n_block);
    shifted.extend_from_slice(&pwr[half..n_block]);
    shifted.extend_from_slice(&pwr[0..half]);

    let out_bins = bins.min(n_block);
    let mut db_vals = Vec::with_capacity(out_bins);
    for b in 0..out_bins {
        let lo = (b * n_block) / out_bins;
        let hi = (((b + 1) * n_block) / out_bins).max(lo + 1).min(n_block);
        let mean_p = shifted[lo..hi].iter().sum::<f64>() / ((hi - lo) as f64);
        db_vals.push(10.0 * mean_p.max(1e-12).log10());
    }
    let med = median_f64(&db_vals);
    db_vals
        .into_iter()
        .map(|v| (((v - med) * 10.0).round() / 10.0) as f32)
        .collect()
}

/// Estimate ITU-R F.1487 Gaussian Doppler spread `f_d = 2 * sigma_f` (Hz) from adjacent-UW
/// temporal coherence `coh` measured across `block_dur_sec` seconds.
pub fn doppler_hz_from_coherence(coh: f64, block_dur_sec: f64) -> f64 {
    if !coh.is_finite() || !block_dur_sec.is_finite() || block_dur_sec <= 0.0 || coh >= 0.9999 {
        return 0.0;
    }
    let c = coh.clamp(1e-4, 0.9999);
    ((-2.0 * c.ln()).max(0.0).sqrt()) / (PI * block_dur_sec)
}

use crate::constellations::{demap_hard, demap_llr_max_log, get_constellation, map_bits, soft_symbols_from_llrs};
use crate::filters::{fft_c64, ifft_c64};
use crate::ldpc::get_ldpc_code;
use crate::linalg::{
    invert_hpd, mat_conj_t, matmul, matvec, median_f64, solve_hpd_multi, uw_toeplitz_matrix,
};
use crate::tables::{closed_form_interleaver, zadoff_chu_sequence, CodeRate, ConstellationId, ZC_ROOT};

pub struct UwCirEstimate {
    /// Flat `(n_blocks + 1) x n_taps` CIR tap estimates at each UW.
    pub h_uws: Vec<Complex64>,
    pub n_taps: usize,
    /// Flat `n_blocks x n_block` frequency-domain channel estimates `H(f)`.
    pub h_blocks: Vec<Complex64>,
    pub est_noise_var: f64,
    pub est_snr_db: f64,
    pub coh: f64,
    pub n_start: usize,
    pub n_obs: usize,
}

/// Compute `(rms_delay_spread_ms, doppler_coherence)` from UW CIR taps.
#[allow(clippy::too_many_arguments)]
pub fn measure_uw_channel_metrics(
    rx_syms: &[Complex64],
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
    baud: f64,
) -> (f64, f64) {
    let n_block = n_data + n_uw;
    if n_blocks < 1 || rx_syms.len() < n_uw + n_blocks * n_block {
        return (0.0, 0.0);
    }
    let (u, n_obs, n_taps, n_start) = uw_toeplitz_matrix(n_uw, l_pre, l_post, ZC_ROOT);
    let uh = mat_conj_t(&u, n_obs, n_taps);
    let mut gram = matmul(&uh, &u, n_taps, n_obs, n_taps);
    for i in 0..n_taps {
        gram[i * n_taps + i].re += 1e-4;
    }
    let pinv_ls = solve_hpd_multi(&gram, n_taps, &uh, n_obs);

    let mut h_arr = vec![Complex64::new(0.0, 0.0); (n_blocks + 1) * n_taps];
    let mut resid_pwrs = Vec::with_capacity(n_blocks + 1);
    let dof = n_obs.saturating_sub(n_taps).max(1) as f64;
    for k in 0..=n_blocks {
        let off = k * n_block + n_start;
        let y_obs = &rx_syms[off..off + n_obs];
        let hk = matvec(&pinv_ls, y_obs, n_taps, n_obs);
        let pred = matvec(&u, &hk, n_obs, n_taps);
        let mut res2 = 0.0f64;
        for i in 0..n_obs {
            res2 += (y_obs[i] - pred[i]).norm_sqr();
        }
        resid_pwrs.push(res2 / dof);
        h_arr[k * n_taps..(k + 1) * n_taps].copy_from_slice(&hk);
    }

    let est_noise_var = median_f64(&resid_pwrs).max(1e-8);

    let mut pdp = vec![0.0f64; n_taps];
    for k in 0..=n_blocks {
        for t in 0..n_taps {
            pdp[t] += h_arr[k * n_taps + t].norm_sqr();
        }
    }
    let inv_k = 1.0 / ((n_blocks + 1) as f64);
    let mut p_max = 0.0f64;
    let mut argmax_t = 0usize;
    for (t, v) in pdp.iter_mut().enumerate() {
        *v *= inv_k;
        if *v > p_max {
            p_max = *v;
            argmax_t = t;
        }
    }
    let thresh = (0.05 * p_max).max(3.0 * est_noise_var / (n_obs.max(1) as f64));
    let mut active = vec![false; n_taps];
    let mut any_active = false;
    for t in 0..n_taps {
        if pdp[t] >= thresh {
            active[t] = true;
            any_active = true;
        }
    }
    if !any_active && n_taps > 0 {
        active[argmax_t] = true;
    }

    // Active-tap LS-noise-debiased adjacent-UW temporal coherence:
    //   E[h_k^H h_{k+1}] is unbiased by independent UW thermal noise, whereas
    //   E[||h_k||^2] = P_sig + sigma_w^2 * sum_{t in active} ||pinv_ls[t, :]||^2.
    let coh = if n_blocks >= 2 {
        let mut num_c = Complex64::new(0.0, 0.0);
        let mut p_tot_sum = 0.0f64;
        for k in 0..n_blocks {
            for t in 0..n_taps {
                if !active[t] {
                    continue;
                }
                let a = h_arr[k * n_taps + t];
                let b = h_arr[(k + 1) * n_taps + t];
                num_c += a.conj() * b;
                p_tot_sum += 0.5 * (a.norm_sqr() + b.norm_sqr());
            }
        }
        let inv_nb = 1.0 / (n_blocks as f64);
        let num_mean = num_c.norm() * inv_nb;
        let p_tot = p_tot_sum * inv_nb;
        let mut tr_active = 0.0f64;
        for (t, &is_act) in active.iter().enumerate() {
            if !is_act {
                continue;
            }
            for j in 0..n_obs {
                tr_active += pinv_ls[t * n_obs + j].norm_sqr();
            }
        }
        let den_deb = (p_tot - est_noise_var * tr_active)
            .max(0.15 * p_tot)
            .max(1e-12);
        (num_mean / den_deb).clamp(0.0, 1.0)
    } else {
        1.0
    };

    let mut p_sum = 0.0f64;
    let mut tau_mean_num = 0.0f64;
    for (t, &p_val) in pdp.iter().enumerate().take(n_taps) {
        if p_val >= thresh {
            let lag_ms = (((t as isize) - (l_pre as isize)) as f64 / baud) * 1000.0;
            p_sum += p_val;
            tau_mean_num += p_val * lag_ms;
        }
    }
    if p_sum <= 1e-12 {
        return (0.0, coh);
    }
    let tau_mean = tau_mean_num / p_sum;
    let mut tau_var_num = 0.0f64;
    for (t, &p_val) in pdp.iter().enumerate().take(n_taps) {
        if p_val >= thresh {
            let lag_ms = (((t as isize) - (l_pre as isize)) as f64 / baud) * 1000.0;
            let d = lag_ms - tau_mean;
            tau_var_num += p_val * d * d;
        }
    }
    ((tau_var_num / p_sum).max(0.0).sqrt(), coh)
}

/// Blind 2-pass LMMSE CIR estimation at each UW + coherence and noise-variance measurement.
pub fn estimate_uw_cirs(
    rx_syms: &[Complex64],
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
) -> UwCirEstimate {
    let n_block = n_data + n_uw;
    let (u, n_obs, n_taps, n_start) = uw_toeplitz_matrix(n_uw, l_pre, l_post, ZC_ROOT);
    let uh = mat_conj_t(&u, n_obs, n_taps);
    let gram0 = matmul(&uh, &u, n_taps, n_obs, n_taps);

    let mut gram_ls = gram0.clone();
    for i in 0..n_taps {
        gram_ls[i * n_taps + i].re += 1e-4;
    }
    let pinv_ls = solve_hpd_multi(&gram_ls, n_taps, &uh, n_obs);

    let mut resid_pwrs = Vec::with_capacity(n_blocks + 1);
    let mut sig_pwrs = Vec::with_capacity(n_blocks + 1);
    let mut pdp = vec![0.0f64; n_taps];
    let dof = n_obs.saturating_sub(n_taps).max(1) as f64;
    for k in 0..=n_blocks {
        let off = k * n_block + n_start;
        let y_obs = &rx_syms[off..off + n_obs];
        let hk = matvec(&pinv_ls, y_obs, n_taps, n_obs);
        let pred = matvec(&u, &hk, n_obs, n_taps);
        let mut res2 = 0.0f64;
        for i in 0..n_obs {
            res2 += (y_obs[i] - pred[i]).norm_sqr();
        }
        let mut sp = 0.0f64;
        for t in 0..n_taps {
            let p = hk[t].norm_sqr();
            sp += p;
            pdp[t] += p;
        }
        resid_pwrs.push(res2 / dof);
        sig_pwrs.push(sp);
    }
    let inv_k = 1.0 / ((n_blocks + 1) as f64);
    for v in &mut pdp {
        *v *= inv_k;
    }

    let est_sig_raw = median_f64(&sig_pwrs).max(1e-18);
    let est_noise_var = median_f64(&resid_pwrs).max(est_sig_raw * 1e-6).max(1e-18);
    let mut gram_lmmse = gram0;
    let est_snr_db = if n_data <= 32 {
        // Narrow mode (16-symbol UW, n_taps=6, n_obs=11, dof=5): remove LS noise-projection
        // bias from both the reported SNR and an Empirical-Bayes per-tap PDP prior so empty
        // taps do not inject noise into TV-MMSE while real multipath taps stay untouched.
        let mut tap_noise_gain = vec![0.0f64; n_taps];
        let mut total_noise_gain = 0.0f64;
        for t in 0..n_taps {
            let g: f64 = pinv_ls[t * n_obs..(t + 1) * n_obs]
                .iter()
                .map(|v| v.norm_sqr())
                .sum();
            tap_noise_gain[t] = g;
            total_noise_gain += g;
        }
        let est_sig_pwr = (est_sig_raw - est_noise_var * total_noise_gain)
            .max(0.05 * est_sig_raw)
            .max(1e-18);
        let tap_floor = (est_sig_pwr * 1e-3).max(1e-18);
        let main_floor = (est_sig_pwr / (n_taps as f64)).max(1e-18);
        for t in 0..n_taps {
            let mut prior = (pdp[t] - est_noise_var * tap_noise_gain[t]).max(tap_floor);
            if t == l_pre {
                prior = prior.max(main_floor);
            }
            let reg = (est_noise_var / prior).clamp(1e-6, 1e3);
            gram_lmmse[t * n_taps + t].re += reg;
        }
        10.0 * (est_sig_pwr / est_noise_var).log10()
    } else {
        // Wide mode (32-symbol UW): keep uniform isotropic prior so weak IF-filter edge-ringing
        // taps remain visible in `ch_h_profile_db` for the narrow-IF-filter coaching detector.
        let tap_prior = (est_sig_raw / (n_taps as f64)).max(1e-18);
        let reg = (est_noise_var / tap_prior).clamp(1e-6, 4.0);
        for i in 0..n_taps {
            gram_lmmse[i * n_taps + i].re += reg;
        }
        10.0 * (est_sig_raw / est_noise_var).log10()
    };
    let pinv_lmmse = solve_hpd_multi(&gram_lmmse, n_taps, &uh, n_obs);

    let mut h_uws = vec![Complex64::new(0.0, 0.0); (n_blocks + 1) * n_taps];
    for k in 0..=n_blocks {
        let off = k * n_block + n_start;
        let y_obs = &rx_syms[off..off + n_obs];
        let hk = matvec(&pinv_lmmse, y_obs, n_taps, n_obs);
        h_uws[k * n_taps..(k + 1) * n_taps].copy_from_slice(&hk);
    }

    let coh = if n_blocks >= 2 {
        let mut num_c = Complex64::new(0.0, 0.0);
        let mut den_c = 0.0f64;
        for k in 0..n_blocks {
            for t in 0..n_taps {
                let a = h_uws[k * n_taps + t];
                let b = h_uws[(k + 1) * n_taps + t];
                num_c += a.conj() * b;
                den_c += a.norm() * b.norm();
            }
        }
        num_c.norm() / den_c.max(1e-12)
    } else {
        0.0
    };

    let mut h_blocks = vec![Complex64::new(0.0, 0.0); n_blocks * n_block];
    for k in 0..n_blocks {
        let mut h_mid = vec![Complex64::new(0.0, 0.0); n_taps];
        if coh > 0.96 {
            let lo = k.saturating_sub(2);
            let hi = (k + 4).min(n_blocks + 1);
            let inv_cnt = 1.0 / ((hi - lo) as f64);
            for j in lo..hi {
                for t in 0..n_taps {
                    h_mid[t] += h_uws[j * n_taps + t] * inv_cnt;
                }
            }
        } else {
            for t in 0..n_taps {
                h_mid[t] = (h_uws[k * n_taps + t] + h_uws[(k + 1) * n_taps + t]) * 0.5;
            }
        }
        let mut h_circ = vec![Complex64::new(0.0, 0.0); n_block];
        for (t, &hm) in h_mid.iter().enumerate().take(n_taps) {
            let lag = (t as isize) - (l_pre as isize);
            let idx = lag.rem_euclid(n_block as isize) as usize;
            h_circ[idx] = hm;
        }
        let hf = fft_c64(&h_circ, n_block);
        h_blocks[k * n_block..(k + 1) * n_block].copy_from_slice(&hf);
    }

    UwCirEstimate {
        h_uws,
        n_taps,
        h_blocks,
        est_noise_var,
        est_snr_db,
        coh,
        n_start,
        n_obs,
    }
}

/// Build per-block time-varying banded channel matrices `H_tv` (`n_y x n_data`) and UW-subtracted `y_clean`.
#[allow(clippy::too_many_arguments)]
fn build_tv_mmse_blocks(
    rx_syms: &[Complex64],
    cir: &UwCirEstimate,
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
) -> (Vec<Vec<Complex64>>, Vec<Vec<Complex64>>, usize) {
    let n_block = n_data + n_uw;
    let n_taps = cir.n_taps;
    let uw = zadoff_chu_sequence(n_uw, ZC_ROOT);
    let uw_center = (cir.n_start as f64) + 0.5 * ((cir.n_obs - 1) as f64);
    let y_rel_lo = n_uw - l_pre;
    let y_rel_hi = n_uw + n_data + l_post;
    let n_y = y_rel_hi - y_rel_lo;

    let t_pos: Vec<f64> = (0..n_y)
        .map(|row_i| (((y_rel_lo + row_i) as f64) - uw_center) / (n_block as f64))
        .collect();

    let mut h_list = Vec::with_capacity(n_blocks);
    let mut y_clean_list = Vec::with_capacity(n_blocks);

    for k in 0..n_blocks {
        let mut h_row = vec![Complex64::new(0.0, 0.0); n_y * n_taps];
        if cir.coh > 0.985 && n_blocks >= 4 {
            let lo = k.saturating_sub(2);
            let hi = (k + 4).min(n_blocks + 1);
            let inv_cnt = 1.0 / ((hi - lo) as f64);
            let mut mean_h = vec![Complex64::new(0.0, 0.0); n_taps];
            for j in lo..hi {
                for (t, slot) in mean_h.iter_mut().enumerate().take(n_taps) {
                    *slot += cir.h_uws[j * n_taps + t] * inv_cnt;
                }
            }
            for row_i in 0..n_y {
                h_row[row_i * n_taps..(row_i + 1) * n_taps].copy_from_slice(&mean_h);
            }
        } else if n_blocks >= 3 && cir.est_snr_db >= 10.0 {
            let km1 = k.saturating_sub(1);
            let kp2 = (k + 2).min(n_blocks);
            let p0 = &cir.h_uws[km1 * n_taps..(km1 + 1) * n_taps];
            let p1 = &cir.h_uws[k * n_taps..(k + 1) * n_taps];
            let p2 = &cir.h_uws[(k + 1) * n_taps..(k + 2) * n_taps];
            let p3 = &cir.h_uws[kp2 * n_taps..(kp2 + 1) * n_taps];
            for row_i in 0..n_y {
                let t = t_pos[row_i];
                let t2 = t * t;
                let t3 = t2 * t;
                for tap in 0..n_taps {
                    h_row[row_i * n_taps + tap] = ((p1[tap] * 2.0)
                        + (-p0[tap] + p2[tap]) * t
                        + (p0[tap] * 2.0 - p1[tap] * 5.0 + p2[tap] * 4.0 - p3[tap]) * t2
                        + (-p0[tap] + p1[tap] * 3.0 - p2[tap] * 3.0 + p3[tap]) * t3)
                        * 0.5;
                }
            }
        } else {
            let h0 = &cir.h_uws[k * n_taps..(k + 1) * n_taps];
            let h1 = &cir.h_uws[(k + 1) * n_taps..(k + 2) * n_taps];
            for row_i in 0..n_y {
                let t = t_pos[row_i];
                let omt = 1.0 - t;
                for tap in 0..n_taps {
                    h_row[row_i * n_taps + tap] = h0[tap] * omt + h1[tap] * t;
                }
            }
        }

        let mut h_mat = vec![Complex64::new(0.0, 0.0); n_y * n_data];
        let mut uw_contrib = vec![Complex64::new(0.0, 0.0); n_y];
        for row_i in 0..n_y {
            let r = (y_rel_lo + row_i) as isize;
            for tap in 0..n_taps {
                let lag = (tap as isize) - (l_pre as isize);
                let src = r - lag;
                let hv = h_row[row_i * n_taps + tap];
                if src >= 0 && (src as usize) < n_uw {
                    uw_contrib[row_i] += hv * uw[src as usize];
                } else if src >= (n_uw as isize) && (src as usize) < n_uw + n_data {
                    h_mat[row_i * n_data + ((src as usize) - n_uw)] += hv;
                } else if src >= ((n_uw + n_data) as isize) && (src as usize) < n_uw + n_data + n_uw {
                    uw_contrib[row_i] += hv * uw[(src as usize) - (n_uw + n_data)];
                }
            }
        }

        let base_off = k * n_block;
        let mut y_clean = Vec::with_capacity(n_y);
        for row_i in 0..n_y {
            y_clean.push(rx_syms[base_off + y_rel_lo + row_i] - uw_contrib[row_i]);
        }
        h_list.push(h_mat);
        y_clean_list.push(y_clean);
    }

    (h_list, y_clean_list, n_y)
}

fn compute_evm_db(eq_data: &[Complex64], const_id: ConstellationId) -> f64 {
    let c = get_constellation(const_id);
    let hard = demap_hard(eq_data, c, 0);
    let ideal = map_bits(&hard, c, 0);
    let err_pwr = eq_data
        .iter()
        .zip(ideal.iter())
        .map(|(&a, &b)| (a - b).norm_sqr())
        .sum::<f64>()
        / (eq_data.len().max(1) as f64);
    10.0 * err_pwr.max(1e-12).log10()
}

pub struct EqualizeLlrsResult {
    pub llrs: Vec<f64>,
    pub eq_data: Vec<Complex64>,
    pub est_noise_var: f64,
    pub est_snr_db: f64,
    pub evm_db: f64,
    pub ch_h_profile_db: Vec<f32>,
}

/// 1-pass adaptive equalizer (TV-MMSE on narrow/fading channels, FFT-FDE on static wide) -> bit LLRs.
#[allow(clippy::too_many_arguments)]
pub fn equalize_blocks_to_llrs(
    rx_syms: &[Complex64],
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
    const_id: ConstellationId,
    llr_clip: f64,
) -> EqualizeLlrsResult {
    let n_block = n_data + n_uw;
    let c = get_constellation(const_id);
    let cir = estimate_uw_cirs(rx_syms, n_blocks, n_data, n_uw, l_pre, l_post);
    let use_tv = (n_data <= 32) || (cir.coh <= 0.96 && cir.est_snr_db >= 6.0);

    let mut eq_data = vec![Complex64::new(0.0, 0.0); n_blocks * n_data];
    let mut eq_var = vec![1.0f64; n_blocks * n_data];

    if use_tv {
        let (h_list, y_clean_list, n_y) =
            build_tv_mmse_blocks(rx_syms, &cir, n_blocks, n_data, n_uw, l_pre, l_post);
        for k in 0..n_blocks {
            let h = &h_list[k];
            let hh = mat_conj_t(h, n_y, n_data);
            let mut a = matmul(&hh, h, n_data, n_y, n_data);
            for i in 0..n_data {
                a[i * n_data + i].re += cir.est_noise_var;
            }
            let a_inv = invert_hpd(&a, n_data);
            let hhy = matvec(&hh, &y_clean_list[k], n_data, n_y);
            let x_mmse = matvec(&a_inv, &hhy, n_data, n_data);
            for i in 0..n_data {
                let diag_inv = a_inv[i * n_data + i].re.max(1e-12);
                let bias = (1.0 - cir.est_noise_var * diag_inv).clamp(1e-6, 1.0 - 1e-9);
                eq_data[k * n_data + i] = x_mmse[i] / bias;
                eq_var[k * n_data + i] = ((1.0 - bias) / bias).max(1e-6);
            }
        }
    } else {
        for k in 0..n_blocks {
            let blk = &rx_syms[n_uw + k * n_block..n_uw + (k + 1) * n_block];
            let yb = fft_c64(blk, n_block);
            let hb = &cir.h_blocks[k * n_block..(k + 1) * n_block];
            let mut wy = Vec::with_capacity(n_block);
            let mut alpha_sum = 0.0f64;
            for f in 0..n_block {
                let h = hb[f];
                let w = h.conj() / (h.norm_sqr() + cir.est_noise_var);
                alpha_sum += (w * h).re;
                wy.push(w * yb[f]);
            }
            let alpha_eq = (alpha_sum / (n_block as f64)).max(1e-6);
            let x_hat = ifft_c64(&wy, n_block);
            let post_var = ((1.0 - alpha_eq) / alpha_eq).max(1e-6);
            for i in 0..n_data {
                eq_data[k * n_data + i] = x_hat[i] / alpha_eq;
                eq_var[k * n_data + i] = post_var;
            }
        }
    }

    let llrs = demap_llr_max_log(&eq_data, &eq_var, c, 0, llr_clip);
    let evm_db = compute_evm_db(&eq_data, const_id);
    let ch_h_profile_db = summarize_h_profile_db(&cir.h_blocks, n_blocks, n_block, H_PROFILE_BINS);
    EqualizeLlrsResult {
        llrs,
        eq_data,
        est_noise_var: cir.est_noise_var,
        est_snr_db: cir.est_snr_db,
        evm_db,
        ch_h_profile_db,
    }
}

pub struct EqualizeDecodeResult {
    pub info_bits: Vec<u8>,
    pub eq_data: Vec<Complex64>,
    pub converged: Vec<bool>,
    pub est_noise_var: f64,
    pub est_snr_db: f64,
    pub evm_db: f64,
    pub ch_h_profile_db: Vec<f32>,
}

/// Blind UW LMMSE CIR + Iterative Turbo TV-MMSE / FFT-FDE + QC-LDPC decode.
#[allow(clippy::too_many_arguments)]
pub fn equalize_and_decode_blocks(
    rx_syms: &[Complex64],
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
    const_id: ConstellationId,
    code_rate: CodeRate,
    n_cw: usize,
    interleaver_tag: usize,
    turbo_passes: usize,
    ldpc_max_iter: usize,
    llr_clip: f64,
) -> EqualizeDecodeResult {
    let n_block = n_data + n_uw;
    let c = get_constellation(const_id);
    let ldpc = get_ldpc_code(code_rate);
    let uw = zadoff_chu_sequence(n_uw, ZC_ROOT);
    let cir = estimate_uw_cirs(rx_syms, n_blocks, n_data, n_uw, l_pre, l_post);

    let total_coded_bits = n_cw * ldpc.n_bits;
    let (perm, inv_perm) = closed_form_interleaver(total_coded_bits, interleaver_tag);
    let slot_bits = n_blocks * n_data * c.bits_per_symbol;
    let use_tv = (n_data <= 32) || (cir.coh <= 0.96 && cir.est_snr_db >= 6.0);
    let passes = turbo_passes.max(1);
    let ldpc_iters = ldpc_max_iter.max(25);

    let mut eq_data = vec![Complex64::new(0.0, 0.0); n_blocks * n_data];
    let mut eq_var = vec![1.0f64; n_blocks * n_data];
    let mut info_hat = vec![0u8; n_cw * ldpc.k_bits];
    let mut converged = vec![false; n_cw];

    if use_tv {
        let (h_list, y_clean_list, n_y) =
            build_tv_mmse_blocks(rx_syms, &cir, n_blocks, n_data, n_uw, l_pre, l_post);
        let mut soft_mean_tv = vec![Complex64::new(0.0, 0.0); n_blocks * n_data];
        let mut soft_var_tv = vec![1.0f64; n_blocks * n_data];

        for p_idx in 0..passes {
            for k in 0..n_blocks {
                let h = &h_list[k];
                let hh = mat_conj_t(h, n_y, n_data);
                let yc = &y_clean_list[k];
                if p_idx == 0 {
                    let mut a = matmul(&hh, h, n_data, n_y, n_data);
                    for i in 0..n_data {
                        a[i * n_data + i].re += cir.est_noise_var;
                    }
                    let a_inv = invert_hpd(&a, n_data);
                    let hhy = matvec(&hh, yc, n_data, n_y);
                    let x_mmse = matvec(&a_inv, &hhy, n_data, n_data);
                    for i in 0..n_data {
                        let diag_inv = a_inv[i * n_data + i].re.max(1e-12);
                        let bias = (1.0 - cir.est_noise_var * diag_inv).clamp(1e-6, 1.0 - 1e-9);
                        eq_data[k * n_data + i] = x_mmse[i] / bias;
                        eq_var[k * n_data + i] = ((1.0 - bias) / bias).max(1e-6);
                    }
                } else {
                    let sbar = &soft_mean_tv[k * n_data..(k + 1) * n_data];
                    let v_slice = &soft_var_tv[k * n_data..(k + 1) * n_data];
                    let hs = matvec(h, sbar, n_y, n_data);
                    let resid: Vec<Complex64> = yc.iter().zip(hs.iter()).map(|(&a, &b)| a - b).collect();

                    // C_y = (H * diag(v)) @ H^H + noise_var * I_y
                    let mut hv = vec![Complex64::new(0.0, 0.0); n_y * n_data];
                    for r in 0..n_y {
                        for col in 0..n_data {
                            hv[r * n_data + col] = h[r * n_data + col] * v_slice[col].max(1e-5);
                        }
                    }
                    let mut c_y = matmul(&hv, &hh, n_y, n_data, n_y);
                    for i in 0..n_y {
                        c_y[i * n_y + i].re += cir.est_noise_var;
                    }
                    let c_inv_h = solve_hpd_multi(&c_y, n_y, h, n_data);
                    let c_inv_r = solve_hpd_multi(&c_y, n_y, &resid, 1);

                    for col in 0..n_data {
                        let mut beta = 0.0f64;
                        let mut num = Complex64::new(0.0, 0.0);
                        for r in 0..n_y {
                            let h_conj = h[r * n_data + col].conj();
                            beta += (h_conj * c_inv_h[r * n_data + col]).re;
                            num += h_conj * c_inv_r[r];
                        }
                        let beta = beta.max(1e-6);
                        let v_c = v_slice[col].max(1e-5);
                        eq_data[k * n_data + col] = sbar[col] + num / beta;
                        eq_var[k * n_data + col] = ((1.0 / beta) - v_c).max(1e-5);
                    }
                }
            }

            let llrs_all = demap_llr_max_log(&eq_data, &eq_var, c, 0, llr_clip);
            let mut llrs_cw = vec![0.0f64; total_coded_bits];
            for i in 0..total_coded_bits {
                llrs_cw[i] = llrs_all[inv_perm[i]];
            }
            let dec = ldpc.decode_batch(&llrs_cw, ldpc_iters, 0.75, llr_clip);
            info_hat = dec.info_hat;
            converged = dec.converged;
            if converged.iter().all(|&b| b) || p_idx + 1 == passes {
                break;
            }
            let mut ext_full = vec![0.0f64; slot_bits];
            for i in 0..total_coded_bits {
                ext_full[i] = 0.85 * dec.ext_llrs[perm[i]];
            }
            let (sm, sv) = soft_symbols_from_llrs(&ext_full, c, 0);
            soft_mean_tv = sm;
            soft_var_tv = sv;
        }
    } else {
        let mut y_blocks = Vec::with_capacity(n_blocks);
        for k in 0..n_blocks {
            let blk = &rx_syms[n_uw + k * n_block..n_uw + (k + 1) * n_block];
            y_blocks.push(fft_c64(blk, n_block));
        }
        let mut soft_mean = vec![Complex64::new(0.0, 0.0); n_blocks * n_block];
        let mut soft_var = vec![1.0f64; n_blocks * n_block];
        for k in 0..n_blocks {
            soft_mean[k * n_block + n_data..(k + 1) * n_block].copy_from_slice(&uw);
            for i in n_data..n_block {
                soft_var[k * n_block + i] = 0.0;
            }
        }

        for p_idx in 0..passes {
            for k in 0..n_blocks {
                let hb = &cir.h_blocks[k * n_block..(k + 1) * n_block];
                let yb = &y_blocks[k];
                if p_idx == 0 {
                    let mut wy = Vec::with_capacity(n_block);
                    let mut alpha_sum = 0.0f64;
                    for f in 0..n_block {
                        let h = hb[f];
                        let w = h.conj() / (h.norm_sqr() + cir.est_noise_var);
                        alpha_sum += (w * h).re;
                        wy.push(w * yb[f]);
                    }
                    let alpha_eq = (alpha_sum / (n_block as f64)).max(1e-6);
                    let x_hat = ifft_c64(&wy, n_block);
                    let post_var = ((1.0 - alpha_eq) / alpha_eq).max(1e-6);
                    for i in 0..n_data {
                        eq_data[k * n_data + i] = x_hat[i] / alpha_eq;
                        eq_var[k * n_data + i] = post_var;
                    }
                } else {
                    let sm_blk = &soft_mean[k * n_block..(k + 1) * n_block];
                    let sv_blk = &soft_var[k * n_block..(k + 1) * n_block];
                    let v_bar = (sv_blk.iter().sum::<f64>() / (n_block as f64)).max(1e-4);
                    let s_bar_f = fft_c64(sm_blk, n_block);
                    let mut w_resid = Vec::with_capacity(n_block);
                    let mut beta_sum = 0.0f64;
                    for f in 0..n_block {
                        let h = hb[f];
                        let w_ic = h.conj() / (v_bar * h.norm_sqr() + cir.est_noise_var);
                        beta_sum += (w_ic * h).re;
                        w_resid.push(w_ic * (yb[f] - h * s_bar_f[f]));
                    }
                    let beta = (beta_sum / (n_block as f64)).max(1e-6);
                    let ic_t = ifft_c64(&w_resid, n_block);
                    let post_var = ((1.0 / beta) - v_bar).max(1e-5);
                    for i in 0..n_data {
                        eq_data[k * n_data + i] = ic_t[i] / beta + sm_blk[i];
                        eq_var[k * n_data + i] = post_var;
                    }
                }
            }

            let llrs_all = demap_llr_max_log(&eq_data, &eq_var, c, 0, llr_clip);
            let mut llrs_cw = vec![0.0f64; total_coded_bits];
            for i in 0..total_coded_bits {
                llrs_cw[i] = llrs_all[inv_perm[i]];
            }
            let dec = ldpc.decode_batch(&llrs_cw, ldpc_iters, 0.75, llr_clip);
            info_hat = dec.info_hat;
            converged = dec.converged;
            if converged.iter().all(|&b| b) || p_idx + 1 == passes {
                break;
            }
            let mut ext_full = vec![0.0f64; slot_bits];
            for i in 0..total_coded_bits {
                ext_full[i] = 0.85 * dec.ext_llrs[perm[i]];
            }
            let (sm, sv) = soft_symbols_from_llrs(&ext_full, c, 0);
            for k in 0..n_blocks {
                soft_mean[k * n_block..k * n_block + n_data]
                    .copy_from_slice(&sm[k * n_data..(k + 1) * n_data]);
                soft_var[k * n_block..k * n_block + n_data]
                    .copy_from_slice(&sv[k * n_data..(k + 1) * n_data]);
            }
        }
    }

    let evm_db = compute_evm_db(&eq_data, const_id);
    let ch_h_profile_db = summarize_h_profile_db(&cir.h_blocks, n_blocks, n_block, H_PROFILE_BINS);
    EqualizeDecodeResult {
        info_bits: info_hat,
        eq_data,
        converged,
        est_noise_var: cir.est_noise_var,
        est_snr_db: cir.est_snr_db,
        evm_db,
        ch_h_profile_db,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    struct Lcg(u64);
    impl Lcg {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            self.0
        }
        fn uniform(&mut self) -> f64 {
            ((self.next_u64() >> 11) as f64 + 0.5) / ((1u64 << 53) as f64)
        }
        fn gauss(&mut self) -> f64 {
            let (u1, u2) = (self.uniform(), self.uniform());
            (-2.0 * u1.ln()).sqrt() * (TAU * u2).cos()
        }
    }

    /// Build a narrow-mode UW+data symbol stream passed through a fixed multi-tap CIR + AWGN.
    fn synth_narrow_stream(
        n_blocks: usize,
        taps: &[(isize, Complex64)],
        snr_db: f64,
        seed: u64,
    ) -> Vec<Complex64> {
        let n_data = 24usize;
        let n_uw = 16usize;
        let n_block = n_data + n_uw;
        let uw = zadoff_chu_sequence(n_uw, ZC_ROOT);
        let mut rng = Lcg(seed);
        let total = n_uw + n_blocks * n_block;
        let mut tx = Vec::with_capacity(total);
        tx.extend_from_slice(&uw);
        for _ in 0..n_blocks {
            for _ in 0..n_data {
                let b = if (rng.next_u64() & 1) == 0 { 1.0 } else { -1.0 };
                tx.push(Complex64::new(b, 0.0));
            }
            tx.extend_from_slice(&uw);
        }
        let tap_pwr: f64 = taps.iter().map(|(_, h)| h.norm_sqr()).sum();
        let nvar = tap_pwr / 10f64.powf(snr_db / 10.0);
        let sd = (nvar / 2.0).sqrt();
        let mut rx = vec![Complex64::new(0.0, 0.0); total];
        for (i, rx_slot) in rx.iter_mut().enumerate().take(total) {
            let mut acc = Complex64::new(0.0, 0.0);
            for &(lag, h) in taps {
                let src = (i as isize) - lag;
                if src >= 0 && (src as usize) < total {
                    acc += h * tx[src as usize];
                }
            }
            *rx_slot = acc + Complex64::new(rng.gauss() * sd, rng.gauss() * sd);
        }
        rx
    }

    #[test]
    fn narrow_eb_lmmse_shrinks_empty_taps_and_preserves_multipath_taps() {
        let n_blocks = 24usize;
        let (n_data, n_uw, l_pre, l_post) = (24, 16, 2, 3);
        let n_taps = l_pre + l_post + 1;

        // 1. Flat 1-tap AWGN at +2.0 dB: SNR estimate is unbiased and inactive taps are shrunk.
        let mut snrs = Vec::new();
        let mut main_p = 0.0f64;
        let mut side_p = 0.0f64;
        for seed in 1..=16u64 {
            let rx = synth_narrow_stream(n_blocks, &[(0, Complex64::new(1.0, 0.0))], 2.0, seed);
            let cir = estimate_uw_cirs(&rx, n_blocks, n_data, n_uw, l_pre, l_post);
            snrs.push(cir.est_snr_db);
            for k in 0..=n_blocks {
                for t in 0..n_taps {
                    let p = cir.h_uws[k * n_taps + t].norm_sqr();
                    if t == l_pre {
                        main_p += p;
                    } else {
                        side_p += p;
                    }
                }
            }
        }
        let mean_snr = snrs.iter().sum::<f64>() / (snrs.len() as f64);
        assert!(
            (mean_snr - 2.0).abs() < 1.0,
            "narrow AWGN +2 dB SNR should be unbiased (within 1 dB), got {mean_snr:.2} dB"
        );
        let mean_side_rel = (side_p / ((n_taps - 1) as f64)) / main_p.max(1e-12);
        assert!(
            mean_side_rel < 0.03,
            "empty narrow taps should be strongly shrunk (< -15 dB rel main), got {:.4}",
            mean_side_rel
        );

        // 2. 2-tap multipath (lag 0 and lag +2 = 5.0 ms, equal power) at +10 dB: both active taps kept.
        let inv_s2 = std::f64::consts::FRAC_1_SQRT_2;
        let rx_mp = synth_narrow_stream(
            n_blocks,
            &[
                (0, Complex64::new(inv_s2, 0.0)),
                (2, Complex64::new(0.0, inv_s2)),
            ],
            10.0,
            42,
        );
        let cir_mp = estimate_uw_cirs(&rx_mp, n_blocks, n_data, n_uw, l_pre, l_post);
        let mut avg_tap_p = vec![0.0f64; n_taps];
        for k in 0..=n_blocks {
            for (t, slot) in avg_tap_p.iter_mut().enumerate().take(n_taps) {
                *slot += cir_mp.h_uws[k * n_taps + t].norm_sqr() / ((n_blocks + 1) as f64);
            }
        }
        // lag 0 -> index 2 (l_pre), lag +2 -> index 4 (l_pre + 2)
        assert!(avg_tap_p[2] > 0.35, "lag-0 tap must be preserved: {:?}", avg_tap_p);
        assert!(avg_tap_p[4] > 0.35, "lag-+2 multipath tap must be preserved: {:?}", avg_tap_p);
        for &inactive in &[0usize, 1, 3, 5] {
            assert!(
                avg_tap_p[inactive] < 0.02,
                "inactive tap {inactive} should stay shrunk: {:?}",
                avg_tap_p
            );
        }
    }
}
