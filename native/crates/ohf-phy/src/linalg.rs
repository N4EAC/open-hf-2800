//! Small zero-dependency complex linear algebra helpers (Cholesky HPD solve/inv, thin QR, UW Toeplitz).

use num_complex::Complex64;

use crate::simd::{c64_axpy, c64_dot, c64_dot_conj_b};
use crate::tables::zadoff_chu_sequence;

/// Build ISI-free UW Toeplitz convolution matrix `U` (`n_obs x n_taps`, row-major) and `n_start`.
pub fn uw_toeplitz_matrix(
    uw_len: usize,
    l_pre: usize,
    l_post: usize,
    root: usize,
) -> (Vec<Complex64>, usize, usize, usize) {
    let u = zadoff_chu_sequence(uw_len, root);
    let n_start = l_post;
    let n_end = uw_len - l_pre;
    let n_obs = n_end - n_start;
    let n_taps = l_pre + l_post + 1;
    assert!(n_obs >= n_taps);

    let mut mat = vec![Complex64::new(0.0, 0.0); n_obs * n_taps];
    for row in 0..n_obs {
        let n = (n_start + row) as isize;
        for col in 0..n_taps {
            let lag = (col as isize) - (l_pre as isize);
            mat[row * n_taps + col] = u[(n - lag) as usize];
        }
    }
    (mat, n_obs, n_taps, n_start)
}

/// Matrix multiply `C = A * B` (`m x k` times `k x n` -> `m x n`, row-major).
pub fn matmul(a: &[Complex64], b: &[Complex64], m: usize, k: usize, n: usize) -> Vec<Complex64> {
    let mut c = vec![Complex64::new(0.0, 0.0); m * n];
    for i in 0..m {
        let c_row = &mut c[i * n..(i + 1) * n];
        for p in 0..k {
            let a_ip = a[i * k + p];
            let b_row = &b[p * n..(p + 1) * n];
            c64_axpy(a_ip, b_row, c_row);
        }
    }
    c
}

/// Matrix-vector multiply `y = A * x` (`m x n` times `n` -> `m`).
pub fn matvec(a: &[Complex64], x: &[Complex64], m: usize, n: usize) -> Vec<Complex64> {
    let mut y = vec![Complex64::new(0.0, 0.0); m];
    for i in 0..m {
        let row = &a[i * n..(i + 1) * n];
        y[i] = c64_dot(row, &x[..n]);
    }
    y
}

/// Hermitian conjugate `A^H` (`m x n` -> `n x m`, row-major).
pub fn mat_conj_t(a: &[Complex64], m: usize, n: usize) -> Vec<Complex64> {
    let mut out = vec![Complex64::new(0.0, 0.0); n * m];
    for i in 0..m {
        for j in 0..n {
            out[j * m + i] = a[i * n + j].conj();
        }
    }
    out
}

/// Cholesky factorization `A = L * L^H` of an `n x n` Hermitian positive-definite matrix (lower triangular `L`).
pub fn cholesky_hpd(a: &[Complex64], n: usize) -> Vec<Complex64> {
    let mut l = vec![Complex64::new(0.0, 0.0); n * n];
    for i in 0..n {
        for j in 0..=i {
            let dot = if j > 0 {
                c64_dot_conj_b(&l[i * n..i * n + j], &l[j * n..j * n + j])
            } else {
                Complex64::new(0.0, 0.0)
            };
            let sum = a[i * n + j] - dot;
            if i == j {
                let diag = sum.re.max(1e-15).sqrt();
                l[i * n + i] = Complex64::new(diag, 0.0);
            } else {
                let l_jj = l[j * n + j].re.max(1e-15);
                l[i * n + j] = sum / l_jj;
            }
        }
    }
    l
}

/// Solve `L * L^H * X = B` given lower-triangular Cholesky factor `L` (`n x n`) and `B` (`n x nrhs`, row-major).
pub fn cholesky_solve_multi(l: &[Complex64], n: usize, b: &[Complex64], nrhs: usize) -> Vec<Complex64> {
    let mut x = b.to_vec();
    // Forward substitution: L * Y = B
    for i in 0..n {
        let l_ii = l[i * n + i].re.max(1e-15);
        for col in 0..nrhs {
            let mut sum = x[i * nrhs + col];
            for k in 0..i {
                sum -= l[i * n + k] * x[k * nrhs + col];
            }
            x[i * nrhs + col] = sum / l_ii;
        }
    }
    // Backward substitution: L^H * X = Y
    for i in (0..n).rev() {
        let l_ii = l[i * n + i].re.max(1e-15);
        for col in 0..nrhs {
            let mut sum = x[i * nrhs + col];
            for k in (i + 1)..n {
                sum -= l[k * n + i].conj() * x[k * nrhs + col];
            }
            x[i * nrhs + col] = sum / l_ii;
        }
    }
    x
}

