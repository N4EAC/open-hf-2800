//! Quasi-Cyclic LDPC (IRA dual-diagonal) encoder and CSR Normalized Min-Sum decoder.
//!
//! Direct bit-exact port of `sim/open_hf_sim/fec.py`, using cache-friendly CSR adjacency lists
//! for fast flooding NMS decoding across base `N=576` and IR-HARQ extended (`N=864, 1152`) graphs.

use std::sync::OnceLock;

use crate::simd::{ldpc_qc24_check_row, ldpc_qc24_extrinsic_edge, ldpc_qc24_var_col};
use crate::tables::{CodeRate, QC_LDPC_N, QC_LDPC_Z};

/// Precompiled `Z=24` Quasi-Cyclic block Tanner graph for SIMD Normalized Min-Sum decoding.
#[derive(Debug, Clone)]
struct Qc24Plan {
    m_b: usize,
    n_b: usize,
    n_block_edges: usize,
    /// Per block-row `br` (`len = m_b + 1`): range in `row_edges`, `v2c`, and `c2v`.
    row_offsets: Vec<usize>,
    /// Per block-edge `be`: `(bc, shift)` where check lane `i` connects to var `bc*24 + (i + shift) % 24`.
    row_edges: Vec<(usize, usize)>,
    /// Per block-col `bc` (`len = n_b + 1`): range in `col_edges`.
    col_offsets: Vec<usize>,
    /// Per block-col entry: `(be, inv_shift)` where `inv_shift = (24 - shift) % 24`.
    col_edges: Vec<(usize, usize)>,
}

impl Qc24Plan {
    /// Detect and compile a `Z=24` QC block plan from flat `(edge_c, edge_v)` lists.
    /// Returns `None` if the graph is not a pure `Z=24` circulant expansion.
    fn try_from_edges(
        z: usize,
        m_bits: usize,
        n_bits: usize,
        edge_c: &[usize],
        edge_v: &[usize],
    ) -> Option<Self> {
        if z != 24
            || !m_bits.is_multiple_of(24)
            || !n_bits.is_multiple_of(24)
            || edge_c.len() != edge_v.len()
        {
            return None;
        }
        if !edge_c.len().is_multiple_of(24) {
            return None;
        }
        let m_b = m_bits / 24;
        let n_b = n_bits / 24;
        let n_block_edges = edge_c.len() / 24;
        let mut raw_blocks: Vec<(usize, usize, usize)> = Vec::with_capacity(n_block_edges);
        for blk in 0..n_block_edges {
            let base = blk * 24;
            let c0 = edge_c[base];
            let v0 = edge_v[base];
            if !c0.is_multiple_of(24) {
                return None;
            }
            let br = c0 / 24;
            let bc = v0 / 24;
            let sh = v0 % 24;
            if br >= m_b || bc >= n_b {
                return None;
            }
            for i in 0..24 {
                if edge_c[base + i] != br * 24 + i || edge_v[base + i] != bc * 24 + ((i + sh) % 24)
                {
                    return None;
                }
            }
            raw_blocks.push((br, bc, sh));
        }

        let mut row_deg = vec![0usize; m_b];
        let mut col_deg = vec![0usize; n_b];
        for &(br, bc, _) in &raw_blocks {
            row_deg[br] += 1;
            col_deg[bc] += 1;
        }

        let mut row_offsets = Vec::with_capacity(m_b + 1);
        let mut acc = 0usize;
        for &d in &row_deg {
            row_offsets.push(acc);
            acc += d;
        }
        row_offsets.push(acc);

        let mut row_cursor = row_offsets[..m_b].to_vec();
        let mut row_edges = vec![(0usize, 0usize); n_block_edges];
        for &(br, bc, sh) in &raw_blocks {
            let be = row_cursor[br];
            row_edges[be] = (bc, sh);
            row_cursor[br] += 1;
        }

        let mut col_offsets = Vec::with_capacity(n_b + 1);
        let mut acc_c = 0usize;
        for &d in &col_deg {
            col_offsets.push(acc_c);
            acc_c += d;
        }
        col_offsets.push(acc_c);

        let mut col_cursor = col_offsets[..n_b].to_vec();
        let mut col_edges = vec![(0usize, 0usize); n_block_edges];
        for (be, &(bc, sh)) in row_edges.iter().enumerate() {
            let inv_sh = (24 - sh) % 24;
            col_edges[col_cursor[bc]] = (be, inv_sh);
            col_cursor[bc] += 1;
        }

        Some(Self {
            m_b,
            n_b,
            n_block_edges,
            row_offsets,
            row_edges,
            col_offsets,
            col_edges,
        })
    }
}

