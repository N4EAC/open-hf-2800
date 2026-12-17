//! Runtime-dispatched SIMD DSP kernels (`x86_64` AVX2+FMA, `aarch64` NEON, and portable scalar).
//!
//! Every kernel exposes a safe Rust wrapper that dispatches to the fastest available ISA on the
//! current CPU and falls back cleanly to an identical scalar reference implementation.

use std::f64::consts::PI;
use std::sync::atomic::{AtomicU8, Ordering};

use num_complex::{Complex32, Complex64};

/// Active SIMD backend detected at runtime on this CPU (for diagnostics & tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimdBackend {
    Avx2Fma,
    Neon,
    Scalar,
}

/// Return the highest-performance SIMD backend active on the current CPU.
#[inline]
pub fn active_backend() -> SimdBackend {
    #[cfg(target_arch = "x86_64")]
    {
        if has_avx2_fma() {
            return SimdBackend::Avx2Fma;
        }
    }
    #[cfg(target_arch = "aarch64")]
    if simd_enabled() {
        return SimdBackend::Neon;
    }
    #[allow(unreachable_code)]
    SimdBackend::Scalar
}

/// `0` = not read yet, `1` = SIMD allowed, `2` = scalar forced.
static SIMD_MODE: AtomicU8 = AtomicU8::new(0);

/// Force every kernel onto its portable scalar reference (`true`) or back to runtime dispatch.
///
/// SIMD kernels use fused multiply-add, which rounds differently from the scalar reference, so
/// DSP output differs in the last bits between AVX2, NEON and scalar CPUs. Forcing scalar gives
/// bit-identical results on every platform (seeded benches, cross-language interop checks).
/// The `OHF_SIMD=scalar` (or `off` / `0`) environment variable sets the same thing at start-up.
pub fn set_force_scalar(force: bool) {
    SIMD_MODE.store(if force { 2 } else { 1 }, Ordering::Relaxed);
}