/// Solve `A * X = B` for Hermitian positive-definite `A` (`n x n`) and `B` (`n x nrhs`).
pub fn solve_hpd_multi(a: &[Complex64], n: usize, b: &[Complex64], nrhs: usize) -> Vec<Complex64> {
    let l = cholesky_hpd(a, n);
    cholesky_solve_multi(&l, n, b, nrhs)
}

/// Invert an `n x n` Hermitian positive-definite matrix `A` via Cholesky.
pub fn invert_hpd(a: &[Complex64], n: usize) -> Vec<Complex64> {
    let mut eye = vec![Complex64::new(0.0, 0.0); n * n];
    for i in 0..n {
        eye[i * n + i] = Complex64::new(1.0, 0.0);
    }
    solve_hpd_multi(a, n, &eye, n)
}

/// Thin orthonormal column basis `Q` (`m x n`, row-major) via 2-pass Modified Gram-Schmidt.
pub fn thin_qr_q(a: &[Complex64], m: usize, n: usize) -> Vec<Complex64> {
    let mut q = a.to_vec();
    for j in 0..n {
        // Two passes of MGS for numerical stability
        for _ in 0..2 {
            for k in 0..j {
                let mut dot = Complex64::new(0.0, 0.0);
                for i in 0..m {
                    dot += q[i * n + k].conj() * q[i * n + j];
                }
                for i in 0..m {
                    let q_ik = q[i * n + k];
                    q[i * n + j] -= dot * q_ik;
                }
            }
        }
        let mut norm2 = 0.0f64;
        for i in 0..m {
            norm2 += q[i * n + j].norm_sqr();
        }
        let inv = if norm2 > 1e-30 {
            1.0 / norm2.sqrt()
        } else {
            0.0
        };
        for i in 0..m {
            q[i * n + j] *= inv;
        }
    }
    q
}

/// Least-squares solve `min ||B * c - y||_2` for tall `B` (`m x n`, small `n`) via normal equations.
pub fn solve_ls_complex(b: &[Complex64], m: usize, n: usize, y: &[Complex64]) -> Vec<Complex64> {
    let bh = mat_conj_t(b, m, n);
    let mut gram = matmul(&bh, b, n, m, n);
    let mut max_diag = 0.0f64;
    for i in 0..n {
        max_diag = max_diag.max(gram[i * n + i].re);
    }
    let ridge = (max_diag * 1e-12).max(1e-15);
    for i in 0..n {
        gram[i * n + i].re += ridge;
    }
    let rhs = matvec(&bh, y, n, m);
    solve_hpd_multi(&gram, n, &rhs, 1)
}

/// Sample matched-filtered 19.2 kHz baseband at exact fractional symbol instants via 4-point Catmull-Rom.
pub fn sample_symbols_fractional(
    mf_bb: &[Complex64],
    start_sample: f64,
    n_symbols: usize,
    sps: usize,
) -> Vec<Complex64> {
    let n = mf_bb.len();
    if n == 0 || n_symbols == 0 {
        return Vec::new();
    }
    let max_idx = (n - 1) as isize;
    let sps_f = sps as f64;
    let mut out = Vec::with_capacity(n_symbols);
    for s in 0..n_symbols {
        let t = start_sample + (s as f64) * sps_f;
        let k0 = t.floor() as isize;
        let f = t - (k0 as f64);
        let f2 = f * f;
        let f3 = f2 * f;

        let p0 = mf_bb[(k0 - 1).clamp(0, max_idx) as usize];
        let p1 = mf_bb[k0.clamp(0, max_idx) as usize];
        let p2 = mf_bb[(k0 + 1).clamp(0, max_idx) as usize];
        let p3 = mf_bb[(k0 + 2).clamp(0, max_idx) as usize];

        let val = ((p1 * 2.0)
            + (-p0 + p2) * f
            + (p0 * 2.0 - p1 * 5.0 + p2 * 4.0 - p3) * f2
            + (-p0 + p1 * 3.0 - p2 * 3.0 + p3) * f3)
            * 0.5;
        out.push(val);
    }
    out
}

