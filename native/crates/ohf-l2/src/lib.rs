//! `ohf-l2` — L2 Wire v2 (`0x32`) ARQ/IR-HARQ/ACM link engine, Part 97 compliance,
//! file transfer framing, QSO/ADIF/APRS formatting, and telemetry for `open-hf-2800`.

pub mod acm;
pub mod backend;
pub mod bulletin;
pub mod callsign;
pub mod cbor;
pub mod clock;
pub mod engine;
pub mod file_transfer;
pub mod frames;
pub mod mac;
pub mod qso;
pub mod qsy;
pub mod regulatory;
pub mod telemetry;
pub mod tx_quality;

pub use acm::{
    gear_profile, recommend_narrow_gear_for_channel, recommend_narrow_gear_for_snr, AcmController,
    GearProfile, GEAR_LADDER, NARROW_GEAR_LADDER,
};
pub use backend::{
    burst_overlaps_session, BusyLevelsSnapshot, CatStatusSnapshot, ContinuousTxResult, L2RigBackend, RxBurstPacket,
    RxHealthSnapshot, SimChannelHub, SimImpairmentFn, SimRigBackend,
};
pub use bulletin::{
    pack_bulletin_op, unpack_bulletin_op, BulletinEvent, BulletinManager, BulletinOp, RxBulletin,
    TxBulletin, DEFAULT_BULLETIN_BLOCK_NARROW, DEFAULT_BULLETIN_BLOCK_WIDE,
};
pub use callsign::{
    is_anycast_dest, pack_callsign_6b, pack_callsign_8b, unpack_callsign_6b, unpack_callsign_8b,
    CallsignAddress, CallsignError, StationIdTracker, ANYCAST_DESTINATIONS, CALLSIGN_MAX_CHARS,
};
pub use cbor::{
    cbor_dumps, cbor_loads, compress_payload, decompress_payload, decompress_payload_bounded,
    supported_comp_names, CodecError, COMP_NONE, COMP_ZLIB, COMP_ZSTD,
    MAX_DECOMPRESSED_PAYLOAD_BYTES,
};
pub use clock::{Clock, MonoTime, SimClock, WallClock};
pub use engine::{
    build_calibration_waveform, busy_band_key, busy_sensitivity_settings, BeaconConfig,
    BeaconRxInfo, BusySensitivitySettings, DgramAckInfo, DgramRxMeta, EngineCallbacks,
    EngineConfig, EngineError, HeardStation, LinkState, OpenHFLinkEngine, QsyProposeError,
    StreamState, TalkgroupRxEvent, CAP_STREAM_ABORT,
};
pub use mac::{
    estimate_burst_airtime_sec, nav_reservation_for_overheard, normalize_talkgroup,
    pack_relay_envelope, unpack_relay_envelope, RelayEnvelope, SharedChannelMac, CSMA_CW_MAX,
    CSMA_CW_MIN, CSMA_DIFS_SEC, CSMA_SLOT_SEC, MAX_NAV_SEC, RELAY_MIN_INTERVAL_SEC,
};
pub use file_transfer::{
    pack_file_bytes_payload, pack_file_stream_payload, peek_file_header,
    unpack_file_stream_payload, AutoFileReceiver, FileHeader, FileRxEvent, FileTransferError,
    FILE_STREAM_ID,
};
pub use frames::{
    make_flags, make_flags_default, pack_l2_frame, unpack_l2_frame, unpack_partial_data_burst,
    FrameError, FrameFlags, FrameType, L2Frame, PartialBurstResult, SubFrame, DGRAM_HDR_BYTES,
    FLAG_ACK_REQ, FLAG_COMP_MASK, FLAG_EOT_ID, FLAG_FIN, FLAG_NARROW, FLAG_RV_MASK, FLAG_RV_SHIFT,
    FLAG_TX_EPOCH, FLAG_URGENT, L2_HDR_BYTES, L2_MAGIC_VER, MAX_BURST_SUBFRAMES, SACK_BIN_BYTES,
    SUBFRAME_HDR_BYTES,
};
pub use qso::{
    append_adif_log, format_adif_record, format_aprs_tnc2, format_qso_human, freq_hz_to_band,
    gear_1cw_user_bytes, pack_qso_cbor, unpack_qso_cbor, AdifRecordInput, QsoError, QsoMessage,
};
pub use backend::{RxAudioProbe, RxRailClipReport};
pub use qsy::{
    freq_to_band_name, normalize_auto_bands, pack_qsy_ack_meta, pack_qsy_req_meta,
    qsy_proposal_timing, unpack_qsy_ack_meta, unpack_qsy_req_meta, QsyAckPayload, QsyAckStage,
    QsyConfig, QsyPhaseEvent, QsyReqPayload, QsyRole, QsyState, QSY_DEFAULT_FALLBACK_SEC,
    QSY_MAX_FALLBACK_SEC, QSY_MIN_FALLBACK_SEC, QSY_SAME_BAND_AUTO_MAX_DELTA_HZ, VALID_AUTO_BANDS,
};
pub use regulatory::{
    emission_bw_hz, emission_bw_hz_for_profile, evaluate_bandplan_advisory, evaluate_tx_policy,
    evaluate_tx_policy_with_profile, in_6m_cw_only_segment, in_acds_narrow_subband,
    in_acds_wide_subband, in_auto_beacon_subband, in_hf_data_no_phone_segment,
    in_hf_phone_no_data_segment, in_profile_acds_narrow, in_profile_acds_wide,
    in_profile_auto_beacon, in_us_60m_channel, rf_edges_hz, rf_edges_hz_for_profile,
    TxPolicyDecision, TxPolicyInput, ACDS_WIDE_HF_SEGMENTS_HZ, HF_ACDS_NARROW_SEGMENTS_HZ,
    HF_AUTO_BEACON_SEGMENTS_HZ, HF_DATA_NO_PHONE_SEGMENTS_HZ, HF_PHONE_NO_DATA_SEGMENTS_HZ,
    US_60M_CHANNELS_HZ, VHF_6M_CW_ONLY_SEGMENTS_HZ,
};
pub use telemetry::{write_wav_mono_16bit, FieldTrialLogger, DEFAULT_MAX_FAILED_WAVS};
pub use tx_quality::{TxQualityMonitor, CLEAN_EVM_DB, MIN_REPORTS_FOR_HINT, POOR_EVM_DB};