/// Compiled QC-LDPC Tanner graph ready for fast encoding and Normalized Min-Sum decoding.
#[derive(Debug, Clone)]
pub struct QcLdpcCode {
    pub rate_label: String,
    pub rate: f64,
    pub n_bits: usize,
    pub k_bits: usize,
    pub m_bits: usize,
    pub z: usize,
    pub k_b: usize,
    pub m_b: usize,
    pub r_mid: usize,
    /// Flattened systematic base matrix H_d (`m_b x k_b`, `-1` for zero block).
    pub base_hd: Vec<i8>,
    pub n_edges: usize,
    pub edge_c: Vec<usize>,
    pub edge_v: Vec<usize>,
    /// CSR check-node -> edge indices (`len = m_bits + 1`).
    c_offsets: Vec<usize>,
    c_edges: Vec<usize>,
    /// CSR variable-node -> edge indices (`len = n_bits + 1`).
    v_offsets: Vec<usize>,
    v_edges: Vec<usize>,
    /// Optional SIMD `Z=24` block plan (present for all operational base & IR-HARQ codes).
    qc24: Option<Qc24Plan>,
}

/// Output of decoding one or more LDPC codewords.
#[derive(Debug, Clone)]
pub struct LdpcDecodeResult {
    pub info_hat: Vec<u8>,
    pub coded_hat: Vec<u8>,
    pub ext_llrs: Vec<f64>,
    pub converged: Vec<bool>,
}

