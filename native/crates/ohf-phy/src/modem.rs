//! High-level IR-HARQ UW-SC-FDE physical-layer modem (`HarqPhyModem`).
//!
//! Direct port of `modem/open_hf_l2/phy_bridge.py` and `bench/open_hf_bench/modem.py`.

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use num_complex::Complex64;
use ohf_proto::{GearId, BASEBAND_FS_HZ, USB_CARRIER_HZ};
use thiserror::Error;

use crate::blanker::{apply_qrn_blanker, BlankerConfig};
use crate::constellations::{get_constellation, map_bits};
use crate::equalizer::{
    doppler_hz_from_coherence, equalize_and_decode_blocks, equalize_blocks_to_llrs,
    estimate_uw_cirs, measure_uw_channel_metrics, summarize_h_profile_db, H_PROFILE_BINS,
};
use crate::filters::{
    baseband_to_usb_audio, fast_matched_filter_bb, resample_fractional_sro, rrc_upsample_filter,
    usb_audio_to_baseband,
};
use crate::framing::{
    bits_to_bytes, bytes_to_bits, pack_header, pack_payload_with_crc32, unpack_header,
    unpack_payload_with_crc32, BeaconInfo, BurstHeader, FramingError,
};
use crate::harq::{get_ir_harq_codec, HarqSoftEntry};
use crate::hum::{cancel_uw_mains_hum, suppress_narrowband_qrm};
use crate::ldpc::get_ldpc_code;
use crate::linalg::sample_symbols_fractional;
use crate::sync::{
    acquire_preamble, refine_earliest_path_from_uws, track_fine_cfo_and_sro_from_uws,
    SyncAcquisition, TrackingEstimate,
};
use crate::tables::{
    closed_form_interleaver, gear_spec, interleaver_tag_for_rv, lfsr_filler_bits,
    lfsr_preamble_symbols, mode_geom, zadoff_chu_sequence, CodeRate, ConstellationId,
    INTERLEAVER_TAG_HEADER, L1_WIRE_VERSION, RRC_SPAN_SYM, ZC_ROOT,
};

