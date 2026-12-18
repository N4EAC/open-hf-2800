//! `ohf-phy` — Frozen L1 Wire v2 (`0x42`) physical layer for `open-hf-2800`.
//!
//! Bit-exact Rust port of `UW-SC-FDE`, `APSK`, `N=576` QC-LDPC, Type-II IR-HARQ (`RV0`–`RV3`),
//! asynchronous LFSR preamble sync, adaptive TV-MMSE/Turbo-FDE equalization, blind UW mains-hum
//! cancellation, Header-Only Micro-Beacons, and § 97.119(b)(1) raised-cosine CW ID.

pub mod blanker;
pub mod constellations;
pub mod cw_id;
pub mod deep_snr;
pub mod equalizer;
pub mod filters;
pub mod framing;
pub mod harq;
pub mod hum;
pub mod ldpc;
mod linalg;
pub mod modem;
pub mod simd;
pub mod sync;
pub mod tables;

pub use blanker::{apply_qrn_blanker, BlankerConfig, BlankerMode};
pub use constellations::{
    demap_hard, demap_llr_max_log, get_constellation, map_bits, soft_symbols_from_llrs,
    Constellation,
};
pub use equalizer::{
    doppler_hz_from_coherence, estimate_uw_cirs, measure_uw_channel_metrics,
    summarize_h_profile_db, UwCirEstimate, H_PROFILE_BINS,
};
pub use cw_id::{
    cw_callsign_text, generate_cw_audio, CwAudioParams, CwIdError, CW_ID_DEFAULT_AMPLITUDE,
    CW_ID_DEFAULT_TONE_HZ, CW_ID_DEFAULT_WPM, CW_ID_MAX_WPM, CW_ID_MIN_WPM,
};
pub use deep_snr::{
    append_ohfd_crc24, decimate_audio_to_ohfd_baseband, decode_ohfd_audio, decode_ohfd_baseband,
    encode_ohfd_ldpc, encode_ohfd_symbols, modulate_ohfd_audio, modulate_ohfd_complex,
    ohfd_whitening_bits, pack_ohfd_frame, pack_power_dbm, unpack_ohfd_frame, unpack_power_dbm,
    verify_ohfd_crc24, OhfdDecodeResult, OhfdDecoderStage, OhfdError, OhfdFrame, OhfdModConfig,
    OhfdPayload, OhfdRxConfig, OhfdStreamingDecimator, OhfdTier, OHFD_BASEBAND_FS_HZ,
    OHFD_CODE_BITS, OHFD_CODE_BYTES,
    OHFD_COSTAS, OHFD_DEFAULT_CENTER_HZ, OHFD_INFO_BITS, OHFD_INFO_BYTES, OHFD_LDPC_G_CIRC,
    OHFD_LDPC_H_BASE, OHFD_MSG_BITS, OHFD_MSG_BYTES, OHFD_POWER_TABLE_DBM, OHFD_SUBBAND_BW_HZ,
    OHFD_TOTAL_SYMBOLS,
};
pub use framing::{
    bits_to_bytes, bytes_to_bits, crc16_ccitt, crc24q, crc32_ieee, pack_beacon_48b, pack_header,
    pack_maidenhead_grid, pack_payload_with_crc32, unpack_beacon_48b, unpack_header,
    unpack_maidenhead_grid, unpack_payload_with_crc32, BeaconInfo, BurstHeader, FramingError,
};
pub use harq::{get_ir_harq_codec, HarqSoftEntry, IrHarqCodec};
pub use hum::{cancel_uw_mains_hum, suppress_narrowband_qrm};
pub use ldpc::{get_ldpc_code, LdpcDecodeResult, QcLdpcCode};
pub use linalg::sample_symbols_fractional;
pub use modem::{DecodeMode, HarqPhyModem, HarqRxResult, PhyError, TxBurst};
pub use ohf_proto::GearId;
pub use sync::{
    acquire_preamble, refine_earliest_path_from_uws, track_fine_cfo_and_sro_from_uws,
    SyncAcquisition, TrackingEstimate,
};
pub use tables::{
    closed_form_interleaver, gear_spec, interleaver_tag_for_rv, lfsr_filler_bits,
    lfsr_preamble_symbols, mode_geom, zadoff_chu_sequence, CodeRate, ConstellationId, GearSpec,
    ModeGeom, L1_HEADER_BYTES, L1_HEADER_MAGIC_VER, L1_WIRE_VERSION,
};