impl QcLdpcCode {
    /// Build a compiled graph from explicit edge lists (shared by base & IR-HARQ extended graphs).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_edges(
        rate_label: String,
        k_bits: usize,
        m_bits: usize,
        n_bits: usize,
        z: usize,
        k_b: usize,
        m_b: usize,
        r_mid: usize,
        base_hd: Vec<i8>,
        edge_c: Vec<usize>,
        edge_v: Vec<usize>,
    ) -> Self {
        let n_edges = edge_c.len();
        let mut c_deg = vec![0usize; m_bits];
        let mut v_deg = vec![0usize; n_bits];
        for e in 0..n_edges {
            c_deg[edge_c[e]] += 1;
            v_deg[edge_v[e]] += 1;
        }

        let mut c_offsets = Vec::with_capacity(m_bits + 1);
        let mut acc = 0usize;
        for &d in &c_deg {
            c_offsets.push(acc);
            acc += d;
        }
        c_offsets.push(acc);

        let mut v_offsets = Vec::with_capacity(n_bits + 1);
        let mut acc_v = 0usize;
        for &d in &v_deg {
            v_offsets.push(acc_v);
            acc_v += d;
        }
        v_offsets.push(acc_v);

        let mut c_cursor = c_offsets[..m_bits].to_vec();
        let mut v_cursor = v_offsets[..n_bits].to_vec();
        let mut c_edges = vec![0usize; n_edges];
        let mut v_edges = vec![0usize; n_edges];
        for e in 0..n_edges {
            let cn = edge_c[e];
            let vn = edge_v[e];
            c_edges[c_cursor[cn]] = e;
            c_cursor[cn] += 1;
            v_edges[v_cursor[vn]] = e;
            v_cursor[vn] += 1;
        }

        let qc24 = Qc24Plan::try_from_edges(z, m_bits, n_bits, &edge_c, &edge_v);

        Self {
            rate_label,
            rate: (k_bits as f64) / (n_bits as f64),
            n_bits,
            k_bits,
            m_bits,
            z,
            k_b,
            m_b,
            r_mid,
            base_hd,
            n_edges,
            edge_c,
            edge_v,
            c_offsets,
            c_edges,
            v_offsets,
            v_edges,
            qc24,
        }
    }

    /// Encode one codeword (`info_bits.len() == self.k_bits`) -> `self.n_bits` coded bits (`0`/`1`).
    pub fn encode_one(&self, info_bits: &[u8]) -> Vec<u8> {
        assert_eq!(info_bits.len(), self.k_bits);
        let z = self.z;
        let mut s = vec![0u8; self.m_b * z];

        // Syndrome s = H_d * u (mod 2): (P^shift * v)[i] = v[(i + shift) % z]
        for r in 0..self.m_b {
            let s_row = &mut s[r * z..(r + 1) * z];
            for c in 0..self.k_b {
                let sh = self.base_hd[r * self.k_b + c];
                if sh >= 0 {
                    let sh = sh as usize;
                    let u_blk = &info_bits[c * z..(c + 1) * z];
                    for i in 0..z {
                        s_row[i] ^= u_blk[(i + sh) % z] & 1;
                    }
                }
            }
        }

        // Dual-diagonal IRA parity solve
        let mut p = vec![0u8; self.m_b * z];
        for r in 0..self.m_b {
            for i in 0..z {
                p[i] ^= s[r * z + i];
            }
        }
        // p[1] = s[0] ^ roll(p[0], -1)
        for i in 0..z {
            p[z + i] = s[i] ^ p[(i + 1) % z];
        }
        for row in 1..(self.m_b - 1) {
            for i in 0..z {
                let mut val = s[row * z + i] ^ p[row * z + i];
                if row == self.r_mid {
                    val ^= p[i];
                }
                p[(row + 1) * z + i] = val;
            }
        }

        let mut coded = Vec::with_capacity(self.n_bits);
        for &b in info_bits {
            coded.push(b & 1);
        }
        coded.extend_from_slice(&p);
        coded
    }

    /// Encode a batch of `n_cw` codewords (`info_bits.len() == n_cw * self.k_bits`).
    pub fn encode_batch(&self, info_bits: &[u8]) -> Vec<u8> {
        assert_eq!(info_bits.len() % self.k_bits, 0);
        let n_cw = info_bits.len() / self.k_bits;
        let mut out = Vec::with_capacity(n_cw * self.n_bits);
        for cw in 0..n_cw {
            let encoded = self.encode_one(&info_bits[cw * self.k_bits..(cw + 1) * self.k_bits]);
            out.extend_from_slice(&encoded);
        }
        out
    }

    /// Check whether `H * bits^T == 0 (mod 2)` for a single codeword.
    pub fn check_syndrome(&self, bits: &[u8]) -> bool {
        assert_eq!(bits.len(), self.n_bits);
        for cn in 0..self.m_bits {
            let start = self.c_offsets[cn];
            let end = self.c_offsets[cn + 1];
            let mut parity = 0u8;
            for &e in &self.c_edges[start..end] {
                parity ^= bits[self.edge_v[e]] & 1;
            }
            if parity != 0 {
                return false;
            }
        }
        true
    }

    /// Decode a single codeword via Normalized Min-Sum (`nms_alpha = 0.75`).
    pub fn decode_one(
        &self,
        channel_llrs: &[f64],
        max_iter: usize,
        nms_alpha: f64,
        llr_clip: f64,
    ) -> (Vec<u8>, Vec<u8>, Vec<f64>, bool) {
        if let Some(plan) = &self.qc24 {
            return self.decode_one_qc24(plan, channel_llrs, max_iter, nms_alpha, llr_clip);
        }
        self.decode_one_csr(channel_llrs, max_iter, nms_alpha, llr_clip)
    }

    /// Fast SIMD `Z=24` Quasi-Cyclic Normalized Min-Sum decoder (bit-equivalent to CSR).
    fn decode_one_qc24(
        &self,
        plan: &Qc24Plan,
        channel_llrs: &[f64],
        max_iter: usize,
        nms_alpha: f64,
        llr_clip: f64,
    ) -> (Vec<u8>, Vec<u8>, Vec<f64>, bool) {
        assert_eq!(channel_llrs.len(), self.n_bits);
        let clip = llr_clip as f32;
        let alpha = nms_alpha as f32;
        let n_b = plan.n_b;
        let m_b = plan.m_b;

        let mut ch_blks = vec![[0.0f32; 24]; n_b];
        let mut post_doubled = vec![[0.0f32; 48]; n_b];
        for bc in 0..n_b {
            let src = &channel_llrs[bc * 24..(bc + 1) * 24];
            for j in 0..24 {
                let v = (src[j] as f32).clamp(-clip, clip);
                ch_blks[bc][j] = v;
                post_doubled[bc][j] = v;
                post_doubled[bc][j + 24] = v;
            }
        }

        let mut v2c = vec![[0.0f32; 24]; plan.n_block_edges];
        for (be, &(bc, sh)) in plan.row_edges.iter().enumerate() {
            v2c[be].copy_from_slice(&post_doubled[bc][sh..sh + 24]);
        }
        let mut c2v = vec![[0.0f32; 48]; plan.n_block_edges];
        let mut hard_masks = vec![0u32; n_b];
        let mut converged = false;

        for _ in 0..max_iter {
            // 1. Check-node update across all Z=24 lanes per block-row
            for br in 0..m_b {
                let start = plan.row_offsets[br];
                let end = plan.row_offsets[br + 1];
                ldpc_qc24_check_row(&v2c[start..end], &mut c2v[start..end], alpha, clip);
            }

            // 2. Variable-node update + 24-bit packed hard decisions
            for bc in 0..n_b {
                let start = plan.col_offsets[bc];
                let end = plan.col_offsets[bc + 1];
                hard_masks[bc] = ldpc_qc24_var_col(
                    &ch_blks[bc],
                    &plan.col_edges[start..end],
                    &c2v,
                    &mut post_doubled[bc],
                );
            }

            // 3. Bit-parallel 24-lane syndrome check (1 XOR + 2 shifts per block-edge)
            let mut ok = true;
            for br in 0..m_b {
                let start = plan.row_offsets[br];
                let end = plan.row_offsets[br + 1];
                let mut parity = 0u32;
                for &(bc, sh) in &plan.row_edges[start..end] {
                    let hm = hard_masks[bc];
                    let rot = if sh == 0 {
                        hm
                    } else {
                        ((hm >> sh) | (hm << (24 - sh))) & 0x00FF_FFFF
                    };
                    parity ^= rot;
                }
                if parity != 0 {
                    ok = false;
                    break;
                }
            }
            if ok {
                converged = true;
                break;
            }

            // 4. Extrinsic V2C update for next iteration
            for (be, &(bc, sh)) in plan.row_edges.iter().enumerate() {
                let post_view: &[f32; 24] = (&post_doubled[bc][sh..sh + 24])
                    .try_into()
                    .expect("sh < 24 guarantees 24 contiguous elements");
                ldpc_qc24_extrinsic_edge(post_view, &c2v[be], &mut v2c[be], clip);
            }
        }

        let mut coded_hat = Vec::with_capacity(self.n_bits);
        let mut ext_llrs = Vec::with_capacity(self.n_bits);
        for bc in 0..n_b {
            let hm = hard_masks[bc];
            let post_blk = &post_doubled[bc];
            let ch_blk = &ch_blks[bc];
            for j in 0..24 {
                coded_hat.push(((hm >> j) & 1) as u8);
                ext_llrs.push(((post_blk[j] - ch_blk[j]) as f64).clamp(-llr_clip, llr_clip));
            }
        }
        let info_hat = coded_hat[..self.k_bits].to_vec();
        (info_hat, coded_hat, ext_llrs, converged)
    }

    /// Reference scalar CSR Normalized Min-Sum decoder (fallback & parity reference).
    fn decode_one_csr(
        &self,
        channel_llrs: &[f64],
        max_iter: usize,
        nms_alpha: f64,
        llr_clip: f64,
    ) -> (Vec<u8>, Vec<u8>, Vec<f64>, bool) {
        assert_eq!(channel_llrs.len(), self.n_bits);
        let clip = llr_clip as f32;
        let alpha = nms_alpha as f32;
        let n = self.n_bits;
        let m = self.m_bits;
        let e_len = self.n_edges;

        let mut ch = vec![0.0f32; n];
        for i in 0..n {
            ch[i] = (channel_llrs[i] as f32).clamp(-clip, clip);
        }

        let mut v2c = vec![0.0f32; e_len];
        for e in 0..e_len {
            v2c[e] = ch[self.edge_v[e]];
        }
        let mut c2v = vec![0.0f32; e_len];
        let mut post = ch.clone();
        let mut hard = vec![0u8; n];
        let mut converged = false;

        for _ in 0..max_iter {
            // Check-node update (min1 / min2)
            for cn in 0..m {
                let start = self.c_offsets[cn];
                let end = self.c_offsets[cn + 1];
                let edges = &self.c_edges[start..end];
                if edges.is_empty() {
                    continue;
                }
                let mut tot_neg = false;
                let mut min1 = f32::INFINITY;
                let mut min2 = f32::INFINITY;
                let mut idx1 = 0usize;

                for (pos, &e) in edges.iter().enumerate() {
                    let val = v2c[e];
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

                let scaled_min1 = (alpha * min1).min(clip);
                let scaled_min2 = (alpha * min2).min(clip);
                for (pos, &e) in edges.iter().enumerate() {
                    let neg_i = v2c[e] < 0.0;
                    let out_neg = tot_neg ^ neg_i;
                    let mag = if pos == idx1 { scaled_min2 } else { scaled_min1 };
                    c2v[e] = if out_neg { -mag } else { mag };
                }
            }

            // Variable-node update + hard decision
            for vn in 0..n {
                let start = self.v_offsets[vn];
                let end = self.v_offsets[vn + 1];
                let mut sum = ch[vn];
                for &e in &self.v_edges[start..end] {
                    sum += c2v[e];
                }
                post[vn] = sum;
                hard[vn] = u8::from(sum < 0.0);
            }

            // Syndrome check
            let mut ok = true;
            for cn in 0..m {
                let start = self.c_offsets[cn];
                let end = self.c_offsets[cn + 1];
                let mut parity = 0u8;
                for &e in &self.c_edges[start..end] {
                    parity ^= hard[self.edge_v[e]];
                }
                if parity != 0 {
                    ok = false;
                    break;
                }
            }
            if ok {
                converged = true;
                break;
            }

            // Extrinsic V2C for next iteration
            for e in 0..e_len {
                let vn = self.edge_v[e];
                v2c[e] = (post[vn] - c2v[e]).clamp(-clip, clip);
            }
        }

        let coded_hat = hard;
        let info_hat = coded_hat[..self.k_bits].to_vec();
        let mut ext_llrs = Vec::with_capacity(n);
        for i in 0..n {
            ext_llrs.push(((post[i] - ch[i]) as f64).clamp(-llr_clip, llr_clip));
        }
        (info_hat, coded_hat, ext_llrs, converged)
    }

    /// Decode a batch of `n_cw` codewords (`channel_llrs.len() == n_cw * self.n_bits`).
    pub fn decode_batch(
        &self,
        channel_llrs: &[f64],
        max_iter: usize,
        nms_alpha: f64,
        llr_clip: f64,
    ) -> LdpcDecodeResult {
        assert_eq!(channel_llrs.len() % self.n_bits, 0);
        let n_cw = channel_llrs.len() / self.n_bits;
        let mut info_hat = Vec::with_capacity(n_cw * self.k_bits);
        let mut coded_hat = Vec::with_capacity(n_cw * self.n_bits);
        let mut ext_llrs = Vec::with_capacity(n_cw * self.n_bits);
        let mut converged = Vec::with_capacity(n_cw);

        for cw in 0..n_cw {
            let slice = &channel_llrs[cw * self.n_bits..(cw + 1) * self.n_bits];
            let (ih, ch, ext, conv) = self.decode_one(slice, max_iter, nms_alpha, llr_clip);
            info_hat.extend_from_slice(&ih);
            coded_hat.extend_from_slice(&ch);
            ext_llrs.extend_from_slice(&ext);
            converged.push(conv);
        }
        LdpcDecodeResult {
            info_hat,
            coded_hat,
            ext_llrs,
            converged,
        }
    }
}