#[derive(Debug, Error)]
pub enum PhyError {
    #[error(transparent)]
    Framing(#[from] FramingError),
    #[error("payload ({payload_len} B) requires {n_blocks} blocks in {gear} (header max is 255)")]
    PayloadTooLarge {
        payload_len: usize,
        n_blocks: usize,
        gear: &'static str,
    },
    #[error("invalid HARQ RV {0} (must be 0..=3)")]
    InvalidRv(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeMode {
    Auto,
    Wide,
    Narrow,
}

/// Transmitted burst baseband (19.2 kHz) and USB-DATA audio (48 kHz).
#[derive(Debug, Clone)]
pub struct TxBurst {
    pub header: BurstHeader,
    pub baseband_iq: Vec<Complex64>,
    pub usb_audio: Vec<f64>,
    pub duration_sec: f64,
}

/// Blind receiver result with HARQ soft-combining telemetry.
#[derive(Debug, Clone)]
pub struct HarqRxResult {
    pub detected: bool,
    pub header_ok: bool,
    pub payload_ok: bool,
    pub header: Option<BurstHeader>,
    pub payload: Vec<u8>,
    pub rv: u8,
    pub harq_combined: bool,
    pub harq_rv_count: usize,
    pub next_rv_needed: u8,
    pub total_cfo_hz: f64,
    pub sro_ppm: f64,
    pub est_snr_db: f64,
    pub evm_db: f64,
    pub hum_freq_hz: f64,
    pub hum_gain_db: f64,
    pub delay_spread_ms: f64,
    pub doppler_coherence: f64,
    pub est_doppler_hz: f64,
    pub ch_h_profile_db: Vec<f32>,
    pub est_noise_var: f64,
    pub blanked_fraction: f64,
    pub carrier_hz: f64,
    pub sync: Option<SyncAcquisition>,
    pub tracking: Option<TrackingEstimate>,
    pub raw_decoded_bytes: Vec<u8>,
    pub eq_symbols: Vec<Complex64>,
}

impl HarqRxResult {
    /// Result when no preamble was detected.
    pub(crate) fn no_sync(sync: SyncAcquisition, carrier_hz: f64) -> Self {
        let cfo = sync.cfo_hz;
        Self {
            detected: false,
            header_ok: false,
            payload_ok: false,
            header: None,
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 0,
            next_rv_needed: 0,
            total_cfo_hz: cfo,
            sro_ppm: 0.0,
            est_snr_db: -30.0,
            evm_db: 0.0,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.0,
            doppler_coherence: 0.0,
            est_doppler_hz: 0.0,
            ch_h_profile_db: Vec::new(),
            est_noise_var: 0.0,
            blanked_fraction: 0.0,
            carrier_hz,
            sync: Some(sync),
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
        }
    }

    /// Result when a preamble was detected but header decoding or consistency validation failed.
    pub(crate) fn header_failed(
        sync: SyncAcquisition,
        tracking: TrackingEstimate,
        total_cfo_hz: f64,
        est_snr_db: f64,
        evm_db: f64,
        carrier_hz: f64,
    ) -> Self {
        let sro_ppm = tracking.sro_ppm;
        Self {
            detected: true,
            header_ok: false,
            payload_ok: false,
            header: None,
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 0,
            next_rv_needed: 0,
            total_cfo_hz,
            sro_ppm,
            est_snr_db,
            evm_db,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.0,
            doppler_coherence: 0.0,
            est_doppler_hz: 0.0,
            ch_h_profile_db: Vec::new(),
            est_noise_var: 0.0,
            blanked_fraction: 0.0,
            carrier_hz,
            sync: Some(sync),
            tracking: Some(tracking),
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
        }
    }
}

type SoftBufKey = (String, u16, GearId, u16);

/// Post-notch symbol stream with its hum cancellation and UW channel metrics applied.
struct PreparedStream {
    all_rx_syms: Vec<Complex64>,
    hum_f0: f64,
    hum_gain_db: f64,
    tau_rms_ms: f64,
    dop_coh: f64,
    est_dop_hz: f64,
}

/// One candidate stream's soft-combining outcome (see the notch fallback in `decode_harq_baseband`).
struct SoftCandidate {
    prep_idx: usize,
    eq: crate::equalizer::EqualizeLlrsResult,
    entry: HarqSoftEntry,
    payload: Vec<u8>,
    pay_ok: bool,
    raw_dec_bytes: Vec<u8>,
}
type HdrSoftEntry = (f64, Vec<f64>);
type HdrSoftBuf = HashMap<(bool, i32), Vec<HdrSoftEntry>>;

/// IR-HARQ-capable UW-SC-FDE physical-layer modem (L1 Wire v2 `0x42`).
pub struct HarqPhyModem {
    fs_bb: f64,
    max_harq_entries: usize,
    ldpc_max_iter: usize,
    soft_buf: HashMap<SoftBufKey, HarqSoftEntry>,
    soft_order: VecDeque<SoftBufKey>,
    hdr_soft_buf: HdrSoftBuf,
    clock_origin: Instant,
    virtual_time_sec: Option<f64>,
}

impl Default for HarqPhyModem {
    fn default() -> Self {
        Self::new(16)
    }
}

impl HarqPhyModem {
    pub const HEADER_COMBINE_TTL_SEC: f64 = 25.0;

    pub fn new(max_harq_entries: usize) -> Self {
        Self {
            fs_bb: BASEBAND_FS_HZ as f64,
            max_harq_entries: max_harq_entries.max(1),
            ldpc_max_iter: 25,
            soft_buf: HashMap::new(),
            soft_order: VecDeque::new(),
            hdr_soft_buf: HashMap::new(),
            clock_origin: Instant::now(),
            virtual_time_sec: None,
        }
    }

    /// Override internal monotonic clock (used for header Chase-combining TTL) with a virtual
    /// simulation timestamp in seconds (`None` restores real monotonic wall time).
    pub fn set_virtual_time_sec(&mut self, t_sec: Option<f64>) {
        self.virtual_time_sec = t_sec;
    }

    fn now_sec(&self) -> f64 {
        self.virtual_time_sec
            .unwrap_or_else(|| self.clock_origin.elapsed().as_secs_f64())
    }

    pub fn clear_harq_entry(&mut self, callsign: &str, seq_num: u16) {
        let cs = callsign.trim().to_ascii_uppercase();
        self.soft_buf
            .retain(|k, _| !(k.0.trim().to_ascii_uppercase() == cs && k.1 == seq_num));
        self.soft_order
            .retain(|k| !(k.0.trim().to_ascii_uppercase() == cs && k.1 == seq_num));
    }

    pub fn clear_peer_entries(&mut self, callsign: &str) {
        let cs = callsign.trim().to_ascii_uppercase();
        self.soft_buf
            .retain(|k, _| k.0.trim().to_ascii_uppercase() != cs);
        self.soft_order
            .retain(|k| k.0.trim().to_ascii_uppercase() != cs);
    }

    pub fn clear_header_soft_buffer(&mut self) {
        self.hdr_soft_buf.clear();
    }

    pub fn clear_all_harq(&mut self) {
        self.soft_buf.clear();
        self.soft_order.clear();
        self.hdr_soft_buf.clear();
    }

    /// Encode a Header-Only Micro-Beacon (`n_payload_blocks == 0`).
    #[allow(clippy::too_many_arguments)]
    pub fn encode_beacon(
        &self,
        callsign: &str,
        grid: &str,
        pwr_dbm: u8,
        caps: u8,
        seq_num: u16,
        narrow_mode: bool,
        carrier_hz: f64,
        peak_dbfs: f64,
    ) -> Result<TxBurst, PhyError> {
        let binfo = BeaconInfo {
            grid: grid.to_owned(),
            pwr_dbm,
            caps,
            beacon_seq: (seq_num & 0xFF) as u8,
        };
        let hdr = BurstHeader {
            gear_id: if narrow_mode { GearId::G0 } else { GearId::G1 },
            narrow_mode,
            n_payload_blocks: 0,
            payload_len: 0,
            callsign: callsign.to_owned(),
            seq_num: binfo.beacon_seq as u16,
            version: L1_WIRE_VERSION,
            rv: 0,
            is_beacon: true,
            beacon: Some(binfo),
        };

        self.assemble_burst(hdr, &[], carrier_hz, peak_dbfs)
    }

    /// Encode payload into a self-syncing UW-SC-FDE burst for `rv` in `0..=3`.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_harq_burst(
        &self,
        payload: &[u8],
        gear_id: GearId,
        callsign: &str,
        seq_num: u16,
        rv: u8,
        carrier_hz: f64,
        peak_dbfs: f64,
    ) -> Result<TxBurst, PhyError> {
        if rv > 3 {
            return Err(PhyError::InvalidRv(rv));
        }
        let spec = gear_spec(gear_id);
        let narrow = spec.narrow_mode;
        let geom = mode_geom(narrow);
        let const_pay = get_constellation(spec.modulation);
        let harq_codec = get_ir_harq_codec(spec.code_rate);

        // 1. Pack payload + CRC-32 -> integer QC-LDPC codewords -> encode RV0..3
        let pay_crc = pack_payload_with_crc32(payload);
        let mut pay_info_bits = bytes_to_bits(&pay_crc);
        let k_bits = harq_codec.k_bits();
        let n_cw_pay = pay_info_bits.len().div_ceil(k_bits).max(1);
        pay_info_bits.resize(n_cw_pay * k_bits, 0);

        let rv_coded = harq_codec.encode_rv(&pay_info_bits, rv);
        let total_coded_bits = rv_coded.len();
        let m_pay = const_pay.bits_per_symbol;
        let syms_needed = total_coded_bits.div_ceil(m_pay);
        let n_pay_blocks = syms_needed.div_ceil(geom.n_data).max(1);
        if n_pay_blocks > 255 {
            return Err(PhyError::PayloadTooLarge {
                payload_len: payload.len(),
                n_blocks: n_pay_blocks,
                gear: gear_id.as_str(),
            });
        }
        let slot_bits = n_pay_blocks * geom.n_data * m_pay;

        let (perm_pay, _) = closed_form_interleaver(total_coded_bits, interleaver_tag_for_rv(rv));
        let mut pay_tx_bits = Vec::with_capacity(slot_bits);
        for &idx in &perm_pay {
            pay_tx_bits.push(rv_coded[idx]);
        }
        if slot_bits > total_coded_bits {
            let filler = lfsr_filler_bits(slot_bits - total_coded_bits, rv);
            pay_tx_bits.extend_from_slice(&filler);
        }
        let pay_syms = map_bits(&pay_tx_bits, const_pay, 0);

        // 2. Pack rugged 18-byte L1 v2 BurstHeader
        let hdr = BurstHeader {
            gear_id,
            narrow_mode: narrow,
            n_payload_blocks: n_pay_blocks as u8,
            payload_len: payload.len() as u16,
            callsign: callsign.to_owned(),
            seq_num,
            version: L1_WIRE_VERSION,
            rv,
            is_beacon: false,
            beacon: None,
        };
        self.assemble_burst(hdr, &pay_syms, carrier_hz, peak_dbfs)
    }

    /// Number of payload blocks the encoder emits for (`gear_id`, `payload_len`, `rv`).
    ///
    /// The receiver uses this to reject CRC-valid headers whose `n_payload_blocks` disagrees with
    /// `payload_len`, which would otherwise index past the equalized LLR buffer.
    pub fn expected_payload_blocks(gear_id: GearId, payload_len: usize, rv: u8) -> usize {
        let spec = gear_spec(gear_id);
        let geom = mode_geom(spec.narrow_mode);
        let harq_codec = get_ir_harq_codec(spec.code_rate);
        let n_cw = ((payload_len + 4) * 8).div_ceil(harq_codec.k_bits()).max(1);
        let total_coded_bits = n_cw * harq_codec.rv_bit_length(rv);
        let m_pay = get_constellation(spec.modulation).bits_per_symbol;
        total_coded_bits
            .div_ceil(m_pay)
            .div_ceil(geom.n_data)
            .max(1)
    }

    /// LDPC-encode + interleave the header, then assemble preamble, UWs, header and payload
    /// blocks into an RRC-shaped, unit-RMS baseband burst plus USB-DATA audio.
    fn assemble_burst(
        &self,
        hdr: BurstHeader,
        pay_syms: &[Complex64],
        carrier_hz: f64,
        peak_dbfs: f64,
    ) -> Result<TxBurst, PhyError> {
        let geom = mode_geom(hdr.narrow_mode);
        debug_assert_eq!(pay_syms.len() % geom.n_data, 0);
        let const_hdr = get_constellation(ConstellationId::Pi2Bpsk);
        let ldpc_hdr = get_ldpc_code(CodeRate::R1_4);

        let hdr_raw = pack_header(&hdr)?;
        let hdr_bits = bytes_to_bits(&hdr_raw);
        let hdr_coded = ldpc_hdr.encode_one(&hdr_bits);
        let (perm_hdr, _) = closed_form_interleaver(hdr_coded.len(), INTERLEAVER_TAG_HEADER);
        let hdr_interleaved: Vec<u8> = perm_hdr.iter().map(|&idx| hdr_coded[idx]).collect();
        let hdr_syms = map_bits(&hdr_interleaved, const_hdr, 0);

        let pre = lfsr_preamble_symbols(hdr.narrow_mode);
        let uw = zadoff_chu_sequence(geom.n_uw, ZC_ROOT);
        let n_total_blocks = geom.hdr_blocks + pay_syms.len() / geom.n_data;
        let mut all_data = Vec::with_capacity(n_total_blocks * geom.n_data);
        all_data.extend_from_slice(&hdr_syms);
        all_data.extend_from_slice(pay_syms);

        let mut stream = Vec::with_capacity(pre.len() + geom.n_uw + n_total_blocks * geom.n_block());
        stream.extend_from_slice(&pre);
        stream.extend_from_slice(&uw);
        for blk in 0..n_total_blocks {
            stream.extend_from_slice(&all_data[blk * geom.n_data..(blk + 1) * geom.n_data]);
            stream.extend_from_slice(&uw);
        }

        let mut tx_bb = rrc_upsample_filter(&stream, geom.sps, geom.alpha, RRC_SPAN_SYM);
        let trim = RRC_SPAN_SYM * geom.sps;
        let steady = &tx_bb[trim..tx_bb.len() - trim];
        let rms = (steady.iter().map(|v| v.norm_sqr()).sum::<f64>() / (steady.len() as f64))
            .sqrt()
            .max(1e-12);
        for v in &mut tx_bb {
            *v /= rms;
        }
        let usb_audio = baseband_to_usb_audio(&tx_bb, carrier_hz, peak_dbfs);
        let duration_sec = (tx_bb.len() as f64) / self.fs_bb;
        Ok(TxBurst {
            header: hdr,
            baseband_iq: tx_bb,
            usb_audio,
            duration_sec,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_header_with_combining(
        &mut self,
        hdr_rx_syms: &[Complex64],
        hdr_blk: usize,
        n_data: usize,
        n_uw: usize,
        l_pre: usize,
        l_post: usize,
        narrow: bool,
        carrier_hz: f64,
        llr_clip: f64,
    ) -> (Option<BurstHeader>, f64, f64) {
        let res = equalize_and_decode_blocks(
            hdr_rx_syms,
            hdr_blk,
            n_data,
            n_uw,
            l_pre,
            l_post,
            ConstellationId::Pi2Bpsk,
            CodeRate::R1_4,
            1,
            INTERLEAVER_TAG_HEADER,
            2,
            self.ldpc_max_iter,
            llr_clip,
        );
        let slot_key = (narrow, (carrier_hz / 50.0).round() as i32);
        if let Some(hdr) = unpack_header(&bits_to_bytes(&res.info_bits)) {
            self.hdr_soft_buf.remove(&slot_key);
            return (Some(hdr), res.est_snr_db, res.evm_db);
        }

        // Fresh single-burst header failed CRC-24Q: try Chase-combining with recent failed headers
        let eq = equalize_blocks_to_llrs(
            hdr_rx_syms,
            hdr_blk,
            n_data,
            n_uw,
            l_pre,
            l_post,
            ConstellationId::Pi2Bpsk,
            llr_clip,
        );
        let ldpc_hdr = get_ldpc_code(CodeRate::R1_4);
        let (_, inv_perm_hdr) = closed_form_interleaver(ldpc_hdr.n_bits, INTERLEAVER_TAG_HEADER);
        let llrs_cur: Vec<f64> = inv_perm_hdr.iter().map(|&idx| eq.llrs[idx]).collect();

        let now = self.now_sec();
        let mut hist: Vec<(f64, Vec<f64>)> = self
            .hdr_soft_buf
            .remove(&slot_key)
            .unwrap_or_default()
            .into_iter()
            .filter(|(ts, _)| (now - *ts).abs() <= Self::HEADER_COMBINE_TTL_SEC)
            .collect();

        let mut acc = llrs_cur.clone();
        let take_from = hist.len().saturating_sub(3);
        for (_, prev_llrs) in hist[take_from..].iter().rev() {
            for (a, &p) in acc.iter_mut().zip(prev_llrs.iter()) {
                *a += p;
            }
            let (info_c, _, _, _) = ldpc_hdr.decode_one(&acc, 35, 0.75, llr_clip);
            if let Some(hdr_c) = unpack_header(&bits_to_bytes(&info_c)) {
                return (Some(hdr_c), eq.est_snr_db, eq.evm_db);
            }
        }

        hist.push((now, llrs_cur));
        if hist.len() > 4 {
            let drain = hist.len() - 4;
            hist.drain(0..drain);
        }
        self.hdr_soft_buf.insert(slot_key, hist);
        (None, eq.est_snr_db, eq.evm_db)
    }

    fn derotate(sig: &[Complex64], freq_hz: f64, fs_hz: f64) -> Vec<Complex64> {
        crate::simd::c64_freq_shift(sig, freq_hz, fs_hz)
    }

    /// Blindly acquire, equalize, soft-combine across HARQ RVs, and decode a 19.2 kHz baseband capture.
    pub fn decode_harq_baseband(
        &mut self,
        rx_bb: &[Complex64],
        mode: DecodeMode,
        max_cfo_hz: f64,
        blanker: Option<BlankerConfig>,
        turbo_passes: usize,
        carrier_hz: f64,
    ) -> HarqRxResult {
        let blk_cfg = blanker.unwrap_or_default();

        // 1. Async LFSR preamble acquisition
        let sync = match mode {
            DecodeMode::Wide => acquire_preamble(rx_bb, self.fs_bb, false, max_cfo_hz, 19.5),
            DecodeMode::Narrow => acquire_preamble(rx_bb, self.fs_bb, true, max_cfo_hz, 19.5),
            DecodeMode::Auto => {
                let sw = acquire_preamble(rx_bb, self.fs_bb, false, max_cfo_hz, 19.5);
                let sn = acquire_preamble(rx_bb, self.fs_bb, true, max_cfo_hz, 19.5);
                match (sw.detected, sn.detected) {
                    (true, true) => {
                        if sw.metric_z >= sn.metric_z {
                            sw
                        } else {
                            sn
                        }
                    }
                    (true, false) => sw,
                    (false, true) => sn,
                    (false, false) => {
                        if sw.metric_z >= sn.metric_z {
                            sw
                        } else {
                            sn
                        }
                    }
                }
            }
        };

        if !sync.detected {
            return HarqRxResult::no_sync(sync, carrier_hz);
        }

        let narrow = sync.narrow_mode;
        let geom = mode_geom(narrow);
        let n_block = geom.n_block();

        // 2. Header-window blanking + earliest-path re-centering + fine CFO + R=1/4 header decode
        let mut sig_clean = rx_bb.to_vec();
        let hdr_lo = (sync.payload_start_sample_bb.floor() as isize - (2 * geom.sps) as isize)
            .max(0) as usize;
        let hdr_hi = ((sync.payload_start_sample_bb
            + ((geom.n_uw + geom.hdr_blocks * n_block + 4) * geom.sps) as f64)
            .ceil() as usize)
            .min(sig_clean.len());
        let mut hdr_blanked_frac = 0.0f64;
        if hdr_hi > hdr_lo + 64 {
            let (cleaned, bf) = apply_qrn_blanker(&rx_bb[hdr_lo..hdr_hi], &blk_cfg);
            sig_clean[hdr_lo..hdr_hi].copy_from_slice(&cleaned);
            hdr_blanked_frac = bf;
        }

        let bb_c1 = Self::derotate(&sig_clean, sync.cfo_hz, self.fs_bb);
        let mf_c1 = fast_matched_filter_bb(&bb_c1, geom.sps, geom.alpha, RRC_SPAN_SYM);
        let hdr_start_bb = refine_earliest_path_from_uws(
            &mf_c1,
            sync.payload_start_sample_bb,
            geom.hdr_blocks,
            geom.n_data,
            geom.n_uw,
            geom.sps,
            geom.l_pre,
            geom.l_post,
            ZC_ROOT,
        );
        let trk_hdr = track_fine_cfo_and_sro_from_uws(
            &bb_c1,
            hdr_start_bb,
            geom.hdr_blocks,
            geom.n_data,
            geom.n_uw,
            geom.baud,
            geom.alpha,
            self.fs_bb,
            ZC_ROOT,
        );
        let hdr_fine_cfo = if trk_hdr.uw_coherence >= 0.70 || trk_hdr.fine_cfo_hz.abs() < 1.2 {
            trk_hdr.fine_cfo_hz
        } else {
            0.0
        };
        let cfo_so_far = sync.cfo_hz + hdr_fine_cfo;
        let bb_c2 = Self::derotate(&sig_clean, cfo_so_far, self.fs_bb);
        let mf_hdr = fast_matched_filter_bb(&bb_c2, geom.sps, geom.alpha, RRC_SPAN_SYM);
        let hdr_rx_syms_raw = sample_symbols_fractional(
            &mf_hdr,
            hdr_start_bb,
            geom.n_uw + geom.hdr_blocks * n_block,
            geom.sps,
        );
        let (hdr_rx_syms, _) = suppress_narrowband_qrm(&hdr_rx_syms_raw, narrow);
        let (hdr_opt, est_snr_hdr, evm_hdr) = self.decode_header_with_combining(
            &hdr_rx_syms,
            geom.hdr_blocks,
            geom.n_data,
            geom.n_uw,
            geom.l_pre,
            geom.l_post,
            narrow,
            carrier_hz,
            blk_cfg.llr_clip,
        );

        let hdr = match hdr_opt {
            Some(h) => h,
            None => {
                return HarqRxResult::header_failed(
                    sync,
                    trk_hdr,
                    cfo_so_far,
                    est_snr_hdr,
                    0.0,
                    carrier_hz,
                );
            }
        };

        // Header-Only Micro-Beacon (n_payload_blocks == 0)
        if hdr.is_beacon || hdr.n_payload_blocks == 0 {
            let (tau_rms_ms, dop_coh) = measure_uw_channel_metrics(
                &hdr_rx_syms,
                geom.hdr_blocks,
                geom.n_data,
                geom.n_uw,
                geom.l_pre,
                geom.l_post,
                geom.baud,
            );
            let cir_hdr = estimate_uw_cirs(
                &hdr_rx_syms,
                geom.hdr_blocks,
                geom.n_data,
                geom.n_uw,
                geom.l_pre,
                geom.l_post,
            );
            let h_prof =
                summarize_h_profile_db(&cir_hdr.h_blocks, geom.hdr_blocks, n_block, H_PROFILE_BINS);
            let est_dop_hz = doppler_hz_from_coherence(dop_coh, (n_block as f64) / geom.baud);
            let sro = trk_hdr.sro_ppm;
            return HarqRxResult {
                detected: true,
                header_ok: true,
                payload_ok: true,
                header: Some(hdr),
                payload: Vec::new(),
                rv: 0,
                harq_combined: false,
                harq_rv_count: 1,
                next_rv_needed: 0,
                total_cfo_hz: cfo_so_far,
                sro_ppm: sro,
                est_snr_db: est_snr_hdr,
                evm_db: evm_hdr,
                hum_freq_hz: 0.0,
                hum_gain_db: 0.0,
                delay_spread_ms: tau_rms_ms,
                doppler_coherence: dop_coh,
                est_doppler_hz: est_dop_hz,
                ch_h_profile_db: h_prof,
                est_noise_var: cir_hdr.est_noise_var,
                blanked_fraction: hdr_blanked_frac,
                carrier_hz,
                sync: Some(sync),
                tracking: Some(trk_hdr),
                raw_decoded_bytes: Vec::new(),
                eq_symbols: Vec::new(),
            };
        }

        // Reject CRC-valid but self-inconsistent headers (gear/mode mismatch, or n_payload_blocks
        // that disagrees with payload_len): decoding them would index past the LLR buffer.
        let spec = gear_spec(hdr.gear_id);
        let expected_blocks =
            Self::expected_payload_blocks(hdr.gear_id, hdr.payload_len as usize, hdr.rv);
        if spec.narrow_mode != narrow
            || hdr.narrow_mode != narrow
            || hdr.n_payload_blocks as usize != expected_blocks
        {
            return HarqRxResult::header_failed(
                sync,
                trk_hdr,
                cfo_so_far,
                est_snr_hdr,
                evm_hdr,
                carrier_hz,
            );
        }

        // 3. Full active-burst blanking + earliest-path alignment + CFO/SRO tracking + UW hum cancellation
        let n_pay_blocks = hdr.n_payload_blocks as usize;
        let n_total_blocks = geom.hdr_blocks + n_pay_blocks;
        let burst_lo = (hdr_start_bb.floor() as isize - (4 * geom.sps) as isize).max(0) as usize;
        let burst_hi = ((hdr_start_bb
            + ((geom.n_uw + n_total_blocks * n_block + 4) * geom.sps) as f64)
            .ceil() as usize)
            .min(rx_bb.len());
        let mut sig_clean = rx_bb.to_vec();
        let mut burst_blanked_frac = hdr_blanked_frac;
        if burst_hi > burst_lo + 64 {
            let (cleaned, bf) = apply_qrn_blanker(&rx_bb[burst_lo..burst_hi], &blk_cfg);
            sig_clean[burst_lo..burst_hi].copy_from_slice(&cleaned);
            burst_blanked_frac = bf;
        }
        let bb_c2 = Self::derotate(&sig_clean, cfo_so_far, self.fs_bb);
        let mf_full_pre = fast_matched_filter_bb(&bb_c2, geom.sps, geom.alpha, RRC_SPAN_SYM);
        let pay_origin = refine_earliest_path_from_uws(
            &mf_full_pre,
            hdr_start_bb,
            n_total_blocks,
            geom.n_data,
            geom.n_uw,
            geom.sps,
            geom.l_pre,
            geom.l_post,
            ZC_ROOT,
        );
        let trk_full = track_fine_cfo_and_sro_from_uws(
            &bb_c2,
            pay_origin,
            n_total_blocks,
            geom.n_data,
            geom.n_uw,
            geom.baud,
            geom.alpha,
            self.fs_bb,
            ZC_ROOT,
        );
        let full_fine_cfo = if trk_full.uw_coherence >= 0.70 || trk_full.fine_cfo_hz.abs() < 1.0 {
            trk_full.fine_cfo_hz
        } else {
            0.0
        };
        let mut total_cfo = cfo_so_far + full_fine_cfo;
        let sro_ppm = trk_full.sro_ppm;
        let bb_final = Self::derotate(&sig_clean, total_cfo, self.fs_bb);

        let est_drift_syms = sro_ppm.abs() * 1e-6 * ((n_total_blocks * n_block) as f64);
        let (mf_final, start_final) =
            if est_drift_syms > 0.04 && sro_ppm.abs() > 5.0 && trk_full.uw_coherence >= 0.65 {
                let origin_floor = pay_origin.floor().max(0.0) as usize;
                let pre_pad = origin_floor.min(256);
                let anchor = origin_floor - pre_pad;
                let rate_ratio = 1.0 + sro_ppm * 1e-6;
                let sub_corr = resample_fractional_sro(&bb_final[anchor..], rate_ratio);
                let local_start = (pay_origin - (anchor as f64)) / rate_ratio;
                let trk_post = track_fine_cfo_and_sro_from_uws(
                    &sub_corr,
                    local_start,
                    n_total_blocks,
                    geom.n_data,
                    geom.n_uw,
                    geom.baud,
                    geom.alpha,
                    self.fs_bb,
                    ZC_ROOT,
                );
                total_cfo += trk_post.fine_cfo_hz;
                let sub_derot = Self::derotate(&sub_corr, trk_post.fine_cfo_hz, self.fs_bb);
                let mf = fast_matched_filter_bb(&sub_derot, geom.sps, geom.alpha, RRC_SPAN_SYM);
                (mf, local_start)
            } else {
                let mf = fast_matched_filter_bb(&bb_final, geom.sps, geom.alpha, RRC_SPAN_SYM);
                (mf, pay_origin)
            };

        let all_rx_syms_raw = sample_symbols_fractional(
            &mf_final,
            start_final,
            geom.n_uw + n_total_blocks * n_block,
            geom.sps,
        );
        let (all_rx_syms_notched, n_notches) = suppress_narrowband_qrm(&all_rx_syms_raw, narrow);
        // The notcher can mistake a data-induced spectral line (long runs of identical payload
        // bytes; there is no TX scrambler) for CW QRM and notch the wanted signal. When it fired,
        // also keep the un-notched stream and fall back to it if the notched decode fails.
        let prep_stream = |syms: &[Complex64]| -> PreparedStream {
            let (all_rx_syms, hum_f0, hum_gain_db) = cancel_uw_mains_hum(
                syms,
                n_total_blocks,
                geom.n_data,
                geom.n_uw,
                geom.l_pre,
                geom.l_post,
                geom.baud,
            );
            let (tau_rms_ms, dop_coh) = measure_uw_channel_metrics(
                &all_rx_syms,
                n_total_blocks,
                geom.n_data,
                geom.n_uw,
                geom.l_pre,
                geom.l_post,
                geom.baud,
            );
            let est_dop_hz = doppler_hz_from_coherence(dop_coh, (n_block as f64) / geom.baud);
            PreparedStream {
                all_rx_syms,
                hum_f0,
                hum_gain_db,
                tau_rms_ms,
                dop_coh,
                est_dop_hz,
            }
        };
        let mut preps = vec![prep_stream(&all_rx_syms_notched)];
        if n_notches > 0 {
            preps.push(prep_stream(&all_rx_syms_raw));
        }
        let pay_start = geom.hdr_blocks * n_block;

        // 4. Payload equalization + Type-II IR-HARQ soft-LLR combining
        let harq_codec = get_ir_harq_codec(spec.code_rate);
        let n_cw = (((hdr.payload_len as usize) + 4) * 8)
            .div_ceil(harq_codec.k_bits())
            .max(1);
        let rv = hdr.rv;
        let bits_per_cw = harq_codec.rv_bit_length(rv);
        let total_coded_bits = n_cw * bits_per_cw;
        let rv_tag = interleaver_tag_for_rv(rv);
        let (_, inv_perm) = closed_form_interleaver(total_coded_bits, rv_tag);

        let key: SoftBufKey = (hdr.callsign.clone(), hdr.seq_num, hdr.gear_id, hdr.payload_len);
        let has_existing = self.soft_buf.contains_key(&key);

        // Fast path: fresh self-decodable RV0 or RV3 tries 3-pass Turbo TV-MMSE/FDE first
        if (rv == 0 || rv == 3) && !has_existing {
            for prep in &preps {
                let fast = equalize_and_decode_blocks(
                    &prep.all_rx_syms[pay_start..],
                    n_pay_blocks,
                    geom.n_data,
                    geom.n_uw,
                    geom.l_pre,
                    geom.l_post,
                    spec.modulation,
                    spec.code_rate,
                    n_cw,
                    rv_tag,
                    turbo_passes,
                    self.ldpc_max_iter,
                    blk_cfg.llr_clip,
                );
                let raw_bytes = bits_to_bytes(&fast.info_bits);
                let (payload, pay_ok) =
                    unpack_payload_with_crc32(&raw_bytes, hdr.payload_len as usize);
                if pay_ok {
                    let eq_cap = fast.eq_data.len().min(512);
                    return HarqRxResult {
                        detected: true,
                        header_ok: true,
                        payload_ok: true,
                        header: Some(hdr),
                        payload,
                        rv,
                        harq_combined: false,
                        harq_rv_count: 1,
                        next_rv_needed: 0,
                        total_cfo_hz: total_cfo,
                        sro_ppm,
                        est_snr_db: fast.est_snr_db,
                        evm_db: fast.evm_db,
                        hum_freq_hz: prep.hum_f0,
                        hum_gain_db: prep.hum_gain_db,
                        delay_spread_ms: prep.tau_rms_ms,
                        doppler_coherence: prep.dop_coh,
                        est_doppler_hz: prep.est_dop_hz,
                        ch_h_profile_db: fast.ch_h_profile_db,
                        est_noise_var: fast.est_noise_var,
                        blanked_fraction: burst_blanked_frac,
                        carrier_hz,
                        sync: Some(sync),
                        tracking: Some(trk_full),
                        raw_decoded_bytes: Vec::new(),
                        eq_symbols: fast.eq_data[..eq_cap].to_vec(),
                    };
                }
            }
        }

        // Soft-buffer HARQ combining path (RV0 fail, or RV1/RV2/RV3 repair). Each candidate stream
        // is combined into a copy of the soft entry; the first that passes CRC wins, otherwise the
        // candidate with the best post-EQ EVM is the one kept in the HARQ buffer.
        let base_entry = self.soft_buf.get(&key).cloned().unwrap_or_else(|| {
            HarqSoftEntry::new(hdr.seq_num, hdr.gear_id, hdr.payload_len, spec.code_rate, n_cw)
        });
        let plen = hdr.payload_len as usize;
        let mut chosen: Option<SoftCandidate> = None;
        for (idx, prep) in preps.iter().enumerate() {
            let eq = equalize_blocks_to_llrs(
                &prep.all_rx_syms[pay_start..],
                n_pay_blocks,
                geom.n_data,
                geom.n_uw,
                geom.l_pre,
                geom.l_post,
                spec.modulation,
                blk_cfg.llr_clip,
            );
            let llrs_cw: Vec<f64> = inv_perm.iter().map(|&i| eq.llrs[i]).collect();
            let mut entry = base_entry.clone();
            entry.add_llrs(rv, &llrs_cw);
            let (info_hat, _) = entry.decode_combined(self.ldpc_max_iter.max(35), blk_cfg.llr_clip);
            let all_dec_bytes = bits_to_bytes(&info_hat);
            let (payload, pay_ok) = unpack_payload_with_crc32(&all_dec_bytes, plen);
            let better = match &chosen {
                None => true,
                Some(c) => pay_ok || (!c.pay_ok && eq.evm_db < c.eq.evm_db),
            };
            if better {
                chosen = Some(SoftCandidate {
                    prep_idx: idx,
                    eq,
                    entry,
                    payload,
                    pay_ok,
                    raw_dec_bytes: all_dec_bytes[..plen.min(all_dec_bytes.len())].to_vec(),
                });
            }
            if pay_ok {
                break;
            }
        }
        let SoftCandidate {
            prep_idx,
            eq,
            entry,
            payload,
            pay_ok,
            raw_dec_bytes,
        } = chosen.expect("at least one candidate stream");
        let prep = &preps[prep_idx];
        let rv_count = entry.rv_count;
        let next_rv = entry.next_requested_rv();

        if pay_ok {
            self.soft_buf.remove(&key);
            self.soft_order.retain(|k| k != &key);
        } else {
            if !self.soft_buf.contains_key(&key) {
                while self.soft_buf.len() >= self.max_harq_entries {
                    if let Some(old_k) = self.soft_order.pop_front() {
                        self.soft_buf.remove(&old_k);
                    } else {
                        break;
                    }
                }
                self.soft_order.push_back(key.clone());
            }
            self.soft_buf.insert(key, entry);
        }

        let eq_cap = eq.eq_data.len().min(512);
        HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: pay_ok,
            header: Some(hdr),
            payload: if pay_ok { payload } else { Vec::new() },
            rv,
            harq_combined: rv_count > 1,
            harq_rv_count: rv_count,
            next_rv_needed: if pay_ok { 0 } else { next_rv },
            total_cfo_hz: total_cfo,
            sro_ppm,
            est_snr_db: eq.est_snr_db,
            evm_db: eq.evm_db,
            hum_freq_hz: prep.hum_f0,
            hum_gain_db: prep.hum_gain_db,
            delay_spread_ms: prep.tau_rms_ms,
            doppler_coherence: prep.dop_coh,
            est_doppler_hz: prep.est_dop_hz,
            ch_h_profile_db: eq.ch_h_profile_db,
            est_noise_var: eq.est_noise_var,
            blanked_fraction: burst_blanked_frac,
            carrier_hz,
            sync: Some(sync),
            tracking: Some(trk_full),
            raw_decoded_bytes: if pay_ok { Vec::new() } else { raw_dec_bytes },
            eq_symbols: eq.eq_data[..eq_cap].to_vec(),
        }
    }

    /// Downconvert real USB-DATA audio (e.g. 48 kHz mono) -> 19.2 kHz baseband and decode.
    #[allow(clippy::too_many_arguments)]
    pub fn decode_harq_usb_audio(
        &mut self,
        audio: &[f64],
        fs_audio: f64,
        carrier_hz: f64,
        mode: DecodeMode,
        max_cfo_hz: f64,
        blanker: Option<BlankerConfig>,
        turbo_passes: usize,
    ) -> HarqRxResult {
        let bb = usb_audio_to_baseband(audio, fs_audio, carrier_hz);
        let mut res = self.decode_harq_baseband(&bb, mode, max_cfo_hz, blanker, turbo_passes, carrier_hz);
        res.carrier_hz = carrier_hz;
        res
    }

    /// Convenience default carrier (`1500 Hz`) burst encode.
    pub fn encode_harq_burst_default(
        &self,
        payload: &[u8],
        gear_id: GearId,
        callsign: &str,
        seq_num: u16,
        rv: u8,
    ) -> Result<TxBurst, PhyError> {
        self.encode_harq_burst(
            payload,
            gear_id,
            callsign,
            seq_num,
            rv,
            USB_CARRIER_HZ as f64,
            -1.5,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    #[test]
    fn expected_payload_blocks_matches_encoder_for_all_gears_and_rvs() {
        let modem = HarqPhyModem::default();
        for &len in &[0usize, 1, 49, 300, 1500] {
            let payload = vec![0xA5u8; len];
            for gear in GearId::ALL {
                for rv in 0u8..=3 {
                    let tx = match modem.encode_harq_burst_default(&payload, gear, "NT7S-1", 1, rv) {
                        Ok(tx) => tx,
                        Err(PhyError::PayloadTooLarge { .. }) => continue,
                        Err(e) => panic!("{e}"),
                    };
                    assert_eq!(
                        tx.header.n_payload_blocks as usize,
                        HarqPhyModem::expected_payload_blocks(gear, len, rv),
                        "{} rv{rv} len={len}",
                        gear.as_str()
                    );
                }
            }
        }
    }

    /// A CRC-valid header whose `payload_len` needs far more blocks than `n_payload_blocks`
    /// must be rejected, not index past the LLR buffer and panic.
    #[test]
    fn inconsistent_header_is_rejected_without_panic() {
        let modem = HarqPhyModem::default();
        let gear = GearId::G4;
        let spec = gear_spec(gear);
        let geom = mode_geom(spec.narrow_mode);
        let n_pay_blocks = 2usize;
        let pts = &get_constellation(spec.modulation).points;
        // Pseudo-random (non-periodic) payload symbols so the payload doesn't look like sync.
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let pay_syms: Vec<Complex64> = (0..n_pay_blocks * geom.n_data)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                pts[((state >> 33) as usize) % pts.len()]
            })
            .collect();

        for rv in [0u8, 1] {
            let hdr = BurstHeader {
                gear_id: gear,
                narrow_mode: spec.narrow_mode,
                n_payload_blocks: n_pay_blocks as u8,
                payload_len: 2000,
                callsign: "NT7S-7".to_owned(),
                seq_num: 42,
                version: L1_WIRE_VERSION,
                rv,
                is_beacon: false,
                beacon: None,
            };
            assert!(HarqPhyModem::expected_payload_blocks(gear, 2000, rv) > n_pay_blocks);
            let tx = modem
                .assemble_burst(hdr, &pay_syms, USB_CARRIER_HZ as f64, -1.5)
                .unwrap();
            let mut rx = vec![Complex64::new(0.0, 0.0); 2400];
            rx.extend_from_slice(&tx.baseband_iq);
            rx.extend(std::iter::repeat_n(Complex64::new(0.0, 0.0), 2400));

            let mut dec = HarqPhyModem::default();
            let res =
                dec.decode_harq_baseband(&rx, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
            assert!(res.detected, "rv{rv}: burst not detected");
            assert!(!res.header_ok && !res.payload_ok && res.header.is_none(), "rv{rv}");
            assert!(dec.soft_buf.is_empty(), "rv{rv}: malformed header must not touch HARQ buffer");
        }
    }

    /// Deterministic xorshift-based payload / Gaussian noise helpers for the notch tests.
    struct TestRng(u64);
    impl TestRng {
        fn next_u64(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn uniform(&mut self) -> f64 {
            ((self.next_u64() >> 11) as f64 + 0.5) / (1u64 << 53) as f64
        }
        fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| (self.next_u64() & 0xFF) as u8).collect()
        }
        fn gauss(&mut self) -> f64 {
            let (u1, u2) = (self.uniform(), self.uniform());
            (-2.0 * u1.ln()).sqrt() * (TAU * u2).cos()
        }
    }

    /// Pad a burst with silence and add AWGN at `snr_db` in the 2400 Hz signal bandwidth
    /// (`None` = noiseless) plus an optional CW tone `(offset_hz, amplitude re. RMS signal)`.
    fn channel(iq: &[Complex64], snr_db: Option<f64>, tone: Option<(f64, f64)>, rng: &mut TestRng) -> Vec<Complex64> {
        let mut rx = vec![Complex64::new(0.0, 0.0); 2400];
        rx.extend_from_slice(iq);
        rx.extend(std::iter::repeat_n(Complex64::new(0.0, 0.0), 2400));
        let p_sig = iq.iter().map(|z| z.norm_sqr()).sum::<f64>() / iq.len() as f64;
        if let Some(snr) = snr_db {
            let var = p_sig * (BASEBAND_FS_HZ as f64 / 2400.0) / 10f64.powf(snr / 10.0);
            let sd = (var / 2.0).sqrt();
            for z in rx.iter_mut() {
                *z += Complex64::new(rng.gauss() * sd, rng.gauss() * sd);
            }
        }
        if let Some((f, amp)) = tone {
            let a = amp * p_sig.sqrt();
            for (i, z) in rx.iter_mut().enumerate() {
                let ph = TAU * f * i as f64 / BASEBAND_FS_HZ as f64;
                *z += Complex64::new(ph.cos(), ph.sin()) * a;
            }
        }
        rx
    }

    /// Low-entropy payloads (long runs of identical bytes; no TX scrambler) put a spectral line
    /// in the symbol stream that the CW notcher mistakes for QRM. Decoding must fall back to the
    /// un-notched stream instead of failing every RV at G3+.
    #[test]
    fn low_entropy_payloads_decode_despite_cw_notcher_false_trigger() {
        let modem = HarqPhyModem::default();
        let mut rng = TestRng(0x1234_5678_9ABC_DEF1);
        let mut half_zero = vec![0u8; 300];
        half_zero.extend(rng.bytes(300));
        for gear in [GearId::G3, GearId::G4, GearId::G7] {
            for (name, payload) in [("zeros", vec![0u8; 600]), ("ff", vec![0xFFu8; 600]), ("half-zero", half_zero.clone())] {
                let tx = modem.encode_harq_burst_default(&payload, gear, "NT7S", 7, 0).unwrap();
                let rx = channel(&tx.baseband_iq, Some(32.0), None, &mut rng);
                let mut dec = HarqPhyModem::default();
                let res = dec.decode_harq_baseband(&rx, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
                assert!(res.header_ok, "{} {name}: header", gear.as_str());
                assert!(res.payload_ok, "{} {name}: low-entropy payload must decode", gear.as_str());
                assert_eq!(res.payload, payload);
            }
        }

        // Soft-combining path: an RV0 of an all-zero payload below G7 threshold fails, then RV1
        // must combine and decode even though the notcher fires on both.
        let payload = vec![0u8; 600];
        let rv0 = modem.encode_harq_burst_default(&payload, GearId::G7, "NT7S", 9, 0).unwrap();
        let rv1 = modem.encode_harq_burst_default(&payload, GearId::G7, "NT7S", 9, 1).unwrap();
        let mut dec = HarqPhyModem::default();
        let r0 = dec.decode_harq_baseband(&channel(&rv0.baseband_iq, Some(20.0), None, &mut rng), DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(r0.header_ok && !r0.payload_ok, "RV0 at 20 dB should fail G7");
        let r1 = dec.decode_harq_baseband(&channel(&rv1.baseband_iq, Some(22.0), None, &mut rng), DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(r1.payload_ok && r1.harq_combined, "RV0+RV1 soft combine must decode");
        assert_eq!(r1.payload, payload);
        assert!(dec.soft_buf.is_empty());
    }

    /// The fallback must not cost the notcher its real job: a strong in-band CW carrier.
    #[test]
    fn cw_notcher_still_rescues_random_payload_under_strong_carrier() {
        let modem = HarqPhyModem::default();
        let mut rng = TestRng(0x0BAD_F00D_DEAD_BEEF);
        let payload = rng.bytes(400);
        let tx = modem.encode_harq_burst_default(&payload, GearId::G4, "NT7S", 3, 0).unwrap();
        let rx = channel(&tx.baseband_iq, Some(28.0), Some((500.0, 2.0)), &mut rng);
        let mut dec = HarqPhyModem::default();
        let res = dec.decode_harq_baseband(&rx, DecodeMode::Wide, 250.0, None, 3, USB_CARRIER_HZ as f64);
        assert!(res.payload_ok, "G4 under a +6 dB CW carrier must still decode via the notcher");
        assert_eq!(res.payload, payload);
    }

    #[test]
    fn clear_harq_entry_normalizes_callsign_consistently() {
        let mut modem = HarqPhyModem::default();
        let k1: SoftBufKey = ("NT7S-7".to_owned(), 10, GearId::G4, 49);
        let k2: SoftBufKey = ("NT7S-7".to_owned(), 11, GearId::G4, 49);
        modem.soft_buf.insert(
            k1.clone(),
            HarqSoftEntry::new(10, GearId::G4, 49, CodeRate::R3_4, 1),
        );
        modem.soft_order.push_back(k1.clone());
        modem.soft_buf.insert(
            k2.clone(),
            HarqSoftEntry::new(11, GearId::G4, 49, CodeRate::R3_4, 1),
        );
        modem.soft_order.push_back(k2.clone());

        modem.clear_harq_entry("  nt7s-7 ", 10);
        assert!(!modem.soft_buf.contains_key(&k1));
        assert!(modem.soft_buf.contains_key(&k2));
        assert_eq!(modem.soft_order.len(), 1);

        modem.clear_peer_entries(" nt7s-7");
        assert!(modem.soft_buf.is_empty());
        assert!(modem.soft_order.is_empty());
    }
}