/// Compute median of a float slice (sorts a copy).
pub fn median_f64(vals: &[f64]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    let mut s = vals.to_vec();
    s.sort_by(f64::total_cmp);
    let n = s.len();
    if n % 2 == 1 {
        s[n / 2]
    } else {
        0.5 * (s[n / 2 - 1] + s[n / 2])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hpd_invert_and_solve_match_identity() {
        // Build a non-trivial 4x4 Hermitian positive-definite matrix A = B^H B + 0.5 I
        let b = [
            Complex64::new(1.0, 0.2), Complex64::new(-0.3, 0.7), Complex64::new(0.4, -0.1), Complex64::new(0.2, 0.5),
            Complex64::new(0.5, -0.4), Complex64::new(1.2, 0.1), Complex64::new(-0.6, 0.3), Complex64::new(0.1, -0.2),
            Complex64::new(-0.2, 0.8), Complex64::new(0.4, -0.5), Complex64::new(1.1, 0.2), Complex64::new(-0.3, 0.6),
            Complex64::new(0.3, 0.1), Complex64::new(-0.2, 0.4), Complex64::new(0.5, -0.7), Complex64::new(1.3, -0.1),
        ];
        let bh = mat_conj_t(&b, 4, 4);
        let mut a = matmul(&bh, &b, 4, 4, 4);
        for i in 0..4 {
            a[i * 4 + i].re += 0.5;
        }
        let a_inv = invert_hpd(&a, 4);
        let prod = matmul(&a, &a_inv, 4, 4, 4);
        for i in 0..4 {
            for j in 0..4 {
                let target = if i == j {
                    Complex64::new(1.0, 0.0)
                } else {
                    Complex64::new(0.0, 0.0)
                };
                assert!((prod[i * 4 + j] - target).norm() < 1e-12);
            }
        }

        // Verify solve_hpd_multi recovers exact X in A * X = Y for 2 RHS columns
        let x_true = [
            Complex64::new(1.5, -0.5), Complex64::new(-2.0, 0.3),
            Complex64::new(-0.7, 1.2), Complex64::new(0.4, -1.1),
            Complex64::new(2.1, 0.8), Complex64::new(1.0, 1.0),
            Complex64::new(-1.3, -0.9), Complex64::new(0.2, 2.5),
        ];
        let rhs = matmul(&a, &x_true, 4, 4, 2);
        let x_est = solve_hpd_multi(&a, 4, &rhs, 2);
        for (est, truth) in x_est.iter().zip(x_true.iter()) {
            assert!((est - truth).norm() < 1e-12);
        }
    }

    #[test]
    fn thin_qr_columns_are_orthonormal() {
        let (u, n_obs, n_taps, _) = uw_toeplitz_matrix(32, 3, 11, 5);
        let q = thin_qr_q(&u, n_obs, n_taps);
        let qh = mat_conj_t(&q, n_obs, n_taps);
        let gram = matmul(&qh, &q, n_taps, n_obs, n_taps);
        for i in 0..n_taps {
            for j in 0..n_taps {
                let expected = if i == j { 1.0 } else { 0.0 };
                let err = (gram[i * n_taps + j] - Complex64::new(expected, 0.0)).norm();
                assert!(err < 1e-12, "Q^H Q ({i},{j}) err={err}");
            }
        }
    }

    #[test]
    fn solve_ls_complex_recovers_overdetermined_coefficients() {
        let m = 20usize;
        let n = 3usize;
        let mut b = vec![Complex64::new(0.0, 0.0); m * n];
        for i in 0..m {
            let t = (i as f64) * 0.13;
            b[i * n] = Complex64::new(1.0, 0.0);
            b[i * n + 1] = Complex64::new(t.cos(), t.sin());
            b[i * n + 2] = Complex64::new((2.3 * t).cos(), -(2.3 * t).sin());
        }
        let c_true = [
            Complex64::new(0.75, -0.4),
            Complex64::new(-1.2, 0.9),
            Complex64::new(0.3, 1.5),
        ];
        let y = matvec(&b, &c_true, m, n);
        let c_est = solve_ls_complex(&b, m, n, &y);
        for (est, truth) in c_est.iter().zip(c_true.iter()) {
            assert!((est - truth).norm() < 1e-9);
        }
    }
}