fn compile_base_code(rate: CodeRate) -> QcLdpcCode {
    let z = QC_LDPC_Z;
    let k_b = rate.k_b();
    let m_b = rate.m_b();
    let n_b = k_b + m_b;
    let r_mid = m_b / 2;
    let hd = rate.base_hd();

    let mut full_h = vec![-1i8; m_b * n_b];
    for r in 0..m_b {
        for c in 0..k_b {
            full_h[r * n_b + c] = hd[r * k_b + c];
        }
    }
    // Dual-diagonal IRA parity submatrix H_p
    full_h[k_b] = 1;
    full_h[r_mid * n_b + k_b] = 0;
    full_h[(m_b - 1) * n_b + k_b] = 1;
    for j in 1..m_b {
        full_h[(j - 1) * n_b + (k_b + j)] = 0;
        full_h[j * n_b + (k_b + j)] = 0;
    }

    let mut edge_c = Vec::new();
    let mut edge_v = Vec::new();
    for br in 0..m_b {
        for bc in 0..n_b {
            let sh = full_h[br * n_b + bc];
            if sh >= 0 {
                let sh = sh as usize;
                for i in 0..z {
                    edge_c.push(br * z + i);
                    edge_v.push(bc * z + ((i + sh) % z));
                }
            }
        }
    }

    QcLdpcCode::from_edges(
        rate.label().to_owned(),
        k_b * z,
        m_b * z,
        QC_LDPC_N,
        z,
        k_b,
        m_b,
        r_mid,
        hd.to_vec(),
        edge_c,
        edge_v,
    )
}