/// `false` when scalar kernels are forced by [`set_force_scalar`] or `OHF_SIMD`.
#[inline]
pub fn simd_enabled() -> bool {
    match SIMD_MODE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let force = std::env::var("OHF_SIMD").is_ok_and(|v| {
                matches!(v.trim().to_ascii_lowercase().as_str(), "scalar" | "off" | "0" | "false")
            });
            // Only the first reader decides; a concurrent `set_force_scalar` call wins.
            let _ = SIMD_MODE.compare_exchange(
                0,
                if force { 2 } else { 1 },
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
            SIMD_MODE.load(Ordering::Relaxed) == 1
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn has_avx2_fma() -> bool {
    simd_enabled()
        && std::arch::is_x86_feature_detected!("avx2")
        && std::arch::is_x86_feature_detected!("fma")
}

// ============================================================================
// 1. Real f64 dot product (SincResampler polyphase FIR, soft-symbol weighted sums)
// ============================================================================

/// Scalar reference `sum(a[i] * b[i])`.
#[inline]
pub fn dot_f64_scalar(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len().min(b.len());
    let mut acc = 0.0f64;
    for i in 0..n {
        acc += a[i] * b[i];
    }
    acc
}

/// Compute `sum(a[i] * b[i])` using AVX2+FMA / NEON when available.
#[inline]
pub fn dot_f64(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len().min(b.len());
    #[cfg(target_arch = "x86_64")]
    if n >= 8 && has_avx2_fma() {
        // SAFETY: `has_avx2_fma()` verified AVX2 + FMA; slices have length >= `n`.
        return unsafe { dot_f64_avx2(a.as_ptr(), b.as_ptr(), n) };
    }
    #[cfg(target_arch = "aarch64")]
    if n >= 4 && simd_enabled() {
        // SAFETY: NEON is mandatory on aarch64; slices have length >= `n`.
        return unsafe { dot_f64_neon(a.as_ptr(), b.as_ptr(), n) };
    }
    dot_f64_scalar(&a[..n], &b[..n])
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_f64_avx2(a: *const f64, b: *const f64, n: usize) -> f64 {
    use std::arch::x86_64::*;
    let mut acc0 = _mm256_setzero_pd();
    let mut acc1 = _mm256_setzero_pd();
    let mut i = 0usize;
    while i + 8 <= n {
        let va0 = _mm256_loadu_pd(a.add(i));
        let vb0 = _mm256_loadu_pd(b.add(i));
        acc0 = _mm256_fmadd_pd(va0, vb0, acc0);
        let va1 = _mm256_loadu_pd(a.add(i + 4));
        let vb1 = _mm256_loadu_pd(b.add(i + 4));
        acc1 = _mm256_fmadd_pd(va1, vb1, acc1);
        i += 8;
    }
    acc0 = _mm256_add_pd(acc0, acc1);
    while i + 4 <= n {
        let va = _mm256_loadu_pd(a.add(i));
        let vb = _mm256_loadu_pd(b.add(i));
        acc0 = _mm256_fmadd_pd(va, vb, acc0);
        i += 4;
    }
    let hi = _mm256_extractf128_pd(acc0, 1);
    let lo = _mm256_castpd256_pd128(acc0);
    let sum2 = _mm_add_pd(lo, hi);
    let shuf = _mm_unpackhi_pd(sum2, sum2);
    let mut sum = _mm_cvtsd_f64(_mm_add_sd(sum2, shuf));
    while i < n {
        sum += *a.add(i) * *b.add(i);
        i += 1;
    }
    sum
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn dot_f64_neon(a: *const f64, b: *const f64, n: usize) -> f64 {
    use std::arch::aarch64::*;
    let mut acc0 = vdupq_n_f64(0.0);
    let mut acc1 = vdupq_n_f64(0.0);
    let mut i = 0usize;
    while i + 4 <= n {
        acc0 = vfmaq_f64(acc0, vld1q_f64(a.add(i)), vld1q_f64(b.add(i)));
        acc1 = vfmaq_f64(acc1, vld1q_f64(a.add(i + 2)), vld1q_f64(b.add(i + 2)));
        i += 4;
    }
    acc0 = vaddq_f64(acc0, acc1);
    let mut sum = vgetq_lane_f64(acc0, 0) + vgetq_lane_f64(acc0, 1);
    while i < n {
        sum += *a.add(i) * *b.add(i);
        i += 1;
    }
    sum
}

/// Compute triple weighted dot product `(sum(w*a), sum(w*b), sum(w*c))` in a single pass.
/// Used by `soft_symbols_from_llrs` to accumulate `E[re]`, `E[im]`, `E[|x|^2]`.
#[inline]
pub fn triple_dot_f64(w: &[f64], a: &[f64], b: &[f64], c: &[f64]) -> (f64, f64, f64) {
    let n = w.len().min(a.len()).min(b.len()).min(c.len());
    #[cfg(target_arch = "x86_64")]
    if n >= 4 && has_avx2_fma() {
        // SAFETY: `has_avx2_fma()` verified AVX2 + FMA; all slices have length >= `n`.
        return unsafe { triple_dot_f64_avx2(w.as_ptr(), a.as_ptr(), b.as_ptr(), c.as_ptr(), n) };
    }
    #[cfg(target_arch = "aarch64")]
    if n >= 2 && simd_enabled() {
        // SAFETY: NEON is mandatory on aarch64; all slices have length >= `n`.
        return unsafe { triple_dot_f64_neon(w.as_ptr(), a.as_ptr(), b.as_ptr(), c.as_ptr(), n) };
    }
    triple_dot_f64_scalar(&w[..n], &a[..n], &b[..n], &c[..n])
}

#[inline]
pub fn triple_dot_f64_scalar(w: &[f64], a: &[f64], b: &[f64], c: &[f64]) -> (f64, f64, f64) {
    let n = w.len().min(a.len()).min(b.len()).min(c.len());
    let mut sa = 0.0f64;
    let mut sb = 0.0f64;
    let mut sc = 0.0f64;
    for i in 0..n {
        let wi = w[i];
        sa += wi * a[i];
        sb += wi * b[i];
        sc += wi * c[i];
    }
    (sa, sb, sc)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn hsum_pd_avx2(v: std::arch::x86_64::__m256d) -> f64 {
    use std::arch::x86_64::*;
    let hi = _mm256_extractf128_pd(v, 1);
    let lo = _mm256_castpd256_pd128(v);
    let s2 = _mm_add_pd(lo, hi);
    _mm_cvtsd_f64(_mm_add_sd(s2, _mm_unpackhi_pd(s2, s2)))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn hmin_pd_avx2(v: std::arch::x86_64::__m256d) -> f64 {
    use std::arch::x86_64::*;
    let hi = _mm256_extractf128_pd(v, 1);
    let lo = _mm256_castpd256_pd128(v);
    let m2 = _mm_min_pd(lo, hi);
    _mm_cvtsd_f64(_mm_min_sd(m2, _mm_unpackhi_pd(m2, m2)))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn triple_dot_f64_avx2(
    w: *const f64,
    a: *const f64,
    b: *const f64,
    c: *const f64,
    n: usize,
) -> (f64, f64, f64) {
    use std::arch::x86_64::*;
    let mut va = _mm256_setzero_pd();
    let mut vb = _mm256_setzero_pd();
    let mut vc = _mm256_setzero_pd();
    let mut i = 0usize;
    while i + 4 <= n {
        let vw = _mm256_loadu_pd(w.add(i));
        va = _mm256_fmadd_pd(vw, _mm256_loadu_pd(a.add(i)), va);
        vb = _mm256_fmadd_pd(vw, _mm256_loadu_pd(b.add(i)), vb);
        vc = _mm256_fmadd_pd(vw, _mm256_loadu_pd(c.add(i)), vc);
        i += 4;
    }
    let mut sa = hsum_pd_avx2(va);
    let mut sb = hsum_pd_avx2(vb);
    let mut sc = hsum_pd_avx2(vc);
    while i < n {
        let wi = *w.add(i);
        sa += wi * *a.add(i);
        sb += wi * *b.add(i);
        sc += wi * *c.add(i);
        i += 1;
    }
    (sa, sb, sc)
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn triple_dot_f64_neon(
    w: *const f64,
    a: *const f64,
    b: *const f64,
    c: *const f64,
    n: usize,
) -> (f64, f64, f64) {
    use std::arch::aarch64::*;
    let mut va = vdupq_n_f64(0.0);
    let mut vb = vdupq_n_f64(0.0);
    let mut vc = vdupq_n_f64(0.0);
    let mut i = 0usize;
    while i + 2 <= n {
        let vw = vld1q_f64(w.add(i));
        va = vfmaq_f64(va, vw, vld1q_f64(a.add(i)));
        vb = vfmaq_f64(vb, vw, vld1q_f64(b.add(i)));
        vc = vfmaq_f64(vc, vw, vld1q_f64(c.add(i)));
        i += 2;
    }
    let mut sa = vgetq_lane_f64(va, 0) + vgetq_lane_f64(va, 1);
    let mut sb = vgetq_lane_f64(vb, 0) + vgetq_lane_f64(vb, 1);
    let mut sc = vgetq_lane_f64(vc, 0) + vgetq_lane_f64(vc, 1);
    while i < n {
        let wi = *w.add(i);
        sa += wi * *a.add(i);
        sb += wi * *b.add(i);
        sc += wi * *c.add(i);
        i += 1;
    }
    (sa, sb, sc)
}

// ============================================================================
// 2. Complex32 kernels (acquire_preamble 2D delay-frequency search)
// ============================================================================

/// Scalar reference: `out[i] = a[i] * b[i]`.
#[inline]
pub fn mul_c32_scalar(a: &[Complex32], b: &[Complex32], out: &mut [Complex32]) {
    let n = a.len().min(b.len()).min(out.len());
    for i in 0..n {
        out[i] = a[i] * b[i];
    }
}

/// Compute `out[i] = a[i] * b[i]` over slices of `Complex32`.
#[inline]
pub fn mul_c32(a: &[Complex32], b: &[Complex32], out: &mut [Complex32]) {
    let n = a.len().min(b.len()).min(out.len());
    #[cfg(target_arch = "x86_64")]
    if n >= 4 && has_avx2_fma() {
        // SAFETY: `Complex32` is `#[repr(C)]` `{ re: f32, im: f32 }` (2 contiguous f32s).
        unsafe {
            mul_c32_avx2(
                a.as_ptr() as *const f32,
                b.as_ptr() as *const f32,
                out.as_mut_ptr() as *mut f32,
                n,
            );
        }
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if n >= 4 && simd_enabled() {
        // SAFETY: NEON mandatory on aarch64; `Complex32` is 2 contiguous `f32`.
        unsafe {
            mul_c32_neon(
                a.as_ptr() as *const f32,
                b.as_ptr() as *const f32,
                out.as_mut_ptr() as *mut f32,
                n,
            );
        }
        return;
    }
    mul_c32_scalar(&a[..n], &b[..n], &mut out[..n]);
}

/// In-place `a[i] *= b[i]` over slices of `Complex32`.
#[inline]
pub fn mul_c32_inplace(a: &mut [Complex32], b: &[Complex32]) {
    let n = a.len().min(b.len());
    #[cfg(target_arch = "x86_64")]
    if n >= 4 && has_avx2_fma() {
        // SAFETY: derive both pointers from a single mutable borrow (`as_mut_ptr`) to preserve
        // provenance; `mul_c32_avx2` loads each 4-element chunk completely before storing it.
        let a_ptr = a.as_mut_ptr() as *mut f32;
        unsafe {
            mul_c32_avx2(a_ptr as *const f32, b.as_ptr() as *const f32, a_ptr, n);
        }
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if n >= 4 && simd_enabled() {
        // SAFETY: single mutable provenance; `mul_c32_neon` loads before storing each chunk.
        let a_ptr = a.as_mut_ptr() as *mut f32;
        unsafe {
            mul_c32_neon(a_ptr as *const f32, b.as_ptr() as *const f32, a_ptr, n);
        }
        return;
    }
    for i in 0..n {
        a[i] *= b[i];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn mul_c32_avx2(a: *const f32, b: *const f32, out: *mut f32, n: usize) {
    use std::arch::x86_64::*;
    let mut i = 0usize;
    while i + 4 <= n {
        let off = i * 2;
        let va = _mm256_loadu_ps(a.add(off)); // [ar0, ai0, ar1, ai1, ar2, ai2, ar3, ai3]
        let vb = _mm256_loadu_ps(b.add(off)); // [br0, bi0, br1, bi1, br2, bi2, br3, bi3]
        let ar = _mm256_moveldup_ps(va); // [ar0, ar0, ...]
        let ai = _mm256_movehdup_ps(va); // [ai0, ai0, ...]
        let vb_swap = _mm256_permute_ps(vb, 0xB1); // [bi0, br0, ...]
        let prod = _mm256_mul_ps(ai, vb_swap); // [ai*bi, ai*br, ...]
        let res = _mm256_fmaddsub_ps(ar, vb, prod); // [ar*br - ai*bi, ar*bi + ai*br, ...]
        _mm256_storeu_ps(out.add(off), res);
        i += 4;
    }
    while i < n {
        let ar = *a.add(i * 2);
        let ai = *a.add(i * 2 + 1);
        let br = *b.add(i * 2);
        let bi = *b.add(i * 2 + 1);
        *out.add(i * 2) = ar * br - ai * bi;
        *out.add(i * 2 + 1) = ar * bi + ai * br;
        i += 1;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn mul_c32_neon(a: *const f32, b: *const f32, out: *mut f32, n: usize) {
    use std::arch::aarch64::*;
    let mut i = 0usize;
    while i + 4 <= n {
        let off = i * 2;
        let va = vld2q_f32(a.add(off));
        let vb = vld2q_f32(b.add(off));
        let re = vfmsq_f32(vmulq_f32(va.0, vb.0), va.1, vb.1);
        let im = vfmaq_f32(vmulq_f32(va.0, vb.1), va.1, vb.0);
        vst2q_f32(out.add(off), float32x4x2_t(re, im));
        i += 4;
    }
    while i < n {
        let ar = *a.add(i * 2);
        let ai = *a.add(i * 2 + 1);
        let br = *b.add(i * 2);
        let bi = *b.add(i * 2 + 1);
        *out.add(i * 2) = ar * br - ai * bi;
        *out.add(i * 2 + 1) = ar * bi + ai * br;
        i += 1;
    }
}

/// Scalar reference for weighted `|x[i]|^2 * scale * w[i]` argmax.
#[inline]
pub fn norm_sqr_weighted_argmax_c32_scalar(
    x: &[Complex32],
    w: &[f32],
    scale: f32,
) -> (f32, usize) {
    let n = x.len().min(w.len());
    let mut best_val = -1.0f32;
    let mut best_idx = 0usize;
    for i in 0..n {
        let c = x[i];
        let z = (c.re * c.re + c.im * c.im) * scale * w[i];
        if z > best_val {
            best_val = z;
            best_idx = i;
        }
    }
    (best_val, best_idx)
}

/// Compute `(max_val, argmax_idx)` of `(x[i].re^2 + x[i].im^2) * scale * w[i]`.
#[inline]
pub fn norm_sqr_weighted_argmax_c32(x: &[Complex32], w: &[f32], scale: f32) -> (f32, usize) {
    let n = x.len().min(w.len());
    #[cfg(target_arch = "x86_64")]
    if n >= 8 && has_avx2_fma() {
        // SAFETY: `has_avx2_fma()` verified AVX2 + FMA; slices have length >= `n`.
        return unsafe {
            norm_sqr_weighted_argmax_c32_avx2(x.as_ptr() as *const f32, w.as_ptr(), scale, n)
        };
    }
    #[cfg(target_arch = "aarch64")]
    if n >= 4 && simd_enabled() {
        // SAFETY: NEON mandatory on aarch64.
        return unsafe {
            norm_sqr_weighted_argmax_c32_neon(x.as_ptr() as *const f32, w.as_ptr(), scale, n)
        };
    }
    norm_sqr_weighted_argmax_c32_scalar(&x[..n], &w[..n], scale)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn norm_sqr_weighted_argmax_c32_avx2(
    x: *const f32,
    w: *const f32,
    scale: f32,
    n: usize,
) -> (f32, usize) {
    use std::arch::x86_64::*;
    let vscale = _mm256_set1_ps(scale);
    let mut vmax = _mm256_set1_ps(-1.0f32);
    let mut vidx = _mm256_setzero_si256();
    let mut vcur = _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7);
    let vstep = _mm256_set1_epi32(8);

    let mut i = 0usize;
    while i + 8 <= n {
        // Load 8 Complex32 = 16 f32s = 2 __m256
        let c0 = _mm256_loadu_ps(x.add(i * 2)); // [r0,i0,r1,i1, r2,i2,r3,i3]
        let c1 = _mm256_loadu_ps(x.add(i * 2 + 8)); // [r4,i4,r5,i5, r6,i6,r7,i7]
        let sq0 = _mm256_mul_ps(c0, c0);
        let sq1 = _mm256_mul_ps(c1, c1);
        // hadd produces [r0^2+i0^2, r1^2+i1^2, r4^2+i4^2, r5^2+i5^2 | r2^2+i2^2, r3^2+i3^2, r6^2+i6^2, r7^2+i7^2]
        let h = _mm256_hadd_ps(sq0, sq1);
        // Permute 64-bit lanes [0, 2, 1, 3] = 0b11_01_10_00 = 0xD8 to restore linear order 0..7
        let nsq = _mm256_castpd_ps(_mm256_permute4x64_pd(_mm256_castps_pd(h), 0xD8));
        let vw = _mm256_loadu_ps(w.add(i));
        let vz = _mm256_mul_ps(_mm256_mul_ps(nsq, vscale), vw);
        let gt = _mm256_cmp_ps(vz, vmax, _CMP_GT_OQ);
        vmax = _mm256_blendv_ps(vmax, vz, gt);
        vidx = _mm256_blendv_epi8(vidx, vcur, _mm256_castps_si256(gt));
        vcur = _mm256_add_epi32(vcur, vstep);
        i += 8;
    }

    let mut max_arr = [0.0f32; 8];
    let mut idx_arr = [0u32; 8];
    _mm256_storeu_ps(max_arr.as_mut_ptr(), vmax);
    _mm256_storeu_si256(idx_arr.as_mut_ptr() as *mut __m256i, vidx);

    let mut best_val = -1.0f32;
    let mut best_idx = 0usize;
    for lane in 0..8 {
        let v = max_arr[lane];
        let idx = idx_arr[lane] as usize;
        if v > best_val || (v == best_val && idx < best_idx) {
            best_val = v;
            best_idx = idx;
        }
    }
    while i < n {
        let re = *x.add(i * 2);
        let im = *x.add(i * 2 + 1);
        let z = (re * re + im * im) * scale * *w.add(i);
        if z > best_val {
            best_val = z;
            best_idx = i;
        }
        i += 1;
    }
    (best_val, best_idx)
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn norm_sqr_weighted_argmax_c32_neon(
    x: *const f32,
    w: *const f32,
    scale: f32,
    n: usize,
) -> (f32, usize) {
    use std::arch::aarch64::*;
    let vscale = vdupq_n_f32(scale);
    let mut vmax = vdupq_n_f32(-1.0f32);
    let mut vidx = vdupq_n_u32(0);
    let mut vcur = vld1q_u32([0u32, 1, 2, 3].as_ptr());
    let vstep = vdupq_n_u32(4);

    let mut i = 0usize;
    while i + 4 <= n {
        let c = vld2q_f32(x.add(i * 2));
        let nsq = vfmaq_f32(vmulq_f32(c.0, c.0), c.1, c.1);
        let vw = vld1q_f32(w.add(i));
        let vz = vmulq_f32(vmulq_f32(nsq, vscale), vw);
        let gt = vcgtq_f32(vz, vmax);
        vmax = vbslq_f32(gt, vz, vmax);
        vidx = vbslq_u32(gt, vcur, vidx);
        vcur = vaddq_u32(vcur, vstep);
        i += 4;
    }

    let mut max_arr = [0.0f32; 4];
    let mut idx_arr = [0u32; 4];
    vst1q_f32(max_arr.as_mut_ptr(), vmax);
    vst1q_u32(idx_arr.as_mut_ptr(), vidx);
    let mut best_val = -1.0f32;
    let mut best_idx = 0usize;
    for lane in 0..4 {
        let v = max_arr[lane];
        let idx = idx_arr[lane] as usize;
        if v > best_val || (v == best_val && idx < best_idx) {
            best_val = v;
            best_idx = idx;
        }
    }
    while i < n {
        let re = *x.add(i * 2);
        let im = *x.add(i * 2 + 1);
        let z = (re * re + im * im) * scale * *w.add(i);
        if z > best_val {
            best_val = z;
            best_idx = i;
        }
        i += 1;
    }
    (best_val, best_idx)
}

/// Scalar reference: `acc[i] += (x[i].re^2 + x[i].im^2) * w[i]`.
#[inline]
pub fn norm_sqr_weighted_acc_c32_scalar(x: &[Complex32], w: &[f32], acc: &mut [f32]) {
    let n = x.len().min(w.len()).min(acc.len());
    for i in 0..n {
        let c = x[i];
        acc[i] += (c.re * c.re + c.im * c.im) * w[i];
    }
}

/// Compute `acc[i] += (x[i].re^2 + x[i].im^2) * w[i]`.
#[inline]
pub fn norm_sqr_weighted_acc_c32(x: &[Complex32], w: &[f32], acc: &mut [f32]) {
    let n = x.len().min(w.len()).min(acc.len());
    #[cfg(target_arch = "x86_64")]
    if n >= 8 && has_avx2_fma() {
        // SAFETY: `has_avx2_fma()` verified AVX2 + FMA; slices have length >= `n`.
        unsafe {
            norm_sqr_weighted_acc_c32_avx2(
                x.as_ptr() as *const f32,
                w.as_ptr(),
                acc.as_mut_ptr(),
                n,
            );
        }
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if n >= 4 && simd_enabled() {
        // SAFETY: NEON mandatory on aarch64.
        unsafe {
            norm_sqr_weighted_acc_c32_neon(
                x.as_ptr() as *const f32,
                w.as_ptr(),
                acc.as_mut_ptr(),
                n,
            );
        }
        return;
    }
    norm_sqr_weighted_acc_c32_scalar(&x[..n], &w[..n], &mut acc[..n]);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn norm_sqr_weighted_acc_c32_avx2(
    x: *const f32,
    w: *const f32,
    acc: *mut f32,
    n: usize,
) {
    use std::arch::x86_64::*;
    let mut i = 0usize;
    while i + 8 <= n {
        let c0 = _mm256_loadu_ps(x.add(i * 2));
        let c1 = _mm256_loadu_ps(x.add(i * 2 + 8));
        let h = _mm256_hadd_ps(_mm256_mul_ps(c0, c0), _mm256_mul_ps(c1, c1));
        let nsq = _mm256_castpd_ps(_mm256_permute4x64_pd(_mm256_castps_pd(h), 0xD8));
        let vw = _mm256_loadu_ps(w.add(i));
        let va = _mm256_loadu_ps(acc.add(i));
        let res = _mm256_fmadd_ps(nsq, vw, va);
        _mm256_storeu_ps(acc.add(i), res);
        i += 8;
    }
    while i < n {
        let re = *x.add(i * 2);
        let im = *x.add(i * 2 + 1);
        *acc.add(i) += (re * re + im * im) * *w.add(i);
        i += 1;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn norm_sqr_weighted_acc_c32_neon(
    x: *const f32,
    w: *const f32,
    acc: *mut f32,
    n: usize,
) {
    use std::arch::aarch64::*;
    let mut i = 0usize;
    while i + 4 <= n {
        let c = vld2q_f32(x.add(i * 2));
        let nsq = vfmaq_f32(vmulq_f32(c.0, c.0), c.1, c.1);
        let vw = vld1q_f32(w.add(i));
        let va = vld1q_f32(acc.add(i));
        vst1q_f32(acc.add(i), vfmaq_f32(va, nsq, vw));
        i += 4;
    }
    while i < n {
        let re = *x.add(i * 2);
        let im = *x.add(i * 2 + 1);
        *acc.add(i) += (re * re + im * im) * *w.add(i);
        i += 1;
    }
}

// ============================================================================
// 3. Complex64 kernels (FIR convolution, TV-MMSE linalg, frequency shift)
// ============================================================================

/// Scalar reference: `y[i] += scale * x[i]` for real `scale` and `Complex64` slices.
#[inline]
pub fn c64_real_axpy_scalar(scale: f64, x: &[Complex64], y: &mut [Complex64]) {
    let n = x.len().min(y.len());
    for i in 0..n {
        y[i].re += scale * x[i].re;
        y[i].im += scale * x[i].im;
    }
}

/// Compute `y[i] += scale * x[i]` for real `scale` and `Complex64` slices.
#[inline]
pub fn c64_real_axpy(scale: f64, x: &[Complex64], y: &mut [Complex64]) {
    let n = x.len().min(y.len());
    // No zero-`scale` shortcut: `0 * Inf` and `0 * NaN` must still poison `y` exactly like the
    // scalar loops this replaces (NaN parity).
    if n == 0 {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if n >= 4 && has_avx2_fma() {
        // SAFETY: `Complex64` is 2 contiguous `f64`s (`2 * n` f64 elements).
        unsafe {
            c64_real_axpy_avx2(scale, x.as_ptr() as *const f64, y.as_mut_ptr() as *mut f64, n * 2);
        }
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if n >= 2 && simd_enabled() {
        // SAFETY: NEON mandatory on aarch64.
        unsafe {
            c64_real_axpy_neon(scale, x.as_ptr() as *const f64, y.as_mut_ptr() as *mut f64, n * 2);
        }
        return;
    }
    c64_real_axpy_scalar(scale, &x[..n], &mut y[..n]);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn c64_real_axpy_avx2(scale: f64, x: *const f64, y: *mut f64, nf64: usize) {
    use std::arch::x86_64::*;
    let vs = _mm256_set1_pd(scale);
    let mut i = 0usize;
    while i + 8 <= nf64 {
        let vx0 = _mm256_loadu_pd(x.add(i));
        let vy0 = _mm256_loadu_pd(y.add(i));
        _mm256_storeu_pd(y.add(i), _mm256_fmadd_pd(vs, vx0, vy0));
        let vx1 = _mm256_loadu_pd(x.add(i + 4));
        let vy1 = _mm256_loadu_pd(y.add(i + 4));
        _mm256_storeu_pd(y.add(i + 4), _mm256_fmadd_pd(vs, vx1, vy1));
        i += 8;
    }
    while i + 4 <= nf64 {
        let vx = _mm256_loadu_pd(x.add(i));
        let vy = _mm256_loadu_pd(y.add(i));
        _mm256_storeu_pd(y.add(i), _mm256_fmadd_pd(vs, vx, vy));
        i += 4;
    }
    while i < nf64 {
        *y.add(i) += scale * *x.add(i);
        i += 1;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn c64_real_axpy_neon(scale: f64, x: *const f64, y: *mut f64, nf64: usize) {
    use std::arch::aarch64::*;
    let vs = vdupq_n_f64(scale);
    let mut i = 0usize;
    while i + 4 <= nf64 {
        let r0 = vfmaq_f64(vld1q_f64(y.add(i)), vs, vld1q_f64(x.add(i)));
        vst1q_f64(y.add(i), r0);
        let r1 = vfmaq_f64(vld1q_f64(y.add(i + 2)), vs, vld1q_f64(x.add(i + 2)));
        vst1q_f64(y.add(i + 2), r1);
        i += 4;
    }
    while i + 2 <= nf64 {
        let r0 = vfmaq_f64(vld1q_f64(y.add(i)), vs, vld1q_f64(x.add(i)));
        vst1q_f64(y.add(i), r0);
        i += 2;
    }
    while i < nf64 {
        *y.add(i) += scale * *x.add(i);
        i += 1;
    }
}

/// Scalar reference: `y[i] += a * x[i]` for complex `a` and `Complex64` slices.
#[inline]
pub fn c64_axpy_scalar(a: Complex64, x: &[Complex64], y: &mut [Complex64]) {
    let n = x.len().min(y.len());
    for i in 0..n {
        y[i] += a * x[i];
    }
}

/// Compute `y[i] += a * x[i]` for complex `a` and `Complex64` slices (used in `linalg::matmul`).
#[inline]
pub fn c64_axpy(a: Complex64, x: &[Complex64], y: &mut [Complex64]) {
    let n = x.len().min(y.len());
    // No zero-`a` shortcut (NaN parity with the scalar loop, see `c64_real_axpy`).
    if n == 0 {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if n >= 2 && has_avx2_fma() {
        // SAFETY: `has_avx2_fma()` verified AVX2 + FMA; `Complex64` is 2 contiguous `f64`s.
        unsafe {
            c64_axpy_avx2(a, x.as_ptr() as *const f64, y.as_mut_ptr() as *mut f64, n);
        }
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if n >= 2 && simd_enabled() {
        // SAFETY: NEON mandatory on aarch64.
        unsafe {
            c64_axpy_neon(a, x.as_ptr() as *const f64, y.as_mut_ptr() as *mut f64, n);
        }
        return;
    }
    c64_axpy_scalar(a, &x[..n], &mut y[..n]);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn c64_axpy_avx2(a: Complex64, x: *const f64, y: *mut f64, n: usize) {
    use std::arch::x86_64::*;
    let var = _mm256_set1_pd(a.re);
    let vai = _mm256_set1_pd(a.im);
    let mut i = 0usize;
    while i + 2 <= n {
        let off = i * 2;
        let vx = _mm256_loadu_pd(x.add(off)); // [xr0, xi0, xr1, xi1]
        let vy = _mm256_loadu_pd(y.add(off));
        let vx_swap = _mm256_permute_pd(vx, 0b0101); // [xi0, xr0, xi1, xr1]
        let prod = _mm256_mul_pd(vai, vx_swap); // [ai*xi, ai*xr, ...]
        let term = _mm256_fmaddsub_pd(var, vx, prod); // [ar*xr - ai*xi, ar*xi + ai*xr, ...]
        _mm256_storeu_pd(y.add(off), _mm256_add_pd(vy, term));
        i += 2;
    }
    while i < n {
        let xr = *x.add(i * 2);
        let xi = *x.add(i * 2 + 1);
        *y.add(i * 2) += a.re * xr - a.im * xi;
        *y.add(i * 2 + 1) += a.re * xi + a.im * xr;
        i += 1;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn c64_axpy_neon(a: Complex64, x: *const f64, y: *mut f64, n: usize) {
    use std::arch::aarch64::*;
    let var = vdupq_n_f64(a.re);
    let vai = vdupq_n_f64(a.im);
    let mut i = 0usize;
    while i + 2 <= n {
        let off = i * 2;
        let vx = vld2q_f64(x.add(off));
        let vy = vld2q_f64(y.add(off));
        let re = vfmsq_f64(vfmaq_f64(vy.0, var, vx.0), vai, vx.1);
        let im = vfmaq_f64(vfmaq_f64(vy.1, var, vx.1), vai, vx.0);
        vst2q_f64(y.add(off), float64x2x2_t(re, im));
        i += 2;
    }
    while i < n {
        let xr = *x.add(i * 2);
        let xi = *x.add(i * 2 + 1);
        *y.add(i * 2) += a.re * xr - a.im * xi;
        *y.add(i * 2 + 1) += a.re * xi + a.im * xr;
        i += 1;
    }
}

/// Scalar reference: `sum(a[i] * b[i])`.
#[inline]
pub fn c64_dot_scalar(a: &[Complex64], b: &[Complex64]) -> Complex64 {
    let n = a.len().min(b.len());
    let mut acc = Complex64::new(0.0, 0.0);
    for i in 0..n {
        acc += a[i] * b[i];
    }
    acc
}

/// Compute `sum(a[i] * b[i])` over `Complex64` slices (used in `linalg::matvec`).
#[inline]
pub fn c64_dot(a: &[Complex64], b: &[Complex64]) -> Complex64 {
    let n = a.len().min(b.len());
    #[cfg(target_arch = "x86_64")]
    if n >= 4 && has_avx2_fma() {
        // SAFETY: `has_avx2_fma()` verified AVX2 + FMA; slices have length >= `n`.
        return unsafe { c64_dot_avx2(a.as_ptr() as *const f64, b.as_ptr() as *const f64, n) };
    }
    #[cfg(target_arch = "aarch64")]
    if n >= 2 && simd_enabled() {
        // SAFETY: NEON mandatory on aarch64.
        return unsafe { c64_dot_neon(a.as_ptr() as *const f64, b.as_ptr() as *const f64, n) };
    }
    c64_dot_scalar(&a[..n], &b[..n])
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn c64_dot_avx2(a: *const f64, b: *const f64, n: usize) -> Complex64 {
    use std::arch::x86_64::*;
    let mut acc = _mm256_setzero_pd();
    let mut i = 0usize;
    while i + 2 <= n {
        let off = i * 2;
        let va = _mm256_loadu_pd(a.add(off)); // [ar0, ai0, ar1, ai1]
        let vb = _mm256_loadu_pd(b.add(off)); // [br0, bi0, br1, bi1]
        let ar = _mm256_movedup_pd(va); // [ar0, ar0, ar1, ar1]
        let ai = _mm256_permute_pd(va, 0b1111); // [ai0, ai0, ai1, ai1]
        let vb_swap = _mm256_permute_pd(vb, 0b0101); // [bi0, br0, bi1, br1]
        let term = _mm256_fmaddsub_pd(ar, vb, _mm256_mul_pd(ai, vb_swap));
        acc = _mm256_add_pd(acc, term);
        i += 2;
    }
    let hi = _mm256_extractf128_pd(acc, 1);
    let lo = _mm256_castpd256_pd128(acc);
    let sum = _mm_add_pd(lo, hi);
    let mut out = [0.0f64; 2];
    _mm_storeu_pd(out.as_mut_ptr(), sum);
    let mut re = out[0];
    let mut im = out[1];
    while i < n {
        let ar = *a.add(i * 2);
        let ai = *a.add(i * 2 + 1);
        let br = *b.add(i * 2);
        let bi = *b.add(i * 2 + 1);
        re += ar * br - ai * bi;
        im += ar * bi + ai * br;
        i += 1;
    }
    Complex64::new(re, im)
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn c64_dot_neon(a: *const f64, b: *const f64, n: usize) -> Complex64 {
    use std::arch::aarch64::*;
    let mut acc_re = vdupq_n_f64(0.0);
    let mut acc_im = vdupq_n_f64(0.0);
    let mut i = 0usize;
    while i + 2 <= n {
        let off = i * 2;
        let va = vld2q_f64(a.add(off));
        let vb = vld2q_f64(b.add(off));
        acc_re = vfmsq_f64(vfmaq_f64(acc_re, va.0, vb.0), va.1, vb.1);
        acc_im = vfmaq_f64(vfmaq_f64(acc_im, va.0, vb.1), va.1, vb.0);
        i += 2;
    }
    let mut re = vgetq_lane_f64(acc_re, 0) + vgetq_lane_f64(acc_re, 1);
    let mut im = vgetq_lane_f64(acc_im, 0) + vgetq_lane_f64(acc_im, 1);
    while i < n {
        let ar = *a.add(i * 2);
        let ai = *a.add(i * 2 + 1);
        let br = *b.add(i * 2);
        let bi = *b.add(i * 2 + 1);
        re += ar * br - ai * bi;
        im += ar * bi + ai * br;
        i += 1;
    }
    Complex64::new(re, im)
}

/// Scalar reference: `sum(a[i] * b[i].conj())`.
#[inline]
pub fn c64_dot_conj_b_scalar(a: &[Complex64], b: &[Complex64]) -> Complex64 {
    let n = a.len().min(b.len());
    let mut acc = Complex64::new(0.0, 0.0);
    for i in 0..n {
        acc += a[i] * b[i].conj();
    }
    acc
}

/// Compute `sum(a[i] * b[i].conj())` (used in `linalg::cholesky_hpd`).
#[inline]
pub fn c64_dot_conj_b(a: &[Complex64], b: &[Complex64]) -> Complex64 {
    let n = a.len().min(b.len());
    #[cfg(target_arch = "x86_64")]
    if n >= 4 && has_avx2_fma() {
        // SAFETY: `has_avx2_fma()` verified AVX2 + FMA; slices have length >= `n`.
        return unsafe {
            c64_dot_conj_b_avx2(a.as_ptr() as *const f64, b.as_ptr() as *const f64, n)
        };
    }
    #[cfg(target_arch = "aarch64")]
    if n >= 2 && simd_enabled() {
        // SAFETY: NEON mandatory on aarch64.
        return unsafe {
            c64_dot_conj_b_neon(a.as_ptr() as *const f64, b.as_ptr() as *const f64, n)
        };
    }
    c64_dot_conj_b_scalar(&a[..n], &b[..n])
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn c64_dot_conj_b_avx2(a: *const f64, b: *const f64, n: usize) -> Complex64 {
    use std::arch::x86_64::*;
    // a * conj(b) = (ar*br + ai*bi) + j*(ai*br - ar*bi).
    // Conjugating `b` per element before `fmaddsub` cancels `ai*br - ar*bi` inside each pair
    // rather than accumulating both signs separately across the whole vector.
    let conj_mask = _mm256_setr_pd(0.0, -0.0, 0.0, -0.0);
    let mut acc = _mm256_setzero_pd();
    let mut i = 0usize;
    while i + 2 <= n {
        let off = i * 2;
        let va = _mm256_loadu_pd(a.add(off)); // [ar0, ai0, ar1, ai1]
        let vb = _mm256_loadu_pd(b.add(off)); // [br0, bi0, br1, bi1]
        let vb_c = _mm256_xor_pd(vb, conj_mask); // [br0, -bi0, br1, -bi1]
        let ar = _mm256_movedup_pd(va); // [ar0, ar0, ar1, ar1]
        let ai = _mm256_permute_pd(va, 0b1111); // [ai0, ai0, ai1, ai1]
        let vb_c_swap = _mm256_permute_pd(vb_c, 0b0101); // [-bi0, br0, -bi1, br1]
        let prod = _mm256_mul_pd(ai, vb_c_swap); // [-ai0*bi0, ai0*br0, ...]
        let term = _mm256_fmaddsub_pd(ar, vb_c, prod); // [ar*br + ai*bi, ai*br - ar*bi, ...]
        acc = _mm256_add_pd(acc, term);
        i += 2;
    }
    let hi = _mm256_extractf128_pd(acc, 1);
    let lo = _mm256_castpd256_pd128(acc);
    let sum = _mm_add_pd(lo, hi);
    let mut out = [0.0f64; 2];
    _mm_storeu_pd(out.as_mut_ptr(), sum);
    let mut re = out[0];
    let mut im = out[1];
    while i < n {
        let ar = *a.add(i * 2);
        let ai = *a.add(i * 2 + 1);
        let br = *b.add(i * 2);
        let bi = *b.add(i * 2 + 1);
        re += ar * br + ai * bi;
        im += ai * br - ar * bi;
        i += 1;
    }
    Complex64::new(re, im)
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn c64_dot_conj_b_neon(a: *const f64, b: *const f64, n: usize) -> Complex64 {
    use std::arch::aarch64::*;
    let mut acc_re = vdupq_n_f64(0.0);
    let mut acc_im = vdupq_n_f64(0.0);
    let mut i = 0usize;
    while i + 2 <= n {
        let off = i * 2;
        let va = vld2q_f64(a.add(off));
        let vb = vld2q_f64(b.add(off));
        acc_re = vfmaq_f64(vfmaq_f64(acc_re, va.0, vb.0), va.1, vb.1);
        acc_im = vfmsq_f64(vfmaq_f64(acc_im, va.1, vb.0), va.0, vb.1);
        i += 2;
    }
    let mut re = vgetq_lane_f64(acc_re, 0) + vgetq_lane_f64(acc_re, 1);
    let mut im = vgetq_lane_f64(acc_im, 0) + vgetq_lane_f64(acc_im, 1);
    while i < n {
        let ar = *a.add(i * 2);
        let ai = *a.add(i * 2 + 1);
        let br = *b.add(i * 2);
        let bi = *b.add(i * 2 + 1);
        re += ar * br + ai * bi;
        im += ai * br - ar * bi;
        i += 1;
    }
    Complex64::new(re, im)
}

/// Fast, `< 1e-13` accuracy complex frequency downshift:
/// `out[i] = input[i] * exp(-j * 2 * pi * (freq_hz / fs_hz) * i)`.
///
/// Uses an exact `sin_cos` anchor every 128 samples and a vectorizable complex oscillator recurrence
/// inside each block, eliminating >99% of transcendental `sin_cos()` calls on streaming baseband.
pub fn c64_freq_shift(input: &[Complex64], freq_hz: f64, fs_hz: f64) -> Vec<Complex64> {
    let n = input.len();
    if n == 0 {
        return Vec::new();
    }
    if freq_hz.abs() < 1e-15 {
        return input.to_vec();
    }
    let w = -2.0 * PI * freq_hz / fs_hz;
    let mut out = vec![Complex64::new(0.0, 0.0); n];
    const BLOCK: usize = 128;
    let mut osc = [Complex64::new(0.0, 0.0); BLOCK];
    let (s_step, c_step) = w.sin_cos();
    let step = Complex64::new(c_step, s_step);

    let mut base = 0usize;
    while base < n {
        let len = (n - base).min(BLOCK);
        let ang0 = w * (base as f64);
        let (s0, c0) = ang0.sin_cos();
        let mut z = Complex64::new(c0, s0);
        for slot in &mut osc[..len] {
            *slot = z;
            z *= step;
        }
        mul_c64(&input[base..base + len], &osc[..len], &mut out[base..base + len]);
        base += len;
    }
    out
}

/// Compute `out[i] = a[i] * b[i]` over slices of `Complex64`.
#[inline]
pub fn mul_c64(a: &[Complex64], b: &[Complex64], out: &mut [Complex64]) {
    let n = a.len().min(b.len()).min(out.len());
    #[cfg(target_arch = "x86_64")]
    if n >= 2 && has_avx2_fma() {
        // SAFETY: `has_avx2_fma()` verified AVX2 + FMA; `Complex64` is 2 contiguous `f64`s.
        unsafe {
            mul_c64_avx2(
                a.as_ptr() as *const f64,
                b.as_ptr() as *const f64,
                out.as_mut_ptr() as *mut f64,
                n,
            );
        }
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if n >= 2 && simd_enabled() {
        // SAFETY: NEON mandatory on aarch64.
        unsafe {
            mul_c64_neon(
                a.as_ptr() as *const f64,
                b.as_ptr() as *const f64,
                out.as_mut_ptr() as *mut f64,
                n,
            );
        }
        return;
    }
    for i in 0..n {
        out[i] = a[i] * b[i];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn mul_c64_avx2(a: *const f64, b: *const f64, out: *mut f64, n: usize) {
    use std::arch::x86_64::*;
    let mut i = 0usize;
    while i + 2 <= n {
        let off = i * 2;
        let va = _mm256_loadu_pd(a.add(off));
        let vb = _mm256_loadu_pd(b.add(off));
        let ar = _mm256_movedup_pd(va);
        let ai = _mm256_permute_pd(va, 0b1111);
        let vb_swap = _mm256_permute_pd(vb, 0b0101);
        let res = _mm256_fmaddsub_pd(ar, vb, _mm256_mul_pd(ai, vb_swap));
        _mm256_storeu_pd(out.add(off), res);
        i += 2;
    }
    while i < n {
        let ar = *a.add(i * 2);
        let ai = *a.add(i * 2 + 1);
        let br = *b.add(i * 2);
        let bi = *b.add(i * 2 + 1);
        *out.add(i * 2) = ar * br - ai * bi;
        *out.add(i * 2 + 1) = ar * bi + ai * br;
        i += 1;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn mul_c64_neon(a: *const f64, b: *const f64, out: *mut f64, n: usize) {
    use std::arch::aarch64::*;
    let mut i = 0usize;
    while i + 2 <= n {
        let off = i * 2;
        let va = vld2q_f64(a.add(off));
        let vb = vld2q_f64(b.add(off));
        let re = vfmsq_f64(vmulq_f64(va.0, vb.0), va.1, vb.1);
        let im = vfmaq_f64(vmulq_f64(va.0, vb.1), va.1, vb.0);
        vst2q_f64(out.add(off), float64x2x2_t(re, im));
        i += 2;
    }
    while i < n {
        let ar = *a.add(i * 2);
        let ai = *a.add(i * 2 + 1);
        let br = *b.add(i * 2);
        let bi = *b.add(i * 2 + 1);
        *out.add(i * 2) = ar * br - ai * bi;
        *out.add(i * 2 + 1) = ar * bi + ai * br;
        i += 1;
    }
}

// ============================================================================
// 4. Constellation max-log squared-distance LLR demapper (m in 2..=7, order = 2^m)
// ============================================================================

/// Scalar reference for max-log demapping of one symbol (`m >= 2`, `order = 1 << m`).
#[inline]
pub fn demap_symbol_max_log_scalar(
    y: Complex64,
    inv_nv: f64,
    pts_re: &[f64],
    pts_im: &[f64],
    m: usize,
    llr_clip: f64,
    out_llrs: &mut [f64],
) {
    let order = 1usize << m;
    let mut min0 = [f64::INFINITY; 8];
    let mut min1 = [f64::INFINITY; 8];
    for k in 0..order {
        let dr = y.re - pts_re[k];
        let di = y.im - pts_im[k];
        let d2 = dr * dr + di * di;
        for b in 0..m {
            if ((k >> (m - 1 - b)) & 1) == 0 {
                if d2 < min0[b] {
                    min0[b] = d2;
                }
            } else if d2 < min1[b] {
                min1[b] = d2;
            }
        }
    }
    for b in 0..m {
        // max(-d2_0 / nv) - max(-d2_1 / nv) = (min1 - min0) / nv
        let mut val = (min1[b] - min0[b]) * inv_nv;
        if llr_clip > 0.0 {
            val = val.clamp(-llr_clip, llr_clip);
        }
        out_llrs[b] = val;
    }
}

/// Demap a slice of complex symbols to max-log bit LLRs (`m` in `1..=8`, `order = 1 << m`).
pub fn demap_batch_max_log(
    symbols: &[Complex64],
    noise_var: &[f64],
    pts_re: &[f64],
    pts_im: &[f64],
    m: usize,
    llr_clip: f64,
    out_llrs: &mut [f64],
) {
    assert!((1..=8).contains(&m), "invalid constellation bit width {m}");
    let order = 1usize << m;
    assert!(
        pts_re.len() >= order && pts_im.len() >= order,
        "constellation point slices must have length >= {order}"
    );
    assert_eq!(symbols.len(), noise_var.len());
    assert!(
        out_llrs.len() >= symbols.len().saturating_mul(m),
        "out_llrs too short for {} symbols * {m} bits",
        symbols.len()
    );

    #[cfg(target_arch = "x86_64")]
    if (2..=7).contains(&m) && has_avx2_fma() {
        // SAFETY: runtime asserts above guarantee `pts_re/pts_im` have >= `order = 1 << m`
        // elements (multiple of 4) and `out_llrs` has >= `symbols.len() * m` elements.
        unsafe {
            demap_batch_max_log_avx2(symbols, noise_var, pts_re, pts_im, m, llr_clip, out_llrs);
        }
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if (2..=7).contains(&m) && simd_enabled() {
        // SAFETY: NEON mandatory on aarch64; runtime asserts above guarantee buffer bounds.
        unsafe {
            demap_batch_max_log_neon(symbols, noise_var, pts_re, pts_im, m, llr_clip, out_llrs);
        }
        return;
    }

    for (s, (&y, &nv)) in symbols.iter().zip(noise_var.iter()).enumerate() {
        let inv_nv = 1.0 / nv.max(1e-9);
        demap_symbol_max_log_scalar(
            y,
            inv_nv,
            pts_re,
            pts_im,
            m,
            llr_clip,
            &mut out_llrs[s * m..(s + 1) * m],
        );
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn demap_batch_max_log_avx2(
    symbols: &[Complex64],
    noise_var: &[f64],
    pts_re: &[f64],
    pts_im: &[f64],
    m: usize,
    llr_clip: f64,
    out_llrs: &mut [f64],
) {
    use std::arch::x86_64::*;
    let order = 1usize << m;
    let n_vecs = order / 4; // >= 1
    let hi_bits = m - 2; // 0..=5
    let pre_ptr = pts_re.as_ptr();
    let pim_ptr = pts_im.as_ptr();
    let vinf = _mm256_set1_pd(f64::INFINITY);

    for (s, (&y, &nv)) in symbols.iter().zip(noise_var.iter()).enumerate() {
        let inv_nv = 1.0 / nv.max(1e-9);
        let vy_re = _mm256_set1_pd(y.re);
        let vy_im = _mm256_set1_pd(y.im);

        // One SIMD accumulator for the lowest 2 bits:
        // lane 0: (b_{m-2}=0, b_{m-1}=0), lane 1: (0,1), lane 2: (1,0), lane 3: (1,1).
        let mut min_last2 = vinf;
        let mut min0_hi = [vinf; 5];
        let mut min1_hi = [vinf; 5];

        for q in 0..n_vecs {
            let k = q * 4;
            let dr = _mm256_sub_pd(vy_re, _mm256_loadu_pd(pre_ptr.add(k)));
            let di = _mm256_sub_pd(vy_im, _mm256_loadu_pd(pim_ptr.add(k)));
            let d2 = _mm256_fmadd_pd(di, di, _mm256_mul_pd(dr, dr));
            min_last2 = _mm256_min_pd(min_last2, d2);

            for b in 0..hi_bits {
                let shift = hi_bits - 1 - b;
                if ((q >> shift) & 1) == 0 {
                    min0_hi[b] = _mm256_min_pd(min0_hi[b], d2);
                } else {
                    min1_hi[b] = _mm256_min_pd(min1_hi[b], d2);
                }
            }
        }

        let dst = &mut out_llrs[s * m..(s + 1) * m];
        for b in 0..hi_bits {
            let m0 = hmin_pd_avx2(min0_hi[b]);
            let m1 = hmin_pd_avx2(min1_hi[b]);
            let mut val = (m1 - m0) * inv_nv;
            if llr_clip > 0.0 {
                val = val.clamp(-llr_clip, llr_clip);
            }
            dst[b] = val;
        }
        let mut l2 = [0.0f64; 4];
        _mm256_storeu_pd(l2.as_mut_ptr(), min_last2);
        let mut v_m2 = (l2[2].min(l2[3]) - l2[0].min(l2[1])) * inv_nv;
        let mut v_m1 = (l2[1].min(l2[3]) - l2[0].min(l2[2])) * inv_nv;
        if llr_clip > 0.0 {
            v_m2 = v_m2.clamp(-llr_clip, llr_clip);
            v_m1 = v_m1.clamp(-llr_clip, llr_clip);
        }
        dst[m - 2] = v_m2;
        dst[m - 1] = v_m1;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn demap_batch_max_log_neon(
    symbols: &[Complex64],
    noise_var: &[f64],
    pts_re: &[f64],
    pts_im: &[f64],
    m: usize,
    llr_clip: f64,
    out_llrs: &mut [f64],
) {
    use std::arch::aarch64::*;
    let order = 1usize << m;
    let n_vecs = order / 2;
    let hi_bits = m - 1;
    let pre_ptr = pts_re.as_ptr();
    let pim_ptr = pts_im.as_ptr();
    let vinf = vdupq_n_f64(f64::INFINITY);

    for (s, (&y, &nv)) in symbols.iter().zip(noise_var.iter()).enumerate() {
        let inv_nv = 1.0 / nv.max(1e-9);
        let vy_re = vdupq_n_f64(y.re);
        let vy_im = vdupq_n_f64(y.im);

        // lane 0: b_{m-1}=0, lane 1: b_{m-1}=1
        let mut min_last1 = vinf;
        let mut min0_hi = [vinf; 6];
        let mut min1_hi = [vinf; 6];

        for q in 0..n_vecs {
            let k = q * 2;
            let dr = vsubq_f64(vy_re, vld1q_f64(pre_ptr.add(k)));
            let di = vsubq_f64(vy_im, vld1q_f64(pim_ptr.add(k)));
            let d2 = vfmaq_f64(vmulq_f64(dr, dr), di, di);
            min_last1 = vminq_f64(min_last1, d2);
            for b in 0..hi_bits {
                let shift = hi_bits - 1 - b;
                if ((q >> shift) & 1) == 0 {
                    min0_hi[b] = vminq_f64(min0_hi[b], d2);
                } else {
                    min1_hi[b] = vminq_f64(min1_hi[b], d2);
                }
            }
        }

        let dst = &mut out_llrs[s * m..(s + 1) * m];
        for b in 0..hi_bits {
            let m0 = vgetq_lane_f64(min0_hi[b], 0).min(vgetq_lane_f64(min0_hi[b], 1));
            let m1 = vgetq_lane_f64(min1_hi[b], 0).min(vgetq_lane_f64(min1_hi[b], 1));
            let mut val = (m1 - m0) * inv_nv;
            if llr_clip > 0.0 {
                val = val.clamp(-llr_clip, llr_clip);
            }
            dst[b] = val;
        }
        let mut v_last = (vgetq_lane_f64(min_last1, 1) - vgetq_lane_f64(min_last1, 0)) * inv_nv;
        if llr_clip > 0.0 {
            v_last = v_last.clamp(-llr_clip, llr_clip);
        }
        dst[m - 1] = v_last;
    }
}

// ============================================================================
// 5. QC-LDPC Z=24 SIMD Normalized Min-Sum primitives
// ============================================================================

/// Update one `Z=24` check-node block in place:
/// - `v2c_block`: slice of `deg` contiguous `[f32; 24]` incoming V2C messages for this check row.
/// - `c2v_block`: slice of `deg` contiguous `[f32; 48]` outgoing C2V buffers (written to BOTH
///   `[0..24]` and `[24..48]` so rotated variable-node accumulation is a contiguous load).
#[inline]
pub(crate) fn ldpc_qc24_check_row(
    v2c_block: &[[f32; 24]],
    c2v_block: &mut [[f32; 48]],
    alpha: f32,
    clip: f32,
) {
    assert_eq!(v2c_block.len(), c2v_block.len());
    if v2c_block.is_empty() {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if has_avx2_fma() {
        // SAFETY: `has_avx2_fma()` verified AVX2 + FMA; `[f32; 24]` = 3 x 8 `f32`, `[f32; 48]` = 2 x 24 `f32`.
        unsafe {
            ldpc_qc24_check_row_avx2(v2c_block, c2v_block, alpha, clip);
        }
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if simd_enabled() {
        // SAFETY: NEON mandatory on aarch64; `[f32; 24]` = 6 x 4 `f32`.
        unsafe {
            ldpc_qc24_check_row_neon(v2c_block, c2v_block, alpha, clip);
        }
        return;
    }
    #[allow(unreachable_code)]
    ldpc_qc24_check_row_scalar(v2c_block, c2v_block, alpha, clip);
}

/// Scalar reference for one `Z=24` check-node block update.
pub(crate) fn ldpc_qc24_check_row_scalar(
    v2c_block: &[[f32; 24]],
    c2v_block: &mut [[f32; 48]],
    alpha: f32,
    clip: f32,
) {
    let deg = v2c_block.len();
    for lane in 0..24 {
        let mut tot_neg = false;
        let mut min1 = f32::INFINITY;
        let mut min2 = f32::INFINITY;
        let mut idx1 = 0usize;
        for (pos, v_arr) in v2c_block.iter().enumerate().take(deg) {
            let val = v_arr[lane];
            if val < 0.0 {
                tot_neg = !tot_neg;
            }
            let mag = val.abs();
            if mag < min1 {
                min2 = min1;
                min1 = mag;
                idx1 = pos;
            } else if mag < min2 {
                min2 = mag;
            }
        }
        let smin1 = (alpha * min1).min(clip);
        let smin2 = (alpha * min2).min(clip);
        for pos in 0..deg {
            let neg_i = v2c_block[pos][lane] < 0.0;
            let out_neg = tot_neg ^ neg_i;
            let mag = if pos == idx1 { smin2 } else { smin1 };
            let out = if out_neg { -mag } else { mag };
            c2v_block[pos][lane] = out;
            c2v_block[pos][lane + 24] = out;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn ldpc_qc24_check_row_avx2(
    v2c_block: &[[f32; 24]],
    c2v_block: &mut [[f32; 48]],
    alpha: f32,
    clip: f32,
) {
    use std::arch::x86_64::*;
    let deg = v2c_block.len();
    let vzero = _mm256_setzero_ps();
    let vinf = _mm256_set1_ps(f32::INFINITY);
    let valpha = _mm256_set1_ps(alpha);
    let vclip = _mm256_set1_ps(clip);
    let vsign = _mm256_set1_ps(-0.0f32);
    let vabs = _mm256_castsi256_ps(_mm256_set1_epi32(0x7FFF_FFFFu32 as i32));

    // Process 3 x 8 = 24 lanes.
    for chunk in 0..3 {
        let off = chunk * 8;
        let mut tot_neg = _mm256_setzero_ps();
        let mut min1 = vinf;
        let mut min2 = vinf;
        let mut idx1 = _mm256_setzero_si256();

        for (pos, v_arr) in v2c_block.iter().enumerate().take(deg) {
            let v = _mm256_loadu_ps(v_arr.as_ptr().add(off));
            let neg = _mm256_cmp_ps(v, vzero, _CMP_LT_OQ);
            tot_neg = _mm256_xor_ps(tot_neg, neg);
            let mag = _mm256_and_ps(v, vabs);
            let lt1 = _mm256_cmp_ps(mag, min1, _CMP_LT_OQ);
            let lt2 = _mm256_cmp_ps(mag, min2, _CMP_LT_OQ);
            let cand2 = _mm256_blendv_ps(min2, mag, lt2);
            min2 = _mm256_blendv_ps(cand2, min1, lt1);
            min1 = _mm256_blendv_ps(min1, mag, lt1);
            idx1 = _mm256_blendv_epi8(idx1, _mm256_set1_epi32(pos as i32), _mm256_castps_si256(lt1));
        }

        let smin1 = _mm256_min_ps(_mm256_mul_ps(valpha, min1), vclip);
        let smin2 = _mm256_min_ps(_mm256_mul_ps(valpha, min2), vclip);

        for pos in 0..deg {
            let v = _mm256_loadu_ps(v2c_block[pos].as_ptr().add(off));
            let neg_i = _mm256_cmp_ps(v, vzero, _CMP_LT_OQ);
            let out_neg = _mm256_xor_ps(tot_neg, neg_i);
            let is_idx1 = _mm256_castsi256_ps(_mm256_cmpeq_epi32(idx1, _mm256_set1_epi32(pos as i32)));
            let mag = _mm256_blendv_ps(smin1, smin2, is_idx1);
            let out = _mm256_xor_ps(mag, _mm256_and_ps(out_neg, vsign));
            let dst = c2v_block[pos].as_mut_ptr();
            _mm256_storeu_ps(dst.add(off), out);
            _mm256_storeu_ps(dst.add(off + 24), out);
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn ldpc_qc24_check_row_neon(
    v2c_block: &[[f32; 24]],
    c2v_block: &mut [[f32; 48]],
    alpha: f32,
    clip: f32,
) {
    use std::arch::aarch64::*;
    let deg = v2c_block.len();
    let vzero = vdupq_n_f32(0.0);
    let vinf = vdupq_n_f32(f32::INFINITY);
    let valpha = vdupq_n_f32(alpha);
    let vclip = vdupq_n_f32(clip);
    let vsign = vdupq_n_u32(0x8000_0000);

    for chunk in 0..6 {
        let off = chunk * 4;
        let mut tot_neg = vdupq_n_u32(0);
        let mut min1 = vinf;
        let mut min2 = vinf;
        let mut idx1 = vdupq_n_u32(0);

        for (pos, v_arr) in v2c_block.iter().enumerate().take(deg) {
            let v = vld1q_f32(v_arr.as_ptr().add(off));
            let neg = vcltq_f32(v, vzero);
            tot_neg = veorq_u32(tot_neg, neg);
            let mag = vabsq_f32(v);
            let lt1 = vcltq_f32(mag, min1);
            let lt2 = vcltq_f32(mag, min2);
            let cand2 = vbslq_f32(lt2, mag, min2);
            min2 = vbslq_f32(lt1, min1, cand2);
            min1 = vbslq_f32(lt1, mag, min1);
            idx1 = vbslq_u32(lt1, vdupq_n_u32(pos as u32), idx1);
        }

        let smin1 = vminnmq_f32(vmulq_f32(valpha, min1), vclip);
        let smin2 = vminnmq_f32(vmulq_f32(valpha, min2), vclip);

        for pos in 0..deg {
            let v = vld1q_f32(v2c_block[pos].as_ptr().add(off));
            let neg_i = vcltq_f32(v, vzero);
            let out_neg = veorq_u32(tot_neg, neg_i);
            let is_idx1 = vceqq_u32(idx1, vdupq_n_u32(pos as u32));
            let mag = vbslq_f32(is_idx1, smin2, smin1);
            let out = vreinterpretq_f32_u32(veorq_u32(
                vreinterpretq_u32_f32(mag),
                vandq_u32(out_neg, vsign),
            ));
            let dst = c2v_block[pos].as_mut_ptr();
            vst1q_f32(dst.add(off), out);
            vst1q_f32(dst.add(off + 24), out);
        }
    }
}

/// Variable-node block accumulation for `Z=24`:
/// Sums `ch_blk` + `c2v[be][inv_sh..inv_sh+24]` into `post_doubled[0..24]` and `[24..48]`,
/// returning the 24-bit hard-decision bitmask (`bit j == 1` iff `post[j] < 0.0`).
#[inline]
pub(crate) fn ldpc_qc24_var_col(
    ch_blk: &[f32; 24],
    col_edges: &[(usize, usize)],
    c2v: &[[f32; 48]],
    post_doubled: &mut [f32; 48],
) -> u32 {
    #[cfg(target_arch = "x86_64")]
    if has_avx2_fma() {
        // SAFETY: `has_avx2_fma()` verified AVX2 + FMA; each edge is bounds-checked via slice indexing.
        return unsafe { ldpc_qc24_var_col_avx2(ch_blk, col_edges, c2v, post_doubled) };
    }
    #[cfg(target_arch = "aarch64")]
    if simd_enabled() {
        // SAFETY: NEON mandatory on aarch64; each edge is bounds-checked via slice indexing.
        return unsafe { ldpc_qc24_var_col_neon(ch_blk, col_edges, c2v, post_doubled) };
    }
    #[allow(unreachable_code)]
    ldpc_qc24_var_col_scalar(ch_blk, col_edges, c2v, post_doubled)
}

pub(crate) fn ldpc_qc24_var_col_scalar(
    ch_blk: &[f32; 24],
    col_edges: &[(usize, usize)],
    c2v: &[[f32; 48]],
    post_doubled: &mut [f32; 48],
) -> u32 {
    let mut sum = *ch_blk;
    for &(be, inv_sh) in col_edges {
        let src = &c2v[be][inv_sh..inv_sh + 24];
        for j in 0..24 {
            sum[j] += src[j];
        }
    }
    let mut mask = 0u32;
    for j in 0..24 {
        let v = sum[j];
        post_doubled[j] = v;
        post_doubled[j + 24] = v;
        if v < 0.0 {
            mask |= 1u32 << j;
        }
    }
    mask
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn ldpc_qc24_var_col_avx2(
    ch_blk: &[f32; 24],
    col_edges: &[(usize, usize)],
    c2v: &[[f32; 48]],
    post_doubled: &mut [f32; 48],
) -> u32 {
    use std::arch::x86_64::*;
    let mut s0 = _mm256_loadu_ps(ch_blk.as_ptr());
    let mut s1 = _mm256_loadu_ps(ch_blk.as_ptr().add(8));
    let mut s2 = _mm256_loadu_ps(ch_blk.as_ptr().add(16));
    for &(be, inv_sh) in col_edges {
        let src = &c2v[be][inv_sh..inv_sh + 24];
        let p = src.as_ptr();
        s0 = _mm256_add_ps(s0, _mm256_loadu_ps(p));
        s1 = _mm256_add_ps(s1, _mm256_loadu_ps(p.add(8)));
        s2 = _mm256_add_ps(s2, _mm256_loadu_ps(p.add(16)));
    }
    let dst = post_doubled.as_mut_ptr();
    _mm256_storeu_ps(dst, s0);
    _mm256_storeu_ps(dst.add(8), s1);
    _mm256_storeu_ps(dst.add(16), s2);
    _mm256_storeu_ps(dst.add(24), s0);
    _mm256_storeu_ps(dst.add(32), s1);
    _mm256_storeu_ps(dst.add(40), s2);

    let vzero = _mm256_setzero_ps();
    let m0 = _mm256_movemask_ps(_mm256_cmp_ps(s0, vzero, _CMP_LT_OQ)) as u32;
    let m1 = _mm256_movemask_ps(_mm256_cmp_ps(s1, vzero, _CMP_LT_OQ)) as u32;
    let m2 = _mm256_movemask_ps(_mm256_cmp_ps(s2, vzero, _CMP_LT_OQ)) as u32;
    m0 | (m1 << 8) | (m2 << 16)
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn ldpc_qc24_var_col_neon(
    ch_blk: &[f32; 24],
    col_edges: &[(usize, usize)],
    c2v: &[[f32; 48]],
    post_doubled: &mut [f32; 48],
) -> u32 {
    use std::arch::aarch64::*;
    let mut s = [
        vld1q_f32(ch_blk.as_ptr()),
        vld1q_f32(ch_blk.as_ptr().add(4)),
        vld1q_f32(ch_blk.as_ptr().add(8)),
        vld1q_f32(ch_blk.as_ptr().add(12)),
        vld1q_f32(ch_blk.as_ptr().add(16)),
        vld1q_f32(ch_blk.as_ptr().add(20)),
    ];
    for &(be, inv_sh) in col_edges {
        let src = &c2v[be][inv_sh..inv_sh + 24];
        let p = src.as_ptr();
        for (k, sk) in s.iter_mut().enumerate() {
            *sk = vaddq_f32(*sk, vld1q_f32(p.add(k * 4)));
        }
    }
    let dst = post_doubled.as_mut_ptr();
    for (k, &sk) in s.iter().enumerate() {
        vst1q_f32(dst.add(k * 4), sk);
        vst1q_f32(dst.add(24 + k * 4), sk);
    }
    let mut mask = 0u32;
    for j in 0..24 {
        if *dst.add(j) < 0.0 {
            mask |= 1u32 << j;
        }
    }
    mask
}

/// Extrinsic V2C update for one `Z=24` block edge:
/// `v2c_out[i] = clamp(post_shifted[i] - c2v_in[i], -clip, clip)` for `i in 0..24`.
#[inline]
pub(crate) fn ldpc_qc24_extrinsic_edge(
    post_shifted: &[f32; 24],
    c2v_in: &[f32; 48],
    v2c_out: &mut [f32; 24],
    clip: f32,
) {
    #[cfg(target_arch = "x86_64")]
    if has_avx2_fma() {
        // SAFETY: `has_avx2_fma()` verified AVX2 + FMA; all inputs are fixed-size `>= 24` arrays.
        unsafe {
            ldpc_qc24_extrinsic_edge_avx2(
                post_shifted.as_ptr(),
                c2v_in.as_ptr(),
                v2c_out.as_mut_ptr(),
                clip,
            );
        }
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if simd_enabled() {
        // SAFETY: NEON mandatory on aarch64; all inputs are fixed-size `>= 24` arrays.
        unsafe {
            ldpc_qc24_extrinsic_edge_neon(
                post_shifted.as_ptr(),
                c2v_in.as_ptr(),
                v2c_out.as_mut_ptr(),
                clip,
            );
        }
        return;
    }
    #[allow(unreachable_code)]
    for i in 0..24 {
        v2c_out[i] = (post_shifted[i] - c2v_in[i]).clamp(-clip, clip);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn ldpc_qc24_extrinsic_edge_avx2(
    post_shifted: *const f32,
    c2v_in: *const f32,
    v2c_out: *mut f32,
    clip: f32,
) {
    use std::arch::x86_64::*;
    let vhi = _mm256_set1_ps(clip);
    let vlo = _mm256_set1_ps(-clip);
    for chunk in 0..3 {
        let off = chunk * 8;
        let diff = _mm256_sub_ps(_mm256_loadu_ps(post_shifted.add(off)), _mm256_loadu_ps(c2v_in.add(off)));
        // Place `diff` second so x86 VMAXPS/VMINPS preserve `NaN` identically to scalar/NEON.
        let clamped = _mm256_min_ps(vhi, _mm256_max_ps(vlo, diff));
        _mm256_storeu_ps(v2c_out.add(off), clamped);
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn ldpc_qc24_extrinsic_edge_neon(
    post_shifted: *const f32,
    c2v_in: *const f32,
    v2c_out: *mut f32,
    clip: f32,
) {
    use std::arch::aarch64::*;
    let vhi = vdupq_n_f32(clip);
    let vlo = vdupq_n_f32(-clip);
    for chunk in 0..6 {
        let off = chunk * 4;
        let diff = vsubq_f32(vld1q_f32(post_shifted.add(off)), vld1q_f32(c2v_in.add(off)));
        let clamped = vminq_f32(vmaxq_f32(diff, vlo), vhi);
        vst1q_f32(v2c_out.add(off), clamped);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lcg(u64);
    impl Lcg {
        fn next_u64(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0
        }
        fn f64_sym(&mut self) -> f64 {
            ((self.next_u64() >> 11) as f64) * (2.0 / ((1u64 << 53) as f64)) - 1.0
        }
    }

    #[test]
    fn dot_and_triple_dot_f64_match_scalar_across_lengths() {
        let mut rng = Lcg(0x1111_2222_3333_4444);
        for &n in &[0usize, 1, 2, 3, 4, 7, 8, 9, 15, 16, 33, 34, 129] {
            let a: Vec<f64> = (0..n).map(|_| rng.f64_sym()).collect();
            let b: Vec<f64> = (0..n).map(|_| rng.f64_sym()).collect();
            let c: Vec<f64> = (0..n).map(|_| rng.f64_sym()).collect();
            let w: Vec<f64> = (0..n).map(|_| rng.f64_sym()).collect();

            let got = dot_f64(&a, &b);
            let exp = dot_f64_scalar(&a, &b);
            assert!((got - exp).abs() < 1e-12, "dot n={n}: got={got} exp={exp}");

            let (ga, gb, gc) = triple_dot_f64(&w, &a, &b, &c);
            let (ea, eb, ec) = triple_dot_f64_scalar(&w, &a, &b, &c);
            assert!((ga - ea).abs() < 1e-12 && (gb - eb).abs() < 1e-12 && (gc - ec).abs() < 1e-12);
        }
    }

    #[test]
    fn c32_kernels_match_scalar_across_lengths() {
        let mut rng = Lcg(0xaaaa_bbbb_cccc_dddd);
        for &n in &[0usize, 1, 3, 4, 7, 8, 9, 15, 17, 64, 257] {
            let a: Vec<Complex32> = (0..n)
                .map(|_| Complex32::new(rng.f64_sym() as f32, rng.f64_sym() as f32))
                .collect();
            let b: Vec<Complex32> = (0..n)
                .map(|_| Complex32::new(rng.f64_sym() as f32, rng.f64_sym() as f32))
                .collect();
            let w: Vec<f32> = (0..n).map(|_| (rng.f64_sym().abs() + 0.1) as f32).collect();

            let mut out_simd = vec![Complex32::new(0.0, 0.0); n];
            let mut out_ref = vec![Complex32::new(0.0, 0.0); n];
            mul_c32(&a, &b, &mut out_simd);
            mul_c32_scalar(&a, &b, &mut out_ref);
            for i in 0..n {
                assert!((out_simd[i] - out_ref[i]).norm() < 1e-6, "mul_c32 n={n} i={i}");
            }

            let mut inp = a.clone();
            mul_c32_inplace(&mut inp, &b);
            for i in 0..n {
                assert!((inp[i] - out_ref[i]).norm() < 1e-6, "mul_c32_inplace n={n} i={i}");
            }

            let (mv, mi) = norm_sqr_weighted_argmax_c32(&a, &w, 0.37);
            let (ev, ei) = norm_sqr_weighted_argmax_c32_scalar(&a, &w, 0.37);
            assert!((mv - ev).abs() < 1e-5, "argmax n={n}: got=({mv},{mi}) exp=({ev},{ei})");
            // NEON forms |x|^2 with FMA, so a near-tie may resolve to another index whose scalar
            // value is equal within rounding; anything else is a real mismatch.
            if mi != ei {
                let c = a[mi];
                let z_mi = (c.re * c.re + c.im * c.im) * 0.37 * w[mi];
                assert!(
                    (z_mi - ev).abs() <= 1e-6 * ev.abs().max(1.0),
                    "argmax n={n}: index {mi} (scalar value {z_mi}) is not a tie with {ei} ({ev})"
                );
            }

            let mut acc_s = vec![0.25f32; n];
            let mut acc_r = vec![0.25f32; n];
            norm_sqr_weighted_acc_c32(&a, &w, &mut acc_s);
            norm_sqr_weighted_acc_c32_scalar(&a, &w, &mut acc_r);
            for i in 0..n {
                assert!((acc_s[i] - acc_r[i]).abs() < 1e-5, "acc n={n} i={i}");
            }
        }
    }

    /// A zero scale must not skip non-finite inputs (`0 * Inf = NaN`), on every backend.
    #[test]
    fn axpy_zero_scale_keeps_nan_parity() {
        for &n in &[1usize, 2, 5, 9] {
            let mut x = vec![Complex64::new(1.0, -1.0); n];
            x[n - 1] = Complex64::new(f64::INFINITY, f64::NAN);
            let mut y_real = vec![Complex64::new(0.5, 0.5); n];
            c64_real_axpy(0.0, &x, &mut y_real);
            assert!(y_real[n - 1].re.is_nan() && y_real[n - 1].im.is_nan(), "c64_real_axpy n={n}");
            if n > 1 {
                assert_eq!(y_real[0], Complex64::new(0.5, 0.5), "finite entries are unchanged");
            }
            let mut y_cplx = vec![Complex64::new(0.5, 0.5); n];
            c64_axpy(Complex64::new(0.0, 0.0), &x, &mut y_cplx);
            assert!(y_cplx[n - 1].re.is_nan() && y_cplx[n - 1].im.is_nan(), "c64_axpy n={n}");
        }
    }

    /// `OHF_SIMD=scalar` / `set_force_scalar(true)` must make every dispatcher bit-identical to
    /// its scalar reference (the switch reproducible benches rely on).
    #[test]
    fn force_scalar_is_bit_identical_to_reference() {
        struct ScalarGuard(bool);
        impl Drop for ScalarGuard {
            fn drop(&mut self) {
                set_force_scalar(!self.0);
            }
        }
        let mut rng = Lcg(0x005e_ed0f_5ca1);
        let a: Vec<f64> = (0..37).map(|_| rng.f64_sym()).collect();
        let b: Vec<f64> = (0..37).map(|_| rng.f64_sym()).collect();
        let ca: Vec<Complex64> = a.iter().zip(&b).map(|(&r, &i)| Complex64::new(r, i)).collect();
        let cb: Vec<Complex64> = b.iter().zip(&a).map(|(&r, &i)| Complex64::new(r, -i)).collect();
        let (dot, cdot, cconj, prod) = {
            let _guard = ScalarGuard(simd_enabled());
            set_force_scalar(true);
            assert_eq!(active_backend(), SimdBackend::Scalar);
            let dot = dot_f64(&a, &b);
            let cdot = c64_dot(&ca, &cb);
            let cconj = c64_dot_conj_b(&ca, &cb);
            let mut prod = vec![Complex64::new(0.0, 0.0); ca.len()];
            mul_c64(&ca, &cb, &mut prod);
            (dot, cdot, cconj, prod)
        };
        assert_eq!(dot.to_bits(), dot_f64_scalar(&a, &b).to_bits());
        assert_eq!(cdot, c64_dot_scalar(&ca, &cb));
        assert_eq!(cconj, c64_dot_conj_b_scalar(&ca, &cb));
        for i in 0..ca.len() {
            assert_eq!(prod[i], ca[i] * cb[i]);
        }
    }

    #[test]
    fn c64_kernels_and_freq_shift_match_scalar() {
        let mut rng = Lcg(0x1357_2468_9ace_bdf0);
        for &n in &[0usize, 1, 2, 3, 4, 7, 15, 129, 300] {
            let a: Vec<Complex64> = (0..n)
                .map(|_| Complex64::new(rng.f64_sym(), rng.f64_sym()))
                .collect();
            let b: Vec<Complex64> = (0..n)
                .map(|_| Complex64::new(rng.f64_sym(), rng.f64_sym()))
                .collect();
            let alpha = Complex64::new(0.73, -0.41);

            let mut ys = b.clone();
            let mut yr = b.clone();
            c64_axpy(alpha, &a, &mut ys);
            c64_axpy_scalar(alpha, &a, &mut yr);
            for i in 0..n {
                assert!((ys[i] - yr[i]).norm() < 1e-12);
            }

            let mut ys2 = b.clone();
            let mut yr2 = b.clone();
            c64_real_axpy(-0.82, &a, &mut ys2);
            c64_real_axpy_scalar(-0.82, &a, &mut yr2);
            for i in 0..n {
                assert!((ys2[i] - yr2[i]).norm() < 1e-12);
            }

            assert!((c64_dot(&a, &b) - c64_dot_scalar(&a, &b)).norm() < 1e-12);
            assert!((c64_dot_conj_b(&a, &b) - c64_dot_conj_b_scalar(&a, &b)).norm() < 1e-12);

            let shifted = c64_freq_shift(&a, 625.0, 19_200.0);
            let w = -2.0 * PI * 625.0 / 19_200.0;
            for i in 0..n {
                let (si, co) = (w * (i as f64)).sin_cos();
                let exp = a[i] * Complex64::new(co, si);
                assert!((shifted[i] - exp).norm() < 1e-12, "freq_shift n={n} i={i}");
            }
        }
    }

    #[test]
    fn demap_batch_max_log_matches_scalar_all_orders() {
        let mut rng = Lcg(0xdead_beef_cafe_babe);
        let syms: Vec<Complex64> = (0..32)
            .map(|_| Complex64::new(rng.f64_sym() * 1.5, rng.f64_sym() * 1.5))
            .collect();
        let nvs: Vec<f64> = (0..32).map(|i| 0.02 + 0.01 * (i as f64)).collect();
        for m in 2..=7 {
            let order = 1usize << m;
            let pts_re: Vec<f64> = (0..order).map(|_| rng.f64_sym()).collect();
            let pts_im: Vec<f64> = (0..order).map(|_| rng.f64_sym()).collect();
            let mut got = vec![0.0f64; syms.len() * m];
            demap_batch_max_log(&syms, &nvs, &pts_re, &pts_im, m, 20.0, &mut got);
            for (s, (&y, &nv)) in syms.iter().zip(nvs.iter()).enumerate() {
                let mut exp = vec![0.0f64; m];
                demap_symbol_max_log_scalar(y, 1.0 / nv, &pts_re, &pts_im, m, 20.0, &mut exp);
                for b in 0..m {
                    assert!(
                        (got[s * m + b] - exp[b]).abs() < 1e-12,
                        "demap m={m} s={s} b={b}: got={} exp={}",
                        got[s * m + b],
                        exp[b]
                    );
                }
            }
        }
    }

    #[test]
    fn ldpc_qc24_check_and_var_match_scalar_bit_for_bit() {
        let mut rng = Lcg(0x9876_5432_10fe_dcba);
        let deg = 7usize;
        let mut v2c = vec![[0.0f32; 24]; deg];
        for arr in &mut v2c {
            for slot in arr.iter_mut() {
                *slot = (rng.f64_sym() * 5.0) as f32;
            }
        }
        // Inject tricky edge cases: exact zeros, -0.0, deterministic tied min1 magnitudes.
        v2c[0][3] = 0.0;
        v2c[1][3] = -0.0;
        for row in v2c.iter_mut() {
            row[5] = 3.5;
        }
        v2c[2][5] = 1.25;
        v2c[4][5] = -1.25;

        let mut c2v_simd = vec![[0.0f32; 48]; deg];
        let mut c2v_ref = vec![[0.0f32; 48]; deg];
        ldpc_qc24_check_row(&v2c, &mut c2v_simd, 0.75, 20.0);
        ldpc_qc24_check_row_scalar(&v2c, &mut c2v_ref, 0.75, 20.0);
        for p in 0..deg {
            for i in 0..48 {
                assert_eq!(
                    c2v_simd[p][i].to_bits(),
                    c2v_ref[p][i].to_bits(),
                    "check_row mismatch p={p} i={i}: simd={} ref={}",
                    c2v_simd[p][i],
                    c2v_ref[p][i]
                );
            }
        }

        // deg == 0 and deg == 1 (alpha == 0.0 * INF -> NaN clamped to clip)
        let mut empty_c2v: Vec<[f32; 48]> = Vec::new();
        ldpc_qc24_check_row(&[], &mut empty_c2v, 0.75, 20.0);
        let one_v2c = vec![[1.5f32; 24]];
        let mut one_simd = vec![[0.0f32; 48]];
        let mut one_ref = vec![[0.0f32; 48]];
        ldpc_qc24_check_row(&one_v2c, &mut one_simd, 0.0, 20.0);
        ldpc_qc24_check_row_scalar(&one_v2c, &mut one_ref, 0.0, 20.0);
        for i in 0..48 {
            assert_eq!(one_simd[0][i].to_bits(), one_ref[0][i].to_bits());
        }

        let mut ch = [0.0f32; 24];
        for slot in &mut ch {
            *slot = (rng.f64_sym() * 3.0) as f32;
        }
        let col_edges = vec![(0, 0), (1, 5), (2, 13), (3, 23)];
        let mut post_simd = [0.0f32; 48];
        let mut post_ref = [0.0f32; 48];
        let mask_simd = ldpc_qc24_var_col(&ch, &col_edges, &c2v_simd, &mut post_simd);
        let mask_ref = ldpc_qc24_var_col_scalar(&ch, &col_edges, &c2v_ref, &mut post_ref);
        assert_eq!(mask_simd, mask_ref);
        for i in 0..48 {
            assert!((post_simd[i] - post_ref[i]).abs() < 1e-5);
        }

        // Direct test of ldpc_qc24_extrinsic_edge including clamping and NaN preservation
        let mut post_edge = [0.0f32; 24];
        for (i, slot) in post_edge.iter_mut().enumerate() {
            *slot = (i as f32 - 12.0) * 3.5;
        }
        post_edge[7] = f32::NAN;
        let mut c2v_in = [0.0f32; 48];
        for (i, slot) in c2v_in.iter_mut().enumerate() {
            *slot = ((i % 24) as f32 - 6.0) * 1.25;
        }
        let mut ext_out = [0.0f32; 24];
        ldpc_qc24_extrinsic_edge(&post_edge, &c2v_in, &mut ext_out, 20.0);
        assert!(ext_out[7].is_nan(), "NaN must be preserved, not turned into -clip");
        for i in 0..24 {
            if i == 7 {
                continue;
            }
            let expected = (post_edge[i] - c2v_in[i]).clamp(-20.0, 20.0);
            assert!((ext_out[i] - expected).abs() < 1e-6, "ext lane {i}");
        }
    }

    #[test]
    fn c64_dot_conj_b_avoids_imaginary_cancellation_and_mul_c64_matches_scalar() {
        let a = [
            Complex64::new(1e8, 1e8),
            Complex64::new(1.0, 0.0),
            Complex64::new(1e8, 1e8),
            Complex64::new(0.0, 1.0),
        ];
        let b = [
            Complex64::new(1e8, 1e8),
            Complex64::new(0.0, 1.0),
            Complex64::new(1e8, 1e8),
            Complex64::new(0.0, 0.0),
        ];
        let got = c64_dot_conj_b(&a, &b);
        let exp = c64_dot_conj_b_scalar(&a, &b);
        assert!(
            (got.im - exp.im).abs() < 1e-9,
            "imaginary cancellation: got={} exp={}",
            got.im,
            exp.im
        );

        let mut out = vec![Complex64::new(0.0, 0.0); 3];
        mul_c64(&a[..3], &b[..3], &mut out);
        for i in 0..3 {
            assert!((out[i] - a[i] * b[i]).norm() < 1e-6);
        }
    }
}