/// Return a cached static reference to the compiled `N=576` QC-LDPC code for `rate`.
pub fn get_ldpc_code(rate: CodeRate) -> &'static QcLdpcCode {
    static R1_4: OnceLock<QcLdpcCode> = OnceLock::new();
    static R1_3: OnceLock<QcLdpcCode> = OnceLock::new();
    static R1_2: OnceLock<QcLdpcCode> = OnceLock::new();
    static R2_3: OnceLock<QcLdpcCode> = OnceLock::new();
    static R3_4: OnceLock<QcLdpcCode> = OnceLock::new();
    static R5_6: OnceLock<QcLdpcCode> = OnceLock::new();
    match rate {
        CodeRate::R1_4 => R1_4.get_or_init(|| compile_base_code(rate)),
        CodeRate::R1_3 => R1_3.get_or_init(|| compile_base_code(rate)),
        CodeRate::R1_2 => R1_2.get_or_init(|| compile_base_code(rate)),
        CodeRate::R2_3 => R2_3.get_or_init(|| compile_base_code(rate)),
        CodeRate::R3_4 => R3_4.get_or_init(|| compile_base_code(rate)),
        CodeRate::R5_6 => R5_6.get_or_init(|| compile_base_code(rate)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harq::get_ir_harq_codec;

    #[test]
    fn qc24_simd_decode_matches_csr_reference_across_all_codes() {
        let mut state: u64 = 0x1234_5678_9abc_def1;
        let mut next_llr = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let u = ((state >> 11) as f64) * (2.0 / ((1u64 << 53) as f64)) - 1.0;
            u * 3.0
        };

        for &rate in &[
            CodeRate::R1_4,
            CodeRate::R1_3,
            CodeRate::R1_2,
            CodeRate::R2_3,
            CodeRate::R3_4,
            CodeRate::R5_6,
        ] {
            let code = get_ldpc_code(rate);
            assert!(code.qc24.is_some(), "{rate:?} should compile to Qc24Plan");

            // Case 1: Converging noisy codeword
            let info: Vec<u8> = (0..code.k_bits).map(|i| ((i * 7 + 3) & 1) as u8).collect();
            let coded = code.encode_one(&info);
            let llrs_good: Vec<f64> = coded
                .iter()
                .map(|&b| (if b == 0 { 4.5 } else { -4.5 }) + next_llr() * 0.4)
                .collect();
            let (ih_q, ch_q, ext_q, conv_q) = code.decode_one(&llrs_good, 25, 0.75, 20.0);
            let (ih_c, ch_c, ext_c, conv_c) = code.decode_one_csr(&llrs_good, 25, 0.75, 20.0);
            assert_eq!(conv_q, conv_c);
            assert!(conv_q);
            assert_eq!(ih_q, ih_c);
            assert_eq!(ch_q, ch_c);
            for (a, b) in ext_q.iter().zip(ext_c.iter()) {
                assert!((a - b).abs() < 1e-5, "{rate:?} good ext mismatch: {a} vs {b}");
            }

            // Case 2: Non-converging pure noise (exercises full 25 iterations + clamping)
            let llrs_noise: Vec<f64> = (0..code.n_bits).map(|_| next_llr() * 0.35).collect();
            let (ih_q, ch_q, ext_q, conv_q) = code.decode_one(&llrs_noise, 25, 0.75, 20.0);
            let (ih_c, ch_c, ext_c, conv_c) = code.decode_one_csr(&llrs_noise, 25, 0.75, 20.0);
            assert_eq!(conv_q, conv_c);
            assert_eq!(ih_q, ih_c);
            assert_eq!(ch_q, ch_c);
            for (a, b) in ext_q.iter().zip(ext_c.iter()) {
                assert!((a - b).abs() < 1e-4, "{rate:?} noise ext mismatch: {a} vs {b}");
            }
        }

        // Extended IR-HARQ graphs (joint1 N=864, joint2 N=1152) across all operational payload rates
        for &rate in &[
            CodeRate::R1_3,
            CodeRate::R1_2,
            CodeRate::R2_3,
            CodeRate::R3_4,
            CodeRate::R5_6,
        ] {
            let codec = get_ir_harq_codec(rate);
            for ext_code in [&codec.joint1, &codec.joint2] {
                assert!(
                    ext_code.qc24.is_some(),
                    "{} should compile to Qc24Plan",
                    ext_code.rate_label
                );
                let llrs: Vec<f64> = (0..ext_code.n_bits).map(|_| next_llr() * 0.4).collect();
                let (ih_q, ch_q, ext_q, conv_q) = ext_code.decode_one(&llrs, 25, 0.75, 20.0);
                let (ih_c, ch_c, ext_c, conv_c) = ext_code.decode_one_csr(&llrs, 25, 0.75, 20.0);
                assert_eq!(conv_q, conv_c);
                assert_eq!(ih_q, ih_c);
                assert_eq!(ch_q, ch_c);
                for (a, b) in ext_q.iter().zip(ext_c.iter()) {
                    assert!(
                        (a - b).abs() < 1e-4,
                        "{} ext mismatch: {a} vs {b}",
                        ext_code.rate_label
                    );
                }
            }
        }
    }
}
