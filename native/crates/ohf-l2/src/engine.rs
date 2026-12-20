//! Half-duplex Layer 2 ARQ / IR-HARQ / ACM / Multiplexed Stream Engine (`OpenHFLinkEngine`).
//!
//! Direct port of `modem/open_hf_l2/link_engine.py` (`v0.4.0-beta.9` parity), including:
//! - 1-RTT session setup (`CONNECT` <-> `CONN_ACK`), `CONN_BUSY` & silent-peer liveness probe
//! - Type-II IR-HARQ (`RV0 -> RV1 -> RV2 -> RV3`) and selective multi-subframe `DATA_BURST`
//! - Closed-loop ACM (`G0..G7` wide / `G0, N1..N3` 500 Hz narrow) with exact-offset downshift re-chunking
//! - Strict priority multiplexing (`URGENT` Stream #1 chat preempts bulk files)
//! - Resumable streams (`STREAM_RESUME`), `zstd`/`zlib` compression negotiation, connectionless `DGRAM`s
//! - Operator TX Hold, held-TX auto-expiry, stale-context QSY drop, `ABORT`, and `CALIBRATE_TX`
//! - Mandatory 47 CFR § 97.119 Station ID (audio CW ID + `ID_FRAME`) and Part 97 policy enforcement

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use ciborium::Value as CborValue;
use ohf_phy::{
    cw_callsign_text, generate_cw_audio, CwAudioParams, HarqPhyModem, HarqRxResult,
    CW_ID_DEFAULT_TONE_HZ, CW_ID_DEFAULT_WPM,
};
use ohf_proto::{
    default_profile, validate_profile, BandplanProfile, GearId, LinkStatus, StreamId,
    TxHistoryItem, TxQueueItem, AUDIO_FS_HZ, USB_CARRIER_HZ,
};
use serde_json::{json, Map as JsonMap, Value as JsonValue};
use thiserror::Error;

use crate::acm::{recommend_narrow_gear_for_channel, AcmController};
use crate::backend::{L2RigBackend, RxBurstPacket};
use crate::bulletin::{
    unpack_bulletin_op, BulletinEvent, BulletinManager, BulletinOp, TxBulletin,
    DEFAULT_BULLETIN_BLOCK_NARROW, DEFAULT_BULLETIN_BLOCK_WIDE,
};
use crate::callsign::{CallsignAddress, CallsignError, StationIdTracker};
use crate::cbor::{
    cbor_as_bool, cbor_as_f64, cbor_as_i64, cbor_as_str, cbor_kv, cbor_loads, compress_payload,
    decompress_payload, supported_comp_names, COMP_NONE,
};
use crate::clock::{Clock, MonoTime, WallClock};
use crate::frames::{
    pack_l2_frame, unpack_l2_frame, unpack_partial_data_burst, FrameFlags, FrameType, L2Frame,
    SubFrame, MAX_BURST_SUBFRAMES,
};
use crate::mac::{
    nav_reservation_for_overheard, normalize_talkgroup, pack_relay_envelope, unpack_relay_envelope,
    RelayEnvelope, SharedChannelMac, RELAY_BACKOFF_MIN_SEC, RELAY_BACKOFF_SPAN_SEC,
    RELAY_DEDUP_TTL_SEC, RELAY_MIN_INTERVAL_SEC,
};
use crate::qsy::{
    freq_to_band_name, normalize_auto_bands, pack_qsy_ack_meta, pack_qsy_req_meta,
    qsy_proposal_timing, unpack_qsy_ack_meta, unpack_qsy_req_meta, QsyAckPayload, QsyAckStage,
    QsyConfig, QsyCommitGuard, QsyPhaseEvent, QsyReqPayload, QsyRole, QsyState,
    QSY_ACCEPT_TX_TIMEOUT_SEC, QSY_APPROVAL_TIMEOUT_SEC, QSY_DEFAULT_FALLBACK_SEC,
    QSY_MAX_FALLBACK_SEC, QSY_MIN_FALLBACK_SEC, QSY_SAME_BAND_AUTO_MAX_DELTA_HZ,
    QSY_SETTLE_DELAY_SEC,
};
use crate::regulatory::{
    evaluate_bandplan_advisory, evaluate_tx_policy_with_profile, in_profile_acds_narrow,
    in_profile_acds_wide, TxPolicyDecision, TxPolicyInput,
};
use crate::telemetry::FieldTrialLogger;
use crate::tx_quality::TxQualityMonitor;

pub const NARROW_SNR_OFFSET_DB: f64 = 7.8;
pub const NARROW_EST_SNR_FOR_G1_DB: f64 = 10.0;
pub const NARROW_EST_SNR_FOR_N1_DB: f64 = 6.0;
/// Our outbound-path SNR (peer reports on our bursts) is trusted for the asymmetric SACK gear
/// upgrade only if the latest report is at most this old.
pub const SACK_UPGRADE_MAX_REPORT_AGE_SEC: f64 = 120.0;
/// CONNECT / CONN_ACK header flag: this station's wide ACM ladder includes the N1 bridge, so it
/// acts on a `rec_gear` of N1 in a wide session (peers without it ignore that recommendation).
/// Reuses the FIN bit, which has no meaning on these frames, so the handshake costs no extra
/// bytes (a meta entry would push CONNECT / CONN_ACK into a longer G1 burst).
pub const FLAG_WIDE_N1_BRIDGE: u8 = crate::frames::FLAG_FIN;

pub const PEER_SILENT_PROBE_SEC: f64 = 30.0;
pub const PEER_PROBE_ATTEMPTS: u32 = 3;
/// Cap HARQ retries on consecutive zero-response timeout cycles (no NACK / no RV0 heard)
/// to RV0 + RV3 (2 bursts) so a vanished/aborted narrow peer drops in ~60-90 s while live weak
/// peers that send HARQ NACKs still get full `max_harq_attempts`.
pub const SILENT_CYCLE_HARQ_ATTEMPTS: u32 = 2;
pub const CONN_BUSY_COOLDOWN_SEC: f64 = 4.0;
pub const ID_DROP_RETRY_SEC: f64 = 15.0;
/// Maximum time an active session teardown (`DISCONNECT` or EOT `ID_FRAME` / CW ID) may stay held
/// (e.g. under `tx_hold`, continuous incoming burst, or `Connecting` busy channel) before closing locally.
pub const DISCONNECT_MAX_HOLD_SEC: f64 = 5.0;
/// Maximum busy-hold window for a connectionless stale-`DISCONNECT` interrogation reply sent while `IDLE`.
pub const STALE_DISCONNECT_MAX_HOLD_SEC: f64 = 30.0;
pub const BUSY_RELEARN_QSY_HZ: f64 = 100.0;
/// Maximum passive Heard List entries retained (oldest evicted beyond this cap or after `HEARD_TTL_SEC`).
pub const MAX_HEARD_STATIONS: usize = 256;
pub const HEARD_TTL_SEC: f64 = 86_400.0;
/// Maximum out-of-order RX bytes buffered per stream before rejecting further future-offset chunks.
pub const MAX_RX_OOO_BYTES_PER_STREAM: usize = 1_048_576;

const BUSY_BAND_EDGES_HZ: &[(&str, f64, f64)] = &[
    ("160m", 1_800_000.0, 2_000_000.0),
    ("80m", 3_500_000.0, 4_000_000.0),
    ("60m", 5_300_000.0, 5_410_000.0),
    ("40m", 7_000_000.0, 7_300_000.0),
    ("30m", 10_100_000.0, 10_150_000.0),
    ("20m", 14_000_000.0, 14_350_000.0),
    ("17m", 18_068_000.0, 18_168_000.0),
    ("15m", 21_000_000.0, 21_450_000.0),
    ("12m", 24_890_000.0, 24_990_000.0),
    ("10m", 28_000_000.0, 29_700_000.0),
    ("6m", 50_000_000.0, 54_000_000.0),
];

/// Amateur band key (`"20m"`, `"40m|narrow"`, etc.) for per-band BUSY noise memory (`fix11`).
pub fn busy_band_key(dial_hz: Option<f64>, narrow: bool) -> Option<String> {
    let f = dial_hz?;
    for &(name, lo, hi) in BUSY_BAND_EDGES_HZ {
        if (lo..=hi).contains(&f) {
            return Some(if narrow {
                format!("{name}|narrow")
            } else {
                name.to_owned()
            });
        }
    }
    None
}

/// Effective BUSY detector parameters derived from a preset (`"normal"` / `"low"`) + extra dB offset.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BusySensitivitySettings {
    pub offset_db: f64,
    pub votes_needed: usize,
    pub votes_window: usize,
}

/// Resolve a BUSY sensitivity preset (`"normal"` or `"low"`) + extra offset dB (`fix11`).
/// Returns `None` if `preset` is unknown.
pub fn busy_sensitivity_settings(
    preset: &str,
    extra_offset_db: f64,
) -> Option<BusySensitivitySettings> {
    let (base_offset, votes_needed, votes_window) = match preset.trim().to_ascii_lowercase().as_str()
    {
        "normal" => (0.0, 5, 7),
        "low" => (3.0, 7, 9),
        _ => return None,
    };
    let extra = if extra_offset_db.is_finite() {
        extra_offset_db
    } else {
        0.0
    };
    Some(BusySensitivitySettings {
        offset_db: base_offset + extra,
        votes_needed,
        votes_window,
    })
}

const SOLO_STREAM_IDS: [u8; 2] = [StreamId::Voice as u8, StreamId::Image as u8];
const DEFAULT_PEAK_DBFS: f64 = -1.5;
// RX decode settings: must match the Python engine, which calls HARQPhyModem.decode_harq_baseband /
// decode_harq_usb_audio with their defaults (max_cfo_hz=250, turbo_passes=3). The 120 Hz figure in
// rig_io.py applies only to the narrow streaming detectors, not to decoding.
const DEFAULT_MAX_CFO_HZ: f64 = 250.0;
const DEFAULT_TURBO_PASSES: usize = 3;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error(transparent)]
    Callsign(#[from] CallsignError),
    #[error("regulatory block: {0}")]
    Regulatory(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("PHY error: {0}")]
    Phy(String),
    /// A session is already Connecting/Connected: `connect()` never takes it over silently.
    #[error("link busy: {0}")]
    Busy(String),
}

/// Link layer FSM state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    Idle,
    Connecting,
    Connected,
    Disconnecting,
}

impl LinkState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "IDLE",
            Self::Connecting => "CONNECTING",
            Self::Connected => "CONNECTED",
            Self::Disconnecting => "DISCONNECTING",
        }
    }
}

/// Build a seamless 48 kHz loopable calibration waveform (`burst_g4` or `tone`).
pub fn build_calibration_waveform(
    mode: &str,
    callsign: &str,
    narrow_only: bool,
    phy: Option<&HarqPhyModem>,
) -> Result<(Vec<f64>, GearId), EngineError> {
    let m = if mode.trim().is_empty() {
        "burst_g4".to_owned()
    } else {
        mode.trim().to_ascii_lowercase()
    };
    let cal_gear = if narrow_only { GearId::N1 } else { GearId::G4 };
    if m == "tone" {
        let n = AUDIO_FS_HZ as usize;
        let fs = AUDIO_FS_HZ as f64;
        let f_hz = USB_CARRIER_HZ as f64;
        let tone: Vec<f64> = (0..n)
            .map(|i| 0.50 * (2.0 * PI * f_hz * (i as f64) / fs).sin())
            .collect();
        return Ok((tone, cal_gear));
    }
    if m != "burst_g4" {
        return Err(EngineError::InvalidArgument(format!(
            "Unsupported calibration mode: {mode:?} (expected 'burst_g4' or 'tone')"
        )));
    }
    let owned_phy;
    let modem = match phy {
        Some(p) => p,
        None => {
            owned_phy = HarqPhyModem::default();
            &owned_phy
        }
    };
    let msg_len = if narrow_only { 64 } else { 320 };
    let unit = format!("DE {} OPEN-HF-2800 CALIBRATION 73! ", callsign.to_ascii_uppercase());
    let mut msg = Vec::with_capacity(msg_len);
    while msg.len() < msg_len {
        let remain = msg_len - msg.len();
        let bytes = unit.as_bytes();
        msg.extend_from_slice(&bytes[..remain.min(bytes.len())]);
    }
    let tx = modem
        .encode_harq_burst(
            &msg,
            cal_gear,
            &callsign.to_ascii_uppercase(),
            1,
            0,
            USB_CARRIER_HZ as f64,
            DEFAULT_PEAK_DBFS,
        )
        .map_err(|e| EngineError::Phy(e.to_string()))?;
    let mut wav = tx.usb_audio;
    let first_nz = wav.iter().position(|&v| v.abs() > 1e-4);
    let last_nz = wav.iter().rposition(|&v| v.abs() > 1e-4);
    if let (Some(s), Some(e)) = (first_nz, last_nz) {
        wav = wav[s..=e].to_vec();
    }
    let xfade = ((0.005 * AUDIO_FS_HZ as f64) as usize).min(wav.len() / 4);
    if xfade >= 8 {
        let denom = (xfade - 1) as f64;
        let len = wav.len();
        let mut out = Vec::with_capacity(len - xfade);
        for i in 0..xfade {
            let w = 0.5 * (1.0 - (PI * (i as f64) / denom).cos());
            out.push(wav[i] * w + wav[len - xfade + i] * (1.0 - w));
        }
        out.extend_from_slice(&wav[xfade..len - xfade]);
        wav = out;
    }
    Ok((wav, cal_gear))
}

/// Configuration parameters for `OpenHFLinkEngine`.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub callsign: String,
    pub initial_gear: GearId,
    pub min_gear: GearId,
    pub max_gear: GearId,
    pub control_gear: GearId,
    pub ack_timeout_sec: f64,
    pub max_harq_attempts: u32,
    pub max_link_timeouts: u32,
    pub id_interval_sec: f64,
    pub capabilities: Vec<String>,
    pub narrow_only: bool,
    pub narrow_locked: Option<bool>,
    pub unattended: bool,
    pub monitor_dgrams: bool,
    pub ignore_busy: bool,
    pub auto_ack_anycast_dgrams: bool,
    pub dgram_dedup_ttl_sec: f64,
    pub tx_expire_sec: f64,
    pub cw_id_enabled: bool,
    pub cw_id_wpm: f64,
    pub cw_id_tone_hz: f64,
    /// Regional bandplan & regulatory profile (defaults to built-in `us-fcc`).
    pub bandplan_profile: BandplanProfile,
    /// When true, voluntary `bandplan` segment limits are hard-enforced like statutory `legal` limits.
    pub enforce_bandplan: bool,
    /// Coordinated CAT QSY auto-accept policy (same-band & `auto_bands` antenna/ATU whitelist).
    pub qsy_config: QsyConfig,
    /// Optional deterministic seed for internal L2 sequence/session PRNG (tests & virtual-time benchmarks).
    pub deterministic_seed: Option<u64>,
}

/// Station-ID tracker interval for `profile`: one minute of margin under its legal ID interval.
fn profile_id_interval_sec(profile: &BandplanProfile) -> f64 {
    (profile.rules.id_interval_sec as f64 - 60.0).max(60.0)
}

impl EngineConfig {
    pub fn new(callsign: impl Into<String>) -> Self {
        Self {
            callsign: callsign.into(),
            initial_gear: GearId::G2,
            min_gear: GearId::G0,
            max_gear: GearId::G7,
            control_gear: GearId::G1,
            ack_timeout_sec: 4.0,
            max_harq_attempts: 5,
            max_link_timeouts: 3,
            id_interval_sec: 540.0,
            capabilities: vec!["chat".to_owned(), "file".to_owned(), "qso".to_owned()],
            narrow_only: false,
            narrow_locked: None,
            unattended: false,
            monitor_dgrams: false,
            ignore_busy: false,
            auto_ack_anycast_dgrams: false,
            dgram_dedup_ttl_sec: 120.0,
            tx_expire_sec: 0.0,
            cw_id_enabled: true,
            cw_id_wpm: CW_ID_DEFAULT_WPM,
            cw_id_tone_hz: CW_ID_DEFAULT_TONE_HZ,
            bandplan_profile: default_profile(),
            enforce_bandplan: false,
            qsy_config: QsyConfig::default(),
            deterministic_seed: None,
        }
    }
}

/// Structured datagram metadata passed to `on_dgram_rx_meta`.
#[derive(Debug, Clone)]
pub struct DgramRxMeta {
    pub src: String,
    pub dst: String,
    pub addressed_to_us: bool,
    pub broadcast: bool,
    pub stream_id: u8,
    pub seq: u16,
    pub gear: GearId,
    pub rv: u8,
    pub harq_combined: bool,
    pub ack_req: bool,
    pub snr_db: f64,
    pub evm_db: f64,
    pub cfo_hz: f64,
    pub carrier_hz: f64,
    pub rf_freq_hz: Option<f64>,
    pub delay_spread_ms: f64,
    pub coherence: f64,
    pub ts_utc: String,
    pub payload: Vec<u8>,
}

/// Structured 1-shot datagram ACK event passed to `on_dgram_ack`.
#[derive(Debug, Clone)]
pub struct DgramAckInfo {
    pub src: String,
    pub ack_seq: u16,
    pub ok: bool,
    pub snr_db: Option<f64>,
    pub evm_db: Option<f64>,
    pub rec_gear: Option<String>,
}

/// Structured beacon RX event passed to `on_beacon_rx`.
#[derive(Debug, Clone)]
pub struct BeaconRxInfo {
    pub spot: JsonValue,
    pub beacon_seq: u8,
    pub caps_names: Vec<String>,
}

/// Delivered `#TALKGROUP` roundtable broadcast message (direct or 1-hop relayed).
#[derive(Debug, Clone)]
pub struct TalkgroupRxEvent {
    pub group: String,
    pub orig: String,
    pub via: Option<String>,
    pub hop: u8,
    pub seq: u16,
    pub gear: GearId,
    pub snr_db: f64,
    pub carrier_hz: f64,
    pub rf_freq_hz: Option<f64>,
    pub text: String,
}

pub type StreamDataCb = Arc<dyn Fn(u8, u64, Vec<u8>, bool) + Send + Sync>;
pub type DgramRxCb = Arc<dyn Fn(CallsignAddress, u8, Vec<u8>, f64) + Send + Sync>;
pub type StateChangeCb = Arc<dyn Fn(&str, Option<&str>) + Send + Sync>;
pub type StreamAbortCb = Arc<dyn Fn(u8, String, String) + Send + Sync>;

/// Upper-layer event callbacks registered on `OpenHFLinkEngine`.
#[derive(Default, Clone)]
pub struct EngineCallbacks {
    pub on_stream_data: Option<StreamDataCb>,
    pub on_dgram_rx: Option<DgramRxCb>,
    pub on_dgram_rx_meta: Option<Arc<dyn Fn(DgramRxMeta) + Send + Sync>>,
    pub on_dgram_ack: Option<Arc<dyn Fn(DgramAckInfo) + Send + Sync>>,
    pub on_beacon_rx: Option<Arc<dyn Fn(BeaconRxInfo) + Send + Sync>>,
    pub on_spot_rx: Option<Arc<dyn Fn(JsonValue) + Send + Sync>>,
    pub on_talkgroup_rx: Option<Arc<dyn Fn(TalkgroupRxEvent) + Send + Sync>>,
    pub on_bulletin_rx: Option<Arc<dyn Fn(BulletinEvent) + Send + Sync>>,
    pub on_qsy_event: Option<Arc<dyn Fn(QsyPhaseEvent) + Send + Sync>>,
    pub on_burst_telemetry: Option<Arc<dyn Fn(HarqRxResult, JsonValue) + Send + Sync>>,
    pub on_state_change: Option<StateChangeCb>,
    pub on_status_update: Option<Arc<dyn Fn(LinkStatus) + Send + Sync>>,
    pub on_stream_resume_req: Option<Arc<dyn Fn(u8, u64) + Send + Sync>>,
    /// Fired when a stream transfer is aborted locally or by peer: `(stream_id, side: "tx"|"rx", by: "local"|"peer")`.
    pub on_stream_abort: Option<StreamAbortCb>,
    pub on_ptt_change: Option<Arc<dyn Fn(bool) + Send + Sync>>,
    pub on_rx_burst_done: Option<Arc<dyn Fn() + Send + Sync>>,
    pub on_trace: Option<Arc<dyn Fn(String) + Send + Sync>>,
}

/// Passive link/propagation cache entry updated on every decoded burst.
#[derive(Debug, Clone)]
pub struct HeardStation {
    pub callsign: String,
    pub last_seen_utc: String,
    pub last_seen_mono: MonoTime,
    pub snr_db: f64,
    pub evm_db: f64,
    pub cfo_hz: f64,
    pub carrier_hz: f64,
    pub rf_freq_hz: Option<f64>,
    pub gear_id: GearId,
    pub rec_wide_gear: GearId,
    pub rec_narrow_gear: GearId,
    pub delay_spread_ms: f64,
    pub doppler_coherence: f64,
    pub grid: String,
    pub pwr_dbm: Option<u8>,
    pub caps: u8,
    pub last_ftype: String,
    pub last_dst: String,
    pub rx_count: u64,
}

impl HeardStation {
    pub fn to_json_value(&self, now: MonoTime) -> JsonValue {
        let age = now.saturating_duration_since(self.last_seen_mono).as_secs_f64();
        json!({
            "callsign": self.callsign,
            "last_seen_utc": self.last_seen_utc,
            "age_sec": round1(age.max(0.0)),
            "snr_db": round2(self.snr_db),
            "evm_db": round2(self.evm_db),
            "cfo_hz": round2(self.cfo_hz),
            "carrier_hz": round1(self.carrier_hz),
            "rf_freq_hz": self.rf_freq_hz.map(round1),
            "gear": self.gear_id.as_str(),
            "rec_wide_gear": self.rec_wide_gear.as_str(),
            "rec_narrow_gear": self.rec_narrow_gear.as_str(),
            "delay_spread_ms": round3(self.delay_spread_ms),
            "coherence": round3(self.doppler_coherence),
            "grid": self.grid,
            "pwr_dbm": self.pwr_dbm,
            "caps": self.caps,
            "last_ftype": self.last_ftype,
            "last_dst": self.last_dst,
            "rx_count": self.rx_count,
        })
    }
}

/// Optional periodic LBT-gated micro-beacon configuration.
#[derive(Debug, Clone)]
pub struct BeaconConfig {
    pub enabled: bool,
    pub grid: String,
    pub pwr_dbm: u8,
    pub caps: u8,
    pub interval_sec: f64,
    pub narrow_mode: bool,
    pub carrier_hz: f64,
    pub next_tx_mono: Option<MonoTime>,
}

impl Default for BeaconConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            grid: String::new(),
            pwr_dbm: 37,
            caps: 0,
            interval_sec: 0.0,
            narrow_mode: true,
            carrier_hz: USB_CARRIER_HZ as f64,
            next_tx_mono: None,
        }
    }
}

#[derive(Debug, Clone)]
struct PendingDatagram {
    id: u64,
    frame: L2Frame,
    gear_id: GearId,
    rv: u8,
    carrier_hz: f64,
    ready_at: MonoTime,
    held_since: Option<MonoTime>,
    ctx_dial_hz: Option<f64>,
    ctx_ignore_busy: bool,
    ctx_narrow: bool,
}

#[derive(Debug, Clone)]
struct PendingBeacon {
    id: u64,
    grid: String,
    pwr_dbm: u8,
    caps: u8,
    seq_num: u16,
    narrow_mode: bool,
    carrier_hz: f64,
    held_since: Option<MonoTime>,
    ctx_dial_hz: Option<f64>,
    ctx_ignore_busy: bool,
    ctx_narrow: bool,
}

#[derive(Debug, Clone)]
struct PendingControl {
    id: u64,
    frame: L2Frame,
    gear_id: GearId,
    carrier_hz: f64,
    session_bound: bool,
    /// True when this queued frame is an explicit interrogation reply (e.g. stale-DATA DISCONNECT #39).
    is_interrogation_reply: bool,
    /// True when sending this SACK expects an immediate peer burst (mid-file DATA_BURST or HARQ NACK).
    expect_peer_followup: bool,
    /// True when completing/dropping this control frame finishes a `Disconnecting -> Idle` transition
    /// (local `DISCONNECT` or remote-disconnect EOT `ID_FRAME`).
    ends_disconnect: bool,
    /// True for periodic 9-minute `ID_FRAME`s queued during an active link (stripped on teardown so
    /// they never key PTT after transitioning to `Idle`).
    is_periodic_id: bool,
    held_since: Option<MonoTime>,
    ctx_dial_hz: Option<f64>,
    ctx_ignore_busy: bool,
    ctx_narrow: bool,
}

#[derive(Debug, Clone)]
struct SubframeState {
    stream_id: u8,
    stream_offset: u64,
    raw_data: Vec<u8>,
    was_fin: bool,
    urgent: bool,
    epoch: u8,
}

/// CONNECT / CONN_ACK capability advertising that this station understands the
/// `StreamResume {abort: true, side, epoch}` file-transfer abort signal. Aborts are only sent to
/// peers that advertise it: older peers read the frame as a plain resume request and would clear
/// the wrong side of the stream.
pub const CAP_STREAM_ABORT: &str = "stream_abort";

/// CONNECT / CONN_ACK header bit advertising [`CAP_STREAM_ABORT`]. URGENT has no meaning on these
/// frames (no peer reads it), so the handshake costs no extra bytes, exactly like
/// [`FLAG_WIDE_N1_BRIDGE`]. Older peers ignore the bit and are therefore never sent an abort.
pub const FLAG_STREAM_ABORT_CAP: u8 = crate::frames::FLAG_URGENT;

/// Retransmissions of an unacknowledged STREAM_RESUME abort (after the first send).
const MAX_ABORT_RETRIES: u32 = 3;

/// `handle_stream_resume` marker for a re-sent abort (same seq) that was already applied, or a
/// peer RX abort that crossed our own newer TX abort: it is SACKed but changes no stream state
/// and fires no callback.
const DUPLICATE_ABORT: &str = "duplicate";

/// A STREAM_RESUME abort we sent and keep re-sending until the peer SACKs its `seq`: a lost abort
/// would otherwise leave the two sides on different stream epochs.
#[derive(Debug, Clone)]
struct UnackedAbort {
    seq: u16,
    frame: L2Frame,
    /// When the frame left the control queue (`None` while it is still queued).
    sent_at: Option<MonoTime>,
    retries: u32,
}

#[derive(Debug, Clone)]
struct InFlightFrame {
    seq: u16,
    frame: L2Frame,
    wire_bytes: Vec<u8>,
    gear_id: GearId,
    rv: u8,
    attempts: u32,
    last_tx_time: Option<MonoTime>,
    raw_payload_len: usize,
    raw_data: Vec<u8>,
    was_fin: bool,
    subframes: Vec<SubframeState>,
    nack_ready: bool,
    peer_has_rv0: bool,
    had_harq_nack: bool,
    blocked_until: Option<MonoTime>,
    blocked_since: Option<MonoTime>,
    is_probe: bool,
    retry_timeout_sec: f64,
}

#[derive(Debug, Clone)]
pub struct StreamState {
    pub stream_id: u8,
    pub name: String,
    pub compressible: bool,
    pub urgent: bool,
    pub tx_offset: u64,
    pub tx_acked_offset: u64,
    pub rx_offset: u64,
    pub rx_closed: bool,
    /// True when `rx_closed` came from an abort (local RX abort or peer TX abort), so any further
    /// bursts arriving on `rx_epoch` re-emit `StreamResume {abort: true, side: "rx"}` instead of
    /// silently SACKing them into `/dev/null`.
    pub rx_aborted: bool,
    pub rx_fin_offset: Option<u64>,
    pub rx_epoch: u8,
    pub tx_closed: bool,
    pub tx_epoch: u8,
    pub tx_buf: Vec<u8>,
    pub rx_ooo: BTreeMap<u64, Vec<u8>>,
}

impl StreamState {
    fn new(
        stream_id: u8,
        name: String,
        compressible: bool,
        urgent: bool,
        resume_offset: u64,
    ) -> Self {
        Self {
            stream_id,
            name,
            compressible,
            urgent,
            tx_offset: resume_offset,
            tx_acked_offset: resume_offset,
            rx_offset: resume_offset,
            rx_closed: false,
            rx_aborted: false,
            rx_fin_offset: None,
            rx_epoch: 0,
            tx_closed: false,
            tx_epoch: 0,
            tx_buf: Vec::new(),
            rx_ooo: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct PendingCwId {
    reason: String,
    text: String,
    not_before: MonoTime,
    expires: MonoTime,
    /// True when completing/expiring/cancelling this CW ID finishes `Disconnecting -> Idle`.
    /// Inherited if `send_cw_id_now()` overwrites an in-flight disconnect CW ID so manual ID never wedges teardown.
    ends_disconnect: bool,
}

#[derive(Debug, Clone)]
enum DroppedItem {
    Datagram(PendingDatagram),
    Beacon(PendingBeacon),
    Control(PendingControl),
}

#[derive(Debug, Clone)]
struct LastRelayableMsg {
    group: String,
    orig: String,
    seq: u16,
    stream_id: u8,
    payload: Vec<u8>,
    gear_id: GearId,
    carrier_hz: f64,
}

/// Upper bound on queued (backed-off or rate-limited) automatic 1-hop relays.
const MAX_PENDING_AUTO_RELAYS: usize = 32;

#[derive(Debug, Clone)]
struct PendingAutoRelay {
    msg: LastRelayableMsg,
    ready_at: MonoTime,
}

/// Simple deterministic/seeded xorshift64 PRNG (zero extra crate dependencies).
struct FastRng {
    state: u64,
}

impl FastRng {
    fn from_entropy() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0xA5A5_5A5A_1234_5678);
        let c = COUNTER.fetch_add(0xBF58_476D_1CE4_E5B9, Ordering::Relaxed);
        let seed = (nanos ^ c ^ 0xD1B5_4A32_D192_ED03).max(1);
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    fn gen_u16_nonzero(&mut self) -> u16 {
        let v = (self.next_u64() % 0xFFFF) as u16;
        v + 1
    }

    fn gen_uniform(&mut self, lo: f64, hi: f64) -> f64 {
        let u = ((self.next_u64() >> 11) as f64) / ((1u64 << 53) as f64);
        lo + (hi - lo) * u
    }
}

#[derive(Clone)]
struct LastSentSack {
    sack_seq: u16,
    frame: L2Frame,
    carrier_hz: f64,
    sess_bound: bool,
    gear_id: GearId,
    retried: bool,
}

/// Half-width (Hz) of a 500 Hz narrow slot's occupied signal (about 400 Hz wide).
const NARROW_SLOT_OCC_HALF_HZ: f64 = 200.0;

/// BUSY exclusion band for the current mode: the OHFD guard band in Narrow mode only, and never
/// when a configured narrow slot's signal overlaps it (that slot would otherwise be BUSY-blind).
/// Rust-only: the Python reference has no OHFD receiver, so it never excludes a sub-band.
fn effective_busy_exclude_band(
    narrow_only: bool,
    guard: Option<(f64, f64)>,
    slots_hz: &[f32],
) -> Option<(f64, f64)> {
    let (lo, hi) = guard.filter(|_| narrow_only)?;
    let overlaps = slots_hz.iter().any(|&f| {
        let f = f64::from(f);
        f + NARROW_SLOT_OCC_HALF_HZ > lo && f - NARROW_SLOT_OCC_HALF_HZ < hi
    });
    (!overlaps).then_some((lo, hi))
}

struct EngineState {
    local_addr: CallsignAddress,
    local_aliases: Vec<CallsignAddress>,
    active_called_addr: Option<CallsignAddress>,
    capabilities: Vec<String>,
    peer_capabilities: Vec<String>,
    /// Peer set [`FLAG_WIDE_N1_BRIDGE`] on its CONNECT / CONN_ACK.
    peer_wide_n1_bridge: bool,
    narrow_only: bool,
    base_narrow_only: bool,
    session_forced_narrow: bool,
    narrow_locked: bool,
    ohfd_guard_band: Option<(f64, f64)>,
    /// BUSY exclusion last pushed to the backend (`None` = never pushed). Lets `emit_status` skip
    /// the backend call, which locks the BUSY detector, unless the exclusion actually changed.
    applied_busy_exclude: Option<Option<(f64, f64)>>,
    unattended: bool,
    ignore_busy: bool,
    profile: Arc<BandplanProfile>,
    enforce_bandplan: bool,
    /// True when the ID interval follows the active profile (no explicit `--id-interval-sec`).
    id_interval_from_profile: bool,
    regulatory_blocks: u64,
    last_interrogation_mono: Option<MonoTime>,
    last_peer_rx_mono: Option<MonoTime>,
    busy_tx_wait_since: Option<MonoTime>,
    id_retry_after: Option<MonoTime>,
    busy_ctx: Option<(Option<f64>, bool)>,

    init_initial_gear: GearId,
    init_min_gear: GearId,
    init_max_gear: GearId,
    init_control_gear: GearId,
    acm: AcmController,
    control_gear: GearId,

    ack_timeout_sec: f64,
    max_harq_attempts: u32,
    max_link_timeouts: u32,
    id_tracker: StationIdTracker,
    cw_id_enabled: bool,
    cw_id_wpm: f64,
    cw_id_tone_hz: f64,
    cw_id_tx_count: u64,
    session_had_tx: bool,
    pending_cw_id: Option<PendingCwId>,

    monitor_dgrams: bool,
    auto_ack_anycast_dgrams: bool,
    dgram_dedup_ttl_sec: f64,

    link_state: LinkState,
    peer_addr: Option<CallsignAddress>,
    session_id: u16,
    last_disconnect_reason: String,
    connect_originator: String,
    session_carrier_hz: f64,
    last_connect_seq: Option<u16>,
    last_sent_sack: Option<LastSentSack>,
    /// When the peer last reported SNR on one of our bursts (feeds `acm.snr_ewma_db`).
    outbound_report_at: Option<MonoTime>,
    /// A faster-than-reply SACK was lost (peer repeated the frame): no SACK upgrade until a
    /// newer outbound report than this arrives.
    sack_upgrade_blocked_at: Option<MonoTime>,
    last_data_ack_seq: Option<u16>,
    accept_inbound_connects: bool,
    peer_supports_zstd: bool,

    rng: FastRng,
    next_seq: u16,
    next_item_id: u64,
    beacon_seq: u16,
    in_flight: Option<InFlightFrame>,
    retry_subframes: Vec<SubframeState>,
    busy_reply_sent: HashMap<String, MonoTime>,
    last_disconnected_session: Option<(String, u16, MonoTime)>,
    stale_disc_reply_mono: Option<MonoTime>,
    consecutive_link_timeouts: u32,
    streams: BTreeMap<u8, StreamState>,
    rx_delivered_seqs: VecDeque<(u16, i16)>,
    pending_control_tx: Vec<PendingControl>,
    unacked_aborts: Vec<UnackedAbort>,
    /// `(stream_id, seq)` of the peer's most recent STREAM_RESUME aborts, so a re-send (same seq,
    /// our SACK lost) is SACKed without being applied a second time.
    peer_abort_seqs: Vec<(u8, u16)>,
    pending_dgrams_tx: Vec<PendingDatagram>,
    pending_beacons_tx: Vec<PendingBeacon>,

    busy_hold_started: Option<MonoTime>,
    busy_hold_logged: Option<MonoTime>,
    busy_hold_items: Vec<String>,
    /// Timestamp when the most recent RF burst arrived (used for real-radio RX->TX turnaround guard).
    last_rx_burst_mono: Option<MonoTime>,
    /// Half-duplex yield deadline after SACKing a mid-transfer DATA_BURST or sending a HARQ NACK.
    sack_yield_until: Option<MonoTime>,
    /// Trace lines produced while the state lock is held; `EngineCore::flush_deferred_traces` emits them.
    deferred_traces: Vec<String>,

    tx_hold: bool,
    tx_expire_sec: f64,
    busy_sensitivity: String,
    busy_threshold_offset_db: f64,
    tx_history: Vec<TxHistoryItem>,
    tx_event_seq: u64,
    active_tx_item: Option<TxQueueItem>,
    calibrating_tx: bool,
    mac: SharedChannelMac,
    joined_talkgroups: BTreeSet<String>,
    relay_enabled: bool,
    relay_tx_count: u64,
    last_auto_relay_mono: Option<MonoTime>,
    rx_relay_dedup: HashMap<(String, u16, String), MonoTime>,
    last_relayable_msg: Option<LastRelayableMsg>,
    pending_auto_relays: Vec<PendingAutoRelay>,
    bulletins: BulletinManager,
    qsy_config: QsyConfig,
    qsy_state: QsyState,
    next_qsy_qid: u16,
    /// Last committed transaction and our role in it. Initiator and responder allocate qids
    /// independently, so the role is part of the key.
    last_committed_qsy: Option<(QsyRole, u16)>,
    /// Responder-side post-commit guard (see [`QsyCommitGuard`]).
    qsy_guard: Option<QsyCommitGuard>,
    /// A non-idle QSY that a session reset interrupted; `service_qsy_timers` rolls the rig back
    /// (if it had already retuned) and reports it, outside the state lock.
    qsy_aborted: Option<QsyState>,
    cal_mode: Option<String>,

    recent_ack_req_dgrams: HashMap<u16, (MonoTime, GearId)>,
    rx_dgram_dedup: HashMap<(String, u16), MonoTime>,
    heard: HashMap<String, HeardStation>,
    beacon_cfg: BeaconConfig,

    last_rx_snr_db: Option<f64>,
    last_rx_evm_db: Option<f64>,
    last_rx_cfo_hz: f64,
    last_hum_freq_hz: f64,
    last_delay_spread_ms: f64,
    last_doppler_coherence: f64,
    rx_channel_seq: u64,
    last_rx_doppler_hz: f64,
    last_rx_blanked_frac: f64,
    last_rx_h_profile_db: Vec<f32>,
    last_rx_h_profile_wide: bool,
    peer_report_seq: u64,
    last_peer_rx_snr_db: Option<f64>,
    last_peer_rx_evm_db: Option<f64>,
    last_peer_tx_gear: Option<GearId>,
    frames_tx: u64,
    frames_rx: u64,
    harq_repairs_tx: u64,
    harq_repairs_rx: u64,
    bytes_tx_app: u64,
    bytes_rx_app: u64,
    bytes_tx_wire: u64,
}

impl EngineState {
    fn alloc_seq(&mut self) -> u16 {
        let s = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        if self.next_seq == 0 {
            self.next_seq = 1;
        }
        s
    }

    fn alloc_item_id(&mut self) -> u64 {
        self.next_item_id = self.next_item_id.wrapping_add(1);
        self.next_item_id
    }

    fn alloc_session_id(&mut self) -> u16 {
        self.rng.gen_u16_nonzero()
    }

    fn is_addressed_to_us(&self, dst: &CallsignAddress) -> bool {
        if dst.callsign == self.local_addr.callsign && dst.ssid == self.local_addr.ssid {
            return true;
        }
        self.local_aliases
            .iter()
            .any(|a| dst.callsign == a.callsign && dst.ssid == a.ssid)
    }

    fn session_local_addr(&self) -> CallsignAddress {
        self.active_called_addr
            .clone()
            .unwrap_or_else(|| self.local_addr.clone())
    }

    fn expire_setting(&self) -> Option<f64> {
        if self.tx_expire_sec > 0.0 {
            Some(self.tx_expire_sec)
        } else {
            None
        }
    }

    /// Return the existing [`StreamState`] for `stream_id` without mutating its TX offsets,
    /// epoch, or `urgent`/`compressible` flags — or insert a fresh default state if absent.
    ///
    /// Unlike [`Self::open_stream_locked`], this is safe to call from `abort_stream` and
    /// `handle_stream_resume`: calling `open_stream_locked` on an existing stream whose `tx_buf`
    /// is drained into `in_flight` (`tx_closed && tx_buf.is_empty()`) would prematurely flip
    /// `tx_epoch` and wipe active TX state.
    fn get_or_create_stream_locked(&mut self, stream_id: u8) -> &mut StreamState {
        let urgent = stream_id == StreamId::Chat as u8;
        self.streams
            .entry(stream_id)
            .or_insert_with(|| StreamState::new(stream_id, String::new(), true, urgent, 0))
    }

    /// Queue a `StreamResume {rx_offset: 0, abort: true, side: "rx", epoch: next_epoch}` control
    /// frame unless an identical abort for `stream_id` is already queued.
    fn queue_rx_abort_reply_locked(
        &mut self,
        stream_id: u8,
        next_epoch: u8,
        dial_hz: Option<f64>,
    ) {
        if self.link_state != LinkState::Connected {
            return;
        }
        let Some(peer) = self.peer_addr.clone() else {
            return;
        };
        if !self.peer_capabilities.iter().any(|c| c == CAP_STREAM_ABORT) {
            return;
        }
        let already_queued = self.pending_control_tx.iter().any(|p| {
            p.frame.ftype == FrameType::StreamResume
                && p.frame.stream_id == stream_id
                && p.frame.meta_get("abort").and_then(cbor_as_bool).unwrap_or(false)
                && p.frame
                    .meta_get("side")
                    .and_then(cbor_as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("rx"))
        });
        if already_queued {
            return;
        }
        // Reuse the pending `UnackedAbort` frame (same seq) if one is already tracked for this
        // stream's RX abort so SACKing the reply clears the retry entry and never leaves a
        // different-seq retry dangling to wipe a later transfer.
        let existing = self
            .unacked_aborts
            .iter()
            .find(|u| {
                u.frame.stream_id == stream_id
                    && u.frame.meta_get("side").and_then(cbor_as_str) == Some("rx")
            })
            .map(|u| u.frame.clone());
        let frame = if let Some(f) = existing {
            f
        } else {
            let seq = self.alloc_seq();
            let mut f = L2Frame::new(FrameType::StreamResume, self.session_local_addr(), peer);
            f.seq = seq;
            f.stream_id = stream_id;
            f.session_id = self.session_id;
            f.meta = vec![
                cbor_kv("rx_offset", CborValue::Integer(0.into())),
                cbor_kv("abort", CborValue::Bool(true)),
                cbor_kv("side", CborValue::Text("rx".to_owned())),
                cbor_kv("epoch", CborValue::Integer(i64::from(next_epoch & 1).into())),
            ];
            f
        };
        let ctrl_g = self.control_gear;
        let c_hz = self.session_carrier_hz;
        self.queue_control_tx_locked(frame, ctrl_g, c_hz, true, dial_hz);
    }

    fn open_stream_locked(
        &mut self,
        stream_id: u8,
        name: &str,
        compressible: bool,
        urgent: bool,
        resume_offset: u64,
    ) -> &mut StreamState {
        if let std::collections::btree_map::Entry::Vacant(e) = self.streams.entry(stream_id) {
            e.insert(StreamState::new(
                stream_id,
                name.to_owned(),
                compressible,
                urgent,
                resume_offset,
            ));
        } else {
            let st = self.streams.get_mut(&stream_id).unwrap();
            if !name.is_empty() {
                st.name = name.to_owned();
            }
            st.compressible = compressible;
            st.urgent = urgent;
            if resume_offset > 0 {
                st.tx_offset = resume_offset;
                st.tx_acked_offset = resume_offset;
                st.tx_closed = false;
            } else if st.tx_closed && st.tx_buf.is_empty() {
                st.tx_offset = 0;
                st.tx_acked_offset = 0;
                st.tx_closed = false;
                st.tx_epoch ^= 1;
            }
        }
        self.streams.get_mut(&stream_id).unwrap()
    }

    fn stream_tx_unacked_bytes_locked(&self, stream_id: u8) -> u64 {
        let queued = self
            .streams
            .get(&stream_id)
            .map(|s| s.tx_buf.len() as u64)
            .unwrap_or(0);
        let retry_b: u64 = self
            .retry_subframes
            .iter()
            .filter(|sf| sf.stream_id == stream_id)
            .map(|sf| sf.raw_data.len() as u64)
            .sum();
        let inflight: u64 = match &self.in_flight {
            Some(inf) => {
                if !inf.subframes.is_empty() {
                    inf.subframes
                        .iter()
                        .filter(|sf| sf.stream_id == stream_id)
                        .map(|sf| sf.raw_data.len() as u64)
                        .sum()
                } else if inf.frame.ftype == FrameType::Data && inf.frame.stream_id == stream_id {
                    inf.raw_payload_len as u64
                } else {
                    0
                }
            }
            None => 0,
        };
        queued + retry_b + inflight
    }

    fn remember_peer_abort_locked(&mut self, stream_id: u8, seq: u16) {
        if self.peer_abort_seqs.len() >= 16 {
            self.peer_abort_seqs.remove(0);
        }
        self.peer_abort_seqs.push((stream_id, seq));
    }

    fn reset_session_state_locked(&mut self, keep_queued: bool) -> Option<String> {
        let old_peer = self.peer_addr.as_ref().map(CallsignAddress::format_call);
        self.in_flight = None;
        self.retry_subframes.clear();
        self.rx_delivered_seqs.clear();
        self.consecutive_link_timeouts = 0;
        self.busy_tx_wait_since = None;
        self.session_had_tx = false;
        self.session_id = 0;
        self.peer_capabilities.clear();
        self.peer_wide_n1_bridge = false;
        self.peer_supports_zstd = false;
        self.last_connect_seq = None;
        self.last_sent_sack = None;
        self.outbound_report_at = None;
        self.sack_upgrade_blocked_at = None;
        self.last_data_ack_seq = None;
        self.sack_yield_until = None;
        if !self.qsy_state.is_idle() {
            self.qsy_aborted = Some(std::mem::take(&mut self.qsy_state));
        }
        self.qsy_guard = None;
        self.last_committed_qsy = None;
        self.unacked_aborts.clear();
        self.peer_abort_seqs.clear();
        for st in self.streams.values_mut() {
            st.tx_offset = 0;
            st.tx_acked_offset = 0;
            st.rx_offset = 0;
            st.rx_closed = false;
            st.rx_aborted = false;
            st.rx_fin_offset = None;
            st.rx_epoch = 0;
            st.tx_epoch = 0;
            st.rx_ooo.clear();
            if !keep_queued {
                st.tx_buf.clear();
            }
            if st.tx_buf.is_empty() {
                st.tx_closed = false;
            }
        }
        old_peer
    }

    fn restore_base_narrow_mode_locked(&mut self) {
        if self.session_forced_narrow {
            self.session_forced_narrow = false;
            self.narrow_only = self.base_narrow_only;
            self.acm = AcmController::new(
                self.init_initial_gear,
                self.init_min_gear,
                self.init_max_gear,
                true,
                self.narrow_only,
                0.35,
            );
            self.control_gear = if self.narrow_only && !self.init_control_gear.is_narrow() {
                GearId::N1
            } else {
                self.init_control_gear
            };
        }
    }

    /// Remove session-owned control frames and any non-manual CW ID so teardown transitions never
    /// leak a queued `SACK`, duplicate `DISCONNECT`, or stale `periodic` ID after `IDLE`.
    fn purge_session_control_tx_locked(&mut self) {
        self.pending_control_tx
            .retain(|c| !c.session_bound && !c.ends_disconnect && !c.is_periodic_id);
        if let Some(cw) = &self.pending_cw_id {
            if cw.reason != "manual" {
                self.pending_cw_id = None;
            }
        }
    }

    /// True while this session runs on a 500 Hz narrow slot rather than the Wide passband.
    fn session_is_narrow_locked(&self) -> bool {
        self.narrow_only || self.control_gear.is_narrow()
    }

    /// True if ending the session now owes a § 97.119 end-of-communication ID (mirrors
    /// `queue_eot_id_locked`'s decision).
    fn eot_id_owed_locked(&self) -> bool {
        if self.cw_id_enabled {
            self.session_had_tx || self.id_tracker.id_due_eot()
        } else {
            self.id_tracker.id_due_eot()
        }
    }

    fn finish_disconnect_to_idle_locked(&mut self) -> Option<String> {
        let old_p = self.reset_session_state_locked(false);
        self.purge_session_control_tx_locked();
        self.link_state = LinkState::Idle;
        self.peer_addr = None;
        self.active_called_addr = None;
        self.connect_originator.clear();
        self.session_carrier_hz = USB_CARRIER_HZ as f64;
        self.restore_base_narrow_mode_locked();
        self.id_tracker.clear_pending_id();
        self.id_retry_after = None;
        old_p
    }

    /// Queue the end-of-communication station ID (47 CFR § 97.119(a)) this session still owes:
    /// audio CW ID when enabled, else an EOT `ID_FRAME` marked `ends_disconnect`. Returns `false`
    /// when no ID is owed or TX is held. Must run while `peer_addr` / `session_id` / `connect_originator`
    /// are still set. CW uses the `peer_disconnect` reason so it waits for a clear channel (bounded by its TTL).
    fn queue_eot_id_locked(&mut self, now: MonoTime, cw_delay_sec: f64, dial_hz: Option<f64>) -> bool {
        if self.tx_hold {
            return false;
        }
        if self.cw_id_enabled {
            if self.session_had_tx || self.id_tracker.id_due_eot() {
                self.queue_cw_id_locked(now, "peer_disconnect", "", cw_delay_sec, DISCONNECT_MAX_HOLD_SEC);
                return true;
            }
            return false;
        }
        if !self.id_tracker.id_due_eot() {
            return false;
        }
        let dst = self
            .peer_addr
            .clone()
            .unwrap_or_else(|| CallsignAddress::parse("CQ").unwrap());
        let is_reply = self.connect_originator == "remote";
        let seq = self.alloc_seq();
        let mut id_f = L2Frame::new(FrameType::IdFrame, self.local_addr.clone(), dst);
        id_f.seq = seq;
        id_f.session_id = self.session_id;
        id_f.flags = FrameFlags {
            eot_id: true,
            ..Default::default()
        }
        .to_u8();
        id_f.meta = vec![cbor_kv(
            "id",
            CborValue::Text(format!("DE {} 73", self.local_addr.format_call())),
        )];
        let ctrl_g = self.control_gear;
        let c_hz = self.session_carrier_hz;
        // Session-bound so the end-of-contact ID transmits immediately after the RX turnaround
        // guard (waiting only for any active OHF burst), never 16-30 s later on top of a new station.
        let id = self.queue_control_tx_with_reply_locked(id_f, ctrl_g, c_hz, true, is_reply, dial_hz);
        if let Some(item) = self.pending_control_tx.iter_mut().find(|c| c.id == id) {
            item.ends_disconnect = true;
        }
        true
    }

    /// End the session. When an end-of-communication ID is owed, send it first: stay in
    /// `Disconnecting` (peer already cleared) until it goes out, is dropped or expires, so a
    /// shared-radio host does not see DISCONNECTED while PTT is still about to key.
    fn end_session_after_eot_locked(
        &mut self,
        now: MonoTime,
        cw_delay_sec: f64,
        dial_hz: Option<f64>,
    ) -> Option<String> {
        self.purge_session_control_tx_locked();
        if self.queue_eot_id_locked(now, cw_delay_sec, dial_hz) {
            let old_p = self.reset_session_state_locked(false);
            self.link_state = LinkState::Disconnecting;
            self.peer_addr = None;
            self.active_called_addr = None;
            self.connect_originator.clear();
            // Keep `session_carrier_hz` until `finish_disconnect_to_idle_locked` so EOT CW ID
            // and own-slot burst checks stay anchored to the session's actual narrow slot.
            old_p
        } else {
            self.finish_disconnect_to_idle_locked()
        }
    }

    fn queue_cw_id_locked(&mut self, now: MonoTime, reason: &str, text: &str, delay_sec: f64, ttl_sec: f64) {
        let trimmed = text.trim();
        let msg = if trimmed.is_empty() {
            let cs = self.local_addr.format_call();
            cw_callsign_text(&cs, "DE").unwrap_or(cs)
        } else {
            trimmed.to_ascii_uppercase()
        };
        let not_before = now + Duration::from_secs_f64(delay_sec.max(0.0));
        let expires = not_before + Duration::from_secs_f64(ttl_sec.max(2.0));
        let ends_disconnect = reason == "disconnect"
            || reason == "peer_disconnect"
            || self.pending_cw_id.as_ref().is_some_and(|c| c.ends_disconnect);
        self.pending_cw_id = Some(PendingCwId {
            reason: reason.to_owned(),
            text: msg,
            not_before,
            expires,
            ends_disconnect,
        });
    }

    fn queue_control_tx_locked(
        &mut self,
        frame: L2Frame,
        gear_id: GearId,
        carrier_hz: f64,
        session_bound: bool,
        dial_hz: Option<f64>,
    ) {
        self.queue_control_tx_with_reply_locked(
            frame,
            gear_id,
            carrier_hz,
            session_bound,
            false,
            dial_hz,
        );
    }

    fn queue_control_tx_with_reply_locked(
        &mut self,
        frame: L2Frame,
        gear_id: GearId,
        carrier_hz: f64,
        session_bound: bool,
        is_interrogation_reply: bool,
        dial_hz: Option<f64>,
    ) -> u64 {
        let id = self.alloc_item_id();
        let item = PendingControl {
            id,
            frame,
            gear_id,
            carrier_hz,
            session_bound,
            is_interrogation_reply,
            expect_peer_followup: false,
            ends_disconnect: false,
            is_periodic_id: false,
            held_since: None,
            ctx_dial_hz: dial_hz,
            ctx_ignore_busy: self.ignore_busy,
            ctx_narrow: self.narrow_only,
        };
        self.pending_control_tx.push(item);
        self.tx_event_seq += 1;
        id
    }

    fn reset_wide_acm_locked(&mut self) {
        self.acm = AcmController::new(
            self.init_initial_gear,
            self.init_min_gear,
            self.init_max_gear,
            true,
            false,
            0.35,
        );
        // Only the 500 Hz `N*` gears are invalid on the wide ladder. G0 is a valid wide control
        // gear (startup and Python keep it), even though `GearId::is_narrow()` counts it as narrow.
        self.control_gear = if matches!(self.init_control_gear, GearId::N1 | GearId::N2 | GearId::N3)
        {
            GearId::G1
        } else {
            self.init_control_gear
        };
    }

    /// Count from the end of a `QSY_REQ` transmission, not from when it was queued: an N1 / G0
    /// frame takes 5-10 s on air and may wait behind LBT/BUSY first, so a timer armed at queue time
    /// could queue the retry behind the first REQ and key over the peer's `QSY_ACK` (PR #92 review).
    /// The deadline is also kept at least one retry interval past the last REQ, so the peer always
    /// gets a full turnaround to answer it.
    fn rearm_qsy_proposal_after_req_tx_locked(&mut self, req_qid: Option<u16>, now: MonoTime) {
        let (retry_sec, _) = qsy_proposal_timing(self.control_gear);
        if let QsyState::Proposing {
            qid,
            next_retry_at,
            deadline,
            ..
        } = &mut self.qsy_state
        {
            if let Some(rq) = req_qid {
                if rq != *qid {
                    return;
                }
            }
            let after = now + Duration::from_secs_f64(retry_sec);
            if *next_retry_at < after {
                *next_retry_at = after;
            }
            if *deadline < after {
                *deadline = after;
            }
        }
    }

    fn qsy_req_still_queued_locked(&self) -> bool {
        self.pending_control_tx
            .iter()
            .any(|c| c.frame.ftype == FrameType::QsyReq && c.frame.session_id == self.session_id)
    }

    fn apply_qsy_narrow_locked(&mut self, narrow: bool) {
        if self.narrow_locked {
            return;
        }
        if narrow != self.narrow_only {
            self.narrow_only = narrow;
            if narrow {
                self.acm = AcmController::new(GearId::N1, GearId::G0, GearId::N3, true, true, 0.35);
                self.control_gear = GearId::N1;
                if self.in_flight.is_some() {
                    self.rechunk_in_flight_for_current_gear_locked();
                }
            } else {
                self.reset_wide_acm_locked();
                // Keep `session_carrier_hz`: wide TX always runs at 1500 Hz (`transmit_wire`), and
                // the narrow slot must survive a wide excursion so a QSY rollback (or narrowing
                // again) lands back on the operator's slot, e.g. 600 Hz at a segment edge.
            }
        }
    }

    /// Queue a `QSY_ACK` to the session peer; returns the control item id (0 if no peer).
    #[allow(clippy::too_many_arguments)]
    fn queue_qsy_ack_locked(
        &mut self,
        qid: u16,
        stage: QsyAckStage,
        ok: bool,
        freq_hz: u64,
        reason: &str,
        session_bound: bool,
        dial_hz: Option<f64>,
    ) -> u64 {
        let Some(peer_addr) = self.peer_addr.clone() else {
            return 0;
        };
        let seq = self.alloc_seq();
        let mut frame = L2Frame::new(FrameType::QsyAck, self.session_local_addr(), peer_addr);
        frame.seq = seq;
        frame.session_id = self.session_id;
        frame.meta = pack_qsy_ack_meta(&QsyAckPayload {
            qid,
            ok,
            stage,
            freq_hz,
            reason: reason.to_owned(),
        });
        let ctrl_g = self.control_gear;
        let c_hz = self.session_carrier_hz;
        self.queue_control_tx_with_reply_locked(frame, ctrl_g, c_hz, session_bound, false, dial_hz)
    }

    fn alloc_qsy_qid(&mut self) -> u16 {
        let q = self.next_qsy_qid.max(1);
        self.next_qsy_qid = q.wrapping_add(1).max(1);
        q
    }

    fn set_in_flight_locked(
        &mut self,
        frame: L2Frame,
        gear_id: GearId,
        raw_payload_len: usize,
        raw_data: Vec<u8>,
        was_fin: bool,
        subframes: Option<Vec<SubframeState>>,
    ) {
        let wire = pack_l2_frame(&frame).unwrap_or_default();
        let (subs, total_raw, raw_d, fin_f) = if let Some(s) = subframes {
            let tot: usize = s.iter().map(|sf| sf.raw_data.len()).sum();
            let rd = if s.len() == 1 {
                s[0].raw_data.clone()
            } else {
                Vec::new()
            };
            let ff = if s.len() == 1 {
                s[0].was_fin
            } else {
                s.iter().any(|sf| sf.was_fin)
            };
            (s, tot, rd, ff)
        } else if frame.ftype == FrameType::Data && !raw_data.is_empty() {
            let sf = SubframeState {
                stream_id: frame.stream_id,
                stream_offset: frame.stream_offset as u64,
                raw_data: raw_data.clone(),
                was_fin,
                urgent: frame.is_urgent(),
                epoch: frame.tx_epoch(),
            };
            let tot = if raw_payload_len > 0 {
                raw_payload_len
            } else {
                raw_data.len()
            };
            (vec![sf], tot, raw_data, was_fin)
        } else {
            (Vec::new(), raw_payload_len, raw_data, was_fin)
        };

        self.in_flight = Some(InFlightFrame {
            seq: frame.seq,
            frame,
            wire_bytes: wire,
            gear_id,
            rv: 0,
            attempts: 0,
            last_tx_time: None,
            raw_payload_len: total_raw,
            raw_data: raw_d,
            was_fin: fin_f,
            subframes: subs,
            nack_ready: false,
            peer_has_rv0: false,
            had_harq_nack: false,
            blocked_until: None,
            blocked_since: None,
            is_probe: false,
            retry_timeout_sec: self.ack_timeout_sec,
        });
    }

    /// Compute the ACK-timeout wait before retrying a frame.
    ///
    /// Uses deterministic caller-vs-responder separation + small random jitter on connected
    /// DATA/DATA_BURST frames so two stations that collide once in half-duplex never stay
    /// locked in repeated synchronized collisions (zero impact when SACKs arrive normally).
    fn compute_retry_timeout_locked(&mut self, is_data_like: bool, is_probe: bool) -> f64 {
        let base = self.ack_timeout_sec;
        if !is_data_like || is_probe || self.link_state != LinkState::Connected {
            return base;
        }
        let is_caller = self.connect_originator == "local";
        if is_caller {
            base
        } else {
            base + 0.30 * base + self.rng.gen_uniform(0.0, 0.20 * base)
        }
    }

    fn compress_subframe_locked(&self, sf: &SubframeState) -> (Vec<u8>, u8) {
        let compressible = self
            .streams
            .get(&sf.stream_id)
            .map(|s| s.compressible)
            .unwrap_or(true);
        if compressible {
            compress_payload(&sf.raw_data, self.peer_supports_zstd, 4)
        } else {
            (sf.raw_data.clone(), COMP_NONE)
        }
    }

    fn can_share_burst(chosen: &[SubframeState], stream_id: u8, epoch: u8) -> bool {
        for sf in chosen {
            if sf.stream_id == stream_id {
                if sf.epoch != epoch {
                    return false;
                }
            } else if SOLO_STREAM_IDS.contains(&sf.stream_id)
                || SOLO_STREAM_IDS.contains(&stream_id)
            {
                return false;
            }
        }
        true
    }

    fn pick_next_data_frame_locked(&mut self) -> Option<(L2Frame, GearId, Vec<SubframeState>)> {
        if self.link_state != LinkState::Connected {
            return None;
        }
        let peer = self.peer_addr.clone()?;
        let gear = self.acm.current_gear();
        let max_raw = gear.max_chunk_bytes;
        let max_subs = gear.max_subframes.clamp(1, MAX_BURST_SUBFRAMES);

        // 1. Strict preemption: URGENT selective-retry subframe first
        if let Some(idx) = self.retry_subframes.iter().position(|sf| sf.urgent) {
            let mut sf = self.retry_subframes.remove(idx);
            if sf.raw_data.len() > max_raw {
                let tail = SubframeState {
                    stream_id: sf.stream_id,
                    stream_offset: sf.stream_offset + max_raw as u64,
                    raw_data: sf.raw_data[max_raw..].to_vec(),
                    was_fin: sf.was_fin,
                    urgent: true,
                    epoch: sf.epoch,
                };
                sf.raw_data.truncate(max_raw);
                sf.was_fin = false;
                self.retry_subframes.insert(idx, tail);
            }
            let (comp_bytes, alg) = self.compress_subframe_locked(&sf);
            let seq = self.alloc_seq();
            let mut frame = L2Frame::new(FrameType::Data, self.session_local_addr(), peer);
            frame.seq = seq;
            frame.stream_id = sf.stream_id;
            frame.session_id = self.session_id;
            frame.flags = FrameFlags {
                comp_alg: alg,
                fin: sf.was_fin,
                urgent: true,
                tx_epoch: sf.epoch,
                ..Default::default()
            }
            .to_u8();
            frame.stream_offset = sf.stream_offset as u32;
            frame.payload = comp_bytes;
            return Some((frame, gear.gear_id, vec![sf]));
        }

        // 2. Strict preemption: URGENT live stream data -> immediate single DATA
        let urgent_sid = self
            .streams
            .values()
            .filter(|s| s.urgent && !s.tx_buf.is_empty())
            .map(|s| s.stream_id)
            .min();
        if let Some(sid) = urgent_sid {
            let (raw_chunk, fin, offset, epoch) = {
                let st = self.streams.get_mut(&sid).unwrap();
                let take = st.tx_buf.len().min(max_raw);
                let chunk: Vec<u8> = st.tx_buf.drain(..take).collect();
                let fin = st.tx_closed && st.tx_buf.is_empty();
                let off = st.tx_offset;
                st.tx_offset += chunk.len() as u64;
                (chunk, fin, off, st.tx_epoch)
            };
            self.bytes_tx_app += raw_chunk.len() as u64;
            let sf = SubframeState {
                stream_id: sid,
                stream_offset: offset,
                raw_data: raw_chunk,
                was_fin: fin,
                urgent: true,
                epoch,
            };
            let (comp_bytes, alg) = self.compress_subframe_locked(&sf);
            let seq = self.alloc_seq();
            let mut frame = L2Frame::new(FrameType::Data, self.session_local_addr(), peer);
            frame.seq = seq;
            frame.stream_id = sid;
            frame.session_id = self.session_id;
            frame.flags = FrameFlags {
                comp_alg: alg,
                fin,
                urgent: true,
                tx_epoch: epoch,
                ..Default::default()
            }
            .to_u8();
            frame.stream_offset = offset as u32;
            frame.payload = comp_bytes;
            return Some((frame, gear.gear_id, vec![sf]));
        }

        // 3. Bulk streams + selective retries: pack up to max_subs subframes into DATA or DATA_BURST
        let mut chosen: Vec<SubframeState> = Vec::new();
        while chosen.len() < max_subs {
            if let Some(first) = self.retry_subframes.first() {
                if !Self::can_share_burst(&chosen, first.stream_id, first.epoch) {
                    break;
                }
                let mut sf = self.retry_subframes.remove(0);
                if sf.raw_data.len() > max_raw {
                    let tail = SubframeState {
                        stream_id: sf.stream_id,
                        stream_offset: sf.stream_offset + max_raw as u64,
                        raw_data: sf.raw_data[max_raw..].to_vec(),
                        was_fin: sf.was_fin,
                        urgent: sf.urgent,
                        epoch: sf.epoch,
                    };
                    sf.raw_data.truncate(max_raw);
                    sf.was_fin = false;
                    self.retry_subframes.insert(0, tail);
                }
                chosen.push(sf);
                continue;
            }

            let bulk_sid = self
                .streams
                .values()
                .filter(|s| {
                    !s.urgent
                        && !s.tx_buf.is_empty()
                        && Self::can_share_burst(&chosen, s.stream_id, s.tx_epoch)
                })
                .map(|s| s.stream_id)
                .min();
            let Some(sid) = bulk_sid else {
                break;
            };
            let (raw_chunk, fin, offset, epoch) = {
                let st = self.streams.get_mut(&sid).unwrap();
                let take = st.tx_buf.len().min(max_raw);
                let chunk: Vec<u8> = st.tx_buf.drain(..take).collect();
                let fin = st.tx_closed && st.tx_buf.is_empty();
                let off = st.tx_offset;
                st.tx_offset += chunk.len() as u64;
                (chunk, fin, off, st.tx_epoch)
            };
            self.bytes_tx_app += raw_chunk.len() as u64;
            chosen.push(SubframeState {
                stream_id: sid,
                stream_offset: offset,
                raw_data: raw_chunk,
                was_fin: fin,
                urgent: false,
                epoch,
            });
        }

        if chosen.is_empty() {
            return None;
        }

        if chosen.len() == 1 {
            let sf = &chosen[0];
            let (comp_bytes, alg) = self.compress_subframe_locked(sf);
            let seq = self.alloc_seq();
            let mut frame = L2Frame::new(FrameType::Data, self.session_local_addr(), peer);
            frame.seq = seq;
            frame.stream_id = sf.stream_id;
            frame.session_id = self.session_id;
            frame.flags = FrameFlags {
                comp_alg: alg,
                fin: sf.was_fin,
                urgent: sf.urgent,
                tx_epoch: sf.epoch,
                ..Default::default()
            }
            .to_u8();
            frame.stream_offset = sf.stream_offset as u32;
            frame.payload = comp_bytes;
            return Some((frame, gear.gear_id, chosen));
        }

        let wire_subs: Vec<SubFrame> = chosen
            .iter()
            .map(|sf| {
                let (comp_bytes, alg) = self.compress_subframe_locked(sf);
                SubFrame {
                    stream_id: sf.stream_id,
                    flags: FrameFlags {
                        comp_alg: alg,
                        fin: sf.was_fin,
                        urgent: sf.urgent,
                        tx_epoch: sf.epoch,
                        ..Default::default()
                    }
                    .to_u8(),
                    stream_offset: sf.stream_offset as u32,
                    payload: comp_bytes,
                }
            })
            .collect();
        let seq = self.alloc_seq();
        let mut frame = L2Frame::new(FrameType::DataBurst, self.session_local_addr(), peer);
        frame.seq = seq;
        frame.stream_id = chosen[0].stream_id;
        frame.session_id = self.session_id;
        frame.subframes = wire_subs;
        Some((frame, gear.gear_id, chosen))
    }

    /// Remove every pending (in-flight or retry) piece of `stream_id` from the TX path after an
    /// abort. A DATA frame on the stream is dropped; a mixed DATA_BURST keeps its other streams'
    /// subframes by moving them to the front of `retry_subframes` so they are re-packed without
    /// the aborted data. Returns whether anything was removed.
    fn purge_stream_tx_locked(&mut self, stream_id: u8) -> bool {
        let before_retries = self.retry_subframes.len();
        self.retry_subframes.retain(|sf| sf.stream_id != stream_id);
        let mut removed = self.retry_subframes.len() != before_retries;
        let hit = self.in_flight.as_ref().is_some_and(|inf| match inf.frame.ftype {
            FrameType::Data => inf.frame.stream_id == stream_id,
            FrameType::DataBurst => inf.subframes.iter().any(|sf| sf.stream_id == stream_id),
            _ => false,
        });
        if hit {
            let inf = self.in_flight.take().expect("in_flight checked above");
            let mut keep: Vec<SubframeState> = inf
                .subframes
                .into_iter()
                .filter(|sf| sf.stream_id != stream_id)
                .collect();
            if !keep.is_empty() {
                keep.append(&mut self.retry_subframes);
                self.retry_subframes = keep;
            }
            removed = true;
        }
        removed
    }

    fn rechunk_in_flight_for_current_gear_locked(&mut self) -> bool {
        let Some(inf) = self.in_flight.clone() else {
            return false;
        };
        let mut subs = inf.subframes;
        if subs.is_empty() && !inf.raw_data.is_empty() && inf.frame.ftype == FrameType::Data {
            subs.push(SubframeState {
                stream_id: inf.frame.stream_id,
                stream_offset: inf.frame.stream_offset as u64,
                raw_data: inf.raw_data,
                was_fin: inf.was_fin,
                urgent: inf.frame.is_urgent(),
                epoch: inf.frame.tx_epoch(),
            });
        }
        if subs.is_empty() {
            return false;
        }
        subs.append(&mut self.retry_subframes);
        self.retry_subframes = subs;
        self.in_flight = None;
        if let Some((frm, g, chosen)) = self.pick_next_data_frame_locked() {
            self.set_in_flight_locked(frm, g, 0, Vec::new(), false, Some(chosen));
            true
        } else {
            false
        }
    }

    fn probe_silent_peer_locked(&mut self, now: MonoTime) -> (bool, Option<String>) {
        if self.link_state != LinkState::Connected || !self.qsy_state.is_idle() {
            return (false, None);
        }
        let Some(peer) = self.peer_addr.clone() else {
            return (false, None);
        };
        if let Some(inf) = &self.in_flight {
            return (inf.is_probe, None);
        }
        let silent_sec = self
            .last_peer_rx_mono
            .map(|t| now.saturating_duration_since(t).as_secs_f64())
            .unwrap_or(0.0);
        if silent_sec < PEER_SILENT_PROBE_SEC {
            return (false, None);
        }
        if !self.retry_subframes.is_empty() || self.streams.values().any(|s| !s.tx_buf.is_empty()) {
            return (false, None);
        }
        let seq = self.alloc_seq();
        let mut frame = L2Frame::new(FrameType::Data, self.session_local_addr(), peer.clone());
        frame.seq = seq;
        frame.stream_id = StreamId::RawCq as u8;
        frame.session_id = self.session_id;
        let ctrl_g = self.control_gear;
        self.set_in_flight_locked(frame, ctrl_g, 0, Vec::new(), false, None);
        if let Some(inf) = self.in_flight.as_mut() {
            inf.is_probe = true;
        }
        let msg = format!(
            "[L2] {} silent — probing before accepting other callers",
            peer.format_call()
        );
        (true, Some(msg))
    }

    #[allow(clippy::too_many_arguments)]
    fn deliver_stream_subframe_locked(
        &mut self,
        seq: u16,
        sub_idx: i16,
        stream_id: u8,
        stream_offset: u64,
        payload: &[u8],
        comp_alg: u8,
        is_fin: bool,
        is_urgent: bool,
        tx_epoch: u8,
    ) -> Vec<(u8, u64, Vec<u8>, bool)> {
        let dedup_key = (seq, sub_idx);
        if self.rx_delivered_seqs.contains(&dedup_key) {
            return Vec::new();
        }
        let Ok(mut raw_data) = decompress_payload(payload, comp_alg) else {
            return Vec::new();
        };
        self.rx_delivered_seqs.push_back(dedup_key);
        if self.rx_delivered_seqs.len() > 1024 {
            while self.rx_delivered_seqs.len() > 512 {
                self.rx_delivered_seqs.pop_front();
            }
        }

        if !self.streams.contains_key(&stream_id) {
            self.open_stream_locked(stream_id, "", true, is_urgent, 0);
        }
        let st = self.streams.get_mut(&stream_id).unwrap();
        let mut off = stream_offset;
        let ep = tx_epoch & 1;
        // A different epoch on an open stream means the sender aborted the transfer and restarted
        // (and its abort frame was lost): the sender only flips its epoch after the previous
        // transfer was fully acknowledged (we are then closed) or after an abort.
        if st.rx_closed || ep != st.rx_epoch {
            if st.rx_closed && ep == st.rx_epoch {
                return Vec::new();
            }
            st.rx_offset = 0;
            st.rx_closed = false;
            st.rx_aborted = false;
            st.rx_fin_offset = None;
            st.rx_ooo.clear();
            st.rx_epoch = ep;
            // Receiving data on `ep` proves the peer already moved to that epoch, so stop retrying
            // any pending RX abort asking for `ep` (even if the peer's SACK for it was lost).
            self.unacked_aborts.retain(|u| {
                !(u.frame.stream_id == stream_id
                    && u.frame.meta_get("side").and_then(cbor_as_str) == Some("rx")
                    && u.frame.meta_get("epoch").and_then(cbor_as_i64) == Some(i64::from(ep)))
            });
        }

        if is_fin {
            let fin_end = off + raw_data.len() as u64;
            st.rx_fin_offset = Some(st.rx_fin_offset.map_or(fin_end, |prev| prev.max(fin_end)));
        }

        if off < st.rx_offset {
            let skip = (st.rx_offset - off) as usize;
            if (skip < raw_data.len()) || (skip == raw_data.len() && !raw_data.is_empty() && is_fin && !st.rx_closed) {
                raw_data.drain(..skip);
                off = st.rx_offset;
            }
        }

        if off >= st.rx_offset && (!raw_data.is_empty() || is_fin) {
            let replace = st
                .rx_ooo
                .get(&off)
                .is_none_or(|prev| raw_data.len() > prev.len());
            if replace {
                let prev_bytes = st.rx_ooo.get(&off).map_or(0, Vec::len);
                let cur_total: usize = st.rx_ooo.values().map(Vec::len).sum();
                let new_total = cur_total.saturating_sub(prev_bytes).saturating_add(raw_data.len());
                if off == st.rx_offset || new_total <= MAX_RX_OOO_BYTES_PER_STREAM {
                    st.rx_ooo.insert(off, raw_data);
                } else {
                    // Already SACKed, so the sender will not resend it: make the loss visible.
                    let msg = format!(
                        "[L2] Stream #{stream_id} out-of-order buffer full ({cur_total} B, cap {MAX_RX_OOO_BYTES_PER_STREAM} B): dropped {} B at offset {off} (expecting {})",
                        raw_data.len(),
                        st.rx_offset
                    );
                    self.deferred_traces.push(msg);
                }
            }
        }

        let mut delivered = Vec::new();
        let mut bytes_delivered: u64 = 0;
        while let Some(chunk) = st.rx_ooo.remove(&st.rx_offset) {
            let cur_off = st.rx_offset;
            st.rx_offset += chunk.len() as u64;
            bytes_delivered += chunk.len() as u64;

            let old_keys: Vec<u64> = st
                .rx_ooo
                .keys()
                .copied()
                .filter(|&o| o < st.rx_offset)
                .collect();
            for old_off in old_keys {
                if let Some(old_buf) = st.rx_ooo.remove(&old_off) {
                    let cut = (st.rx_offset - old_off) as usize;
                    if cut < old_buf.len() {
                        let rest = old_buf[cut..].to_vec();
                        let replace = st
                            .rx_ooo
                            .get(&st.rx_offset)
                            .is_none_or(|prev| rest.len() > prev.len());
                        if replace {
                            st.rx_ooo.insert(st.rx_offset, rest);
                        }
                    }
                }
            }

            let chunk_fin = st.rx_fin_offset.is_some_and(|fe| st.rx_offset >= fe);
            if chunk_fin {
                st.rx_closed = true;
                // A completed transfer is not an aborted one: a retransmit of its final burst
                // (our FIN SACK lost) must get a SACK, never a STREAM_RESUME abort.
                st.rx_aborted = false;
                st.rx_fin_offset = None;
            }
            delivered.push((st.stream_id, cur_off, chunk, chunk_fin));
        }
        self.bytes_rx_app += bytes_delivered;
        delivered
    }

    /// A wide-session `rec_gear` of N1 means nothing to a peer without the N1 bridge (its wide
    /// ladder has no N1, so it would hold its current gear): recommend G0 as before instead.
    fn rec_gear_for_peer_locked(&self, rec: GearId, use_narrow: bool) -> GearId {
        if rec == GearId::N1 && !use_narrow && !self.narrow_only && !self.peer_wide_n1_bridge {
            GearId::G0
        } else {
            rec
        }
    }

    fn reply_and_rec_gear_locked(
        &self,
        rx: &HarqRxResult,
        use_narrow: bool,
        wide_reply: GearId,
    ) -> (GearId, GearId) {
        let mut est = rx.est_snr_db;
        let mut evm = rx.evm_db;
        let heard_narrow = rx.header.as_ref().is_some_and(|h| h.narrow_mode);
        if use_narrow {
            if !heard_narrow {
                est += NARROW_SNR_OFFSET_DB;
                evm -= NARROW_SNR_OFFSET_DB;
            }
            if est < NARROW_EST_SNR_FOR_N1_DB {
                return (GearId::G0, GearId::G0);
            }
            return (
                GearId::N1,
                recommend_narrow_gear_for_channel(est, Some(evm), rx.delay_spread_ms),
            );
        }
        if heard_narrow {
            // 400-baud narrow burst inside a wide session:
            // - Below N1 threshold: stay in G0 (80 bps).
            // - Between N1 threshold and +10 dB narrow SNR (or delay spread >= 2.25 ms, beyond wide
            //   l_post=4.58 ms): bridge with 500 Hz N1 (240 bps, 3x faster than G0 with no 7.8 dB
            //   bandwidth dilution). Upshift G0 -> N1 at >= +6.5 dB effSNR; hold an already-clean N1
            //   burst with hysteresis down to N1's +5.0 dB min_snr_db floor.
            // - At >= +10 dB narrow SNR with tau_rms < 2.25 ms: step back up into wide G1+.
            if est < NARROW_EST_SNR_FOR_G1_DB || rx.delay_spread_ms >= 2.25 {
                let n1_allowed = self
                    .acm
                    .index_of(GearId::N1)
                    .is_some_and(|i| i >= self.acm.min_idx && i <= self.acm.max_idx);
                if n1_allowed {
                    let heard_n1 = rx.header.as_ref().is_some_and(|h| h.gear_id == GearId::N1);
                    let n_rec = recommend_narrow_gear_for_channel(est, Some(evm), rx.delay_spread_ms);
                    if (est >= NARROW_EST_SNR_FOR_N1_DB && n_rec != GearId::G0)
                        || (heard_n1 && rx.payload_ok && est >= 5.0)
                    {
                        return (GearId::N1, GearId::N1);
                    }
                }
                return (GearId::G0, GearId::G0);
            }
            est -= NARROW_SNR_OFFSET_DB;
            evm += NARROW_SNR_OFFSET_DB;
        }
        (
            wide_reply,
            self.acm.recommend_gear_for_channel(
                est,
                Some(evm),
                rx.delay_spread_ms,
                rx.doppler_coherence,
            ),
        )
    }

    fn queued_tx_items_locked(&self) -> Vec<String> {
        let mut items = Vec::new();
        for d in &self.pending_dgrams_tx {
            items.push(format!(
                "DGRAM/{} seq={} gear={}",
                port_name(d.frame.stream_id),
                d.frame.seq,
                d.gear_id.as_str()
            ));
        }
        for _ in &self.pending_beacons_tx {
            items.push("BEACON".to_owned());
        }
        for c in &self.pending_control_tx {
            if !c.session_bound {
                items.push(format!(
                    "{} seq={} gear={}",
                    control_kind(&c.frame),
                    c.frame.seq,
                    c.gear_id.as_str()
                ));
            }
        }
        // Outbound CONNECT and Wide sessions are gated by passive passband BUSY; an already-Connected
        // narrow ARQ link bypasses it (VARA HF / PACTOR semantics, #62).
        if (self.link_state == LinkState::Connecting
            || (self.link_state == LinkState::Connected && !self.session_is_narrow_locked()))
            && (self.in_flight.as_ref().is_some_and(|inf| !inf.is_probe)
                || !self.retry_subframes.is_empty()
                || self.streams.values().any(|s| !s.tx_buf.is_empty()))
        {
            let what = self
                .in_flight
                .as_ref()
                .map(|inf| ftype_name(inf.frame.ftype))
                .unwrap_or("DATA");
            let peer_s = self
                .peer_addr
                .as_ref()
                .map(|p| p.format_call())
                .unwrap_or_else(|| "peer".to_owned());
            items.push(format!("{what} (link with {peer_s})"));
        }
        items
    }

    #[allow(clippy::too_many_arguments)]
    fn record_tx_item_locked(
        &mut self,
        state: &str,
        kind: &str,
        seq: u16,
        gear: GearId,
        size: usize,
        reason: &str,
        held_sec: f64,
        dur_sec: Option<f64>,
    ) -> TxHistoryItem {
        let rec = TxHistoryItem {
            utc: Utc::now().format("%H:%M:%SZ").to_string(),
            state: state.to_owned(),
            kind: kind.to_owned(),
            seq,
            gear: gear.as_str().to_owned(),
            bytes: size as u64,
            held_sec: round1(held_sec),
            dur_sec: dur_sec.map(round2),
            reason: reason.to_owned(),
        };
        self.tx_history.push(rec.clone());
        if self.tx_history.len() > 200 {
            let drain = self.tx_history.len() - 200;
            self.tx_history.drain(..drain);
        }
        self.tx_event_seq += 1;
        rec
    }

    fn build_tx_pending_locked(&self, now: MonoTime) -> Vec<TxQueueItem> {
        let mut pending = Vec::new();
        if let Some(active) = &self.active_tx_item {
            pending.push(active.clone());
        }
        for d in &self.pending_dgrams_tx {
            let held = d
                .held_since
                .map(|t| now.saturating_duration_since(t).as_secs_f64())
                .unwrap_or(0.0);
            let waiting = d.held_since.is_some();
            let left = if waiting && self.tx_expire_sec > 0.0 {
                Some(round1((self.tx_expire_sec - held).max(0.0)))
            } else {
                None
            };
            pending.push(TxQueueItem {
                kind: format!("DGRAM/{}", port_name(d.frame.stream_id)),
                seq: d.frame.seq,
                gear: d.gear_id.as_str().to_owned(),
                bytes: d.frame.payload.len() as u64,
                state: if waiting { "waiting" } else { "queued" }.to_owned(),
                reason: if waiting {
                    if self.tx_hold { "TX Hold" } else { "channel busy" }
                } else {
                    ""
                }
                .to_owned(),
                held_sec: round1(held),
                expires_in_sec: left,
            });
        }
        for b in &self.pending_beacons_tx {
            let held = b
                .held_since
                .map(|t| now.saturating_duration_since(t).as_secs_f64())
                .unwrap_or(0.0);
            let waiting = b.held_since.is_some();
            let left = if waiting && self.tx_expire_sec > 0.0 {
                Some(round1((self.tx_expire_sec - held).max(0.0)))
            } else {
                None
            };
            pending.push(TxQueueItem {
                kind: "BEACON".to_owned(),
                seq: b.seq_num,
                gear: if b.narrow_mode { "G0" } else { "G1" }.to_owned(),
                bytes: 0,
                state: if waiting { "waiting" } else { "queued" }.to_owned(),
                reason: if waiting {
                    if self.tx_hold { "TX Hold" } else { "channel busy" }
                } else {
                    ""
                }
                .to_owned(),
                held_sec: round1(held),
                expires_in_sec: left,
            });
        }
        for c in &self.pending_control_tx {
            let held = c
                .held_since
                .map(|t| now.saturating_duration_since(t).as_secs_f64())
                .unwrap_or(0.0);
            let waiting = c.held_since.is_some();
            let left = if waiting && self.tx_expire_sec > 0.0 {
                Some(round1((self.tx_expire_sec - held).max(0.0)))
            } else {
                None
            };
            pending.push(TxQueueItem {
                kind: control_kind(&c.frame),
                seq: c.frame.seq,
                gear: c.gear_id.as_str().to_owned(),
                bytes: c.frame.payload.len() as u64,
                state: if waiting { "waiting" } else { "queued" }.to_owned(),
                reason: if waiting {
                    if self.tx_hold { "TX Hold" } else { "channel busy" }
                } else {
                    ""
                }
                .to_owned(),
                held_sec: round1(held),
                expires_in_sec: left,
            });
        }
        pending
    }
}

struct EngineCore {
    backend: Arc<dyn L2RigBackend>,
    phy: Mutex<HarqPhyModem>,
    logger: Option<Arc<FieldTrialLogger>>,
    clock: Arc<dyn Clock>,
    tx_quality: TxQualityMonitor,
    state: Mutex<EngineState>,
    callbacks: Mutex<EngineCallbacks>,
    running: AtomicBool,
    stopping: AtomicBool,
}

/// Full Layer 2 half-duplex HF link engine binding `HarqPhyModem` + `L2RigBackend` + Upper-Layer API.
pub struct OpenHFLinkEngine {
    core: Arc<EngineCore>,
    worker: Mutex<Option<JoinHandle<()>>>,
    cal_thread: Mutex<Option<JoinHandle<()>>>,
}

impl OpenHFLinkEngine {
    pub fn new(
        config: EngineConfig,
        backend: Arc<dyn L2RigBackend>,
        phy: Option<HarqPhyModem>,
        logger: Option<Arc<FieldTrialLogger>>,
    ) -> Result<Self, EngineError> {
        Self::new_with_clock(config, backend, phy, logger, Arc::new(WallClock::new()))
    }

    /// Construct a link engine driven by a custom monotonic `Clock` (e.g. `SimClock` for
    /// deterministic virtual-time HF channel simulation).
    pub fn new_with_clock(
        config: EngineConfig,
        backend: Arc<dyn L2RigBackend>,
        phy: Option<HarqPhyModem>,
        logger: Option<Arc<FieldTrialLogger>>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, EngineError> {
        let local_addr = CallsignAddress::parse(&config.callsign)?;
        // 540 s is EngineConfig's default: treat it as "follow the profile's ID interval".
        // Any other value was chosen by the operator (`--id-interval-sec`) and is kept as is,
        // including across live profile switches.
        let id_interval_from_profile = (config.id_interval_sec - 540.0).abs() < 1e-6;
        let effective_id_sec = if id_interval_from_profile {
            profile_id_interval_sec(&config.bandplan_profile)
        } else {
            config.id_interval_sec
        };
        let id_tracker = StationIdTracker::new(&config.callsign, effective_id_sec)?;
        let profile = Arc::new(config.bandplan_profile);
        let enforce_bandplan = config.enforce_bandplan;
        let narrow_only = config.narrow_only;
        let narrow_locked = config.narrow_locked.unwrap_or(narrow_only);
        let unattended = config.unattended;
        let ignore_busy = config.ignore_busy && !unattended;
        let acm = AcmController::new(
            config.initial_gear,
            config.min_gear,
            config.max_gear,
            true,
            narrow_only,
            0.35,
        );
        let control_gear = if narrow_only && !config.control_gear.is_narrow() {
            GearId::N1
        } else {
            config.control_gear
        };
        let mut rng = match config.deterministic_seed {
            Some(seed) => FastRng { state: seed.max(1) },
            None => FastRng::from_entropy(),
        };
        let next_seq = rng.gen_u16_nonzero();
        let tx_expire_sec = normalize_tx_expire(config.tx_expire_sec);

        let st = EngineState {
            local_addr,
            local_aliases: Vec::new(),
            active_called_addr: None,
            capabilities: config.capabilities,
            peer_capabilities: Vec::new(),
            peer_wide_n1_bridge: false,
            narrow_only,
            base_narrow_only: narrow_only,
            session_forced_narrow: false,
            narrow_locked,
            ohfd_guard_band: None,
            applied_busy_exclude: None,
            unattended,
            ignore_busy,
            profile,
            enforce_bandplan,
            id_interval_from_profile,
            regulatory_blocks: 0,
            last_interrogation_mono: None,
            last_peer_rx_mono: None,
            busy_tx_wait_since: None,
            id_retry_after: None,
            busy_ctx: None,

            init_initial_gear: config.initial_gear,
            init_min_gear: config.min_gear,
            init_max_gear: config.max_gear,
            init_control_gear: config.control_gear,
            acm,
            control_gear,

            ack_timeout_sec: config.ack_timeout_sec,
            max_harq_attempts: config.max_harq_attempts.max(1),
            max_link_timeouts: config.max_link_timeouts.max(1),
            id_tracker,
            cw_id_enabled: config.cw_id_enabled,
            cw_id_wpm: config.cw_id_wpm,
            cw_id_tone_hz: config.cw_id_tone_hz,
            cw_id_tx_count: 0,
            session_had_tx: false,
            pending_cw_id: None,

            monitor_dgrams: config.monitor_dgrams,
            auto_ack_anycast_dgrams: config.auto_ack_anycast_dgrams,
            dgram_dedup_ttl_sec: config.dgram_dedup_ttl_sec,

            link_state: LinkState::Idle,
            peer_addr: None,
            session_id: 0,
            last_disconnect_reason: String::new(),
            connect_originator: String::new(),
            session_carrier_hz: USB_CARRIER_HZ as f64,
            last_connect_seq: None,
            last_sent_sack: None,
            outbound_report_at: None,
            sack_upgrade_blocked_at: None,
            last_data_ack_seq: None,
            accept_inbound_connects: true,
            peer_supports_zstd: false,

            rng,
            next_seq,
            next_item_id: 0,
            beacon_seq: 0,
            in_flight: None,
            retry_subframes: Vec::new(),
            busy_reply_sent: HashMap::new(),
            last_disconnected_session: None,
            stale_disc_reply_mono: None,
            consecutive_link_timeouts: 0,
            streams: BTreeMap::new(),
            rx_delivered_seqs: VecDeque::new(),
            pending_control_tx: Vec::new(),
            unacked_aborts: Vec::new(),
            peer_abort_seqs: Vec::new(),
            pending_dgrams_tx: Vec::new(),
            pending_beacons_tx: Vec::new(),

            busy_hold_started: None,
            busy_hold_logged: None,
            busy_hold_items: Vec::new(),
            last_rx_burst_mono: None,
            sack_yield_until: None,
            deferred_traces: Vec::new(),

            tx_hold: false,
            tx_expire_sec,
            busy_sensitivity: "normal".to_owned(),
            busy_threshold_offset_db: 0.0,
            tx_history: Vec::new(),
            tx_event_seq: 0,
            active_tx_item: None,
            calibrating_tx: false,
            mac: SharedChannelMac::new(),
            joined_talkgroups: BTreeSet::new(),
            relay_enabled: false,
            relay_tx_count: 0,
            last_auto_relay_mono: None,
            rx_relay_dedup: HashMap::new(),
            last_relayable_msg: None,
            pending_auto_relays: Vec::new(),
            bulletins: BulletinManager::new(),
            qsy_config: config.qsy_config.clone(),
            qsy_state: QsyState::Idle,
            next_qsy_qid: 1,
            last_committed_qsy: None,
            qsy_guard: None,
            qsy_aborted: None,
            cal_mode: None,

            recent_ack_req_dgrams: HashMap::new(),
            rx_dgram_dedup: HashMap::new(),
            heard: HashMap::new(),
            beacon_cfg: BeaconConfig::default(),

            last_rx_snr_db: None,
            last_rx_evm_db: None,
            last_rx_cfo_hz: 0.0,
            last_hum_freq_hz: 0.0,
            last_delay_spread_ms: 0.0,
            last_doppler_coherence: 0.0,
            rx_channel_seq: 0,
            last_rx_doppler_hz: 0.0,
            last_rx_blanked_frac: 0.0,
            last_rx_h_profile_db: Vec::new(),
            last_rx_h_profile_wide: false,
            peer_report_seq: 0,
            last_peer_rx_snr_db: None,
            last_peer_rx_evm_db: None,
            last_peer_tx_gear: None,
            frames_tx: 0,
            frames_rx: 0,
            harq_repairs_tx: 0,
            harq_repairs_rx: 0,
            bytes_tx_app: 0,
            bytes_rx_app: 0,
            bytes_tx_wire: 0,
        };

        Ok(Self {
            core: Arc::new(EngineCore {
                backend,
                phy: Mutex::new(phy.unwrap_or_default()),
                logger,
                clock,
                tx_quality: TxQualityMonitor::new(),
                state: Mutex::new(st),
                callbacks: Mutex::new(EngineCallbacks::default()),
                running: AtomicBool::new(false),
                stopping: AtomicBool::new(false),
            }),
            worker: Mutex::new(None),
            cal_thread: Mutex::new(None),
        })
    }

    /// Current monotonic time according to this engine's `Clock`.
    pub fn clock_now(&self) -> MonoTime {
        self.core.clock.now()
    }

    /// Earliest upcoming internal timer deadline (ACK timeout, retry backoff, pending CW ID,
    /// beacon schedule, periodic § 97.119 ID, or silent-peer liveness probe). Used by virtual-time
    /// discrete-event simulators to fast-forward idle intervals without sleeping.
    pub fn next_timer_deadline(&self) -> Option<MonoTime> {
        let st = self.core.state.lock().unwrap();
        let mut best: Option<MonoTime> = None;
        let mut consider = |t: MonoTime| {
            best = Some(match best {
                Some(cur) => cur.min(t),
                None => t,
            });
        };
        if let Some(inf) = &st.in_flight {
            if let Some(b) = inf.blocked_until {
                consider(b);
            } else if let Some(lt) = inf.last_tx_time {
                consider(lt + Duration::from_secs_f64(inf.retry_timeout_sec.max(0.05)));
            } else {
                consider(self.core.clock.now());
            }
        }
        for d in &st.pending_dgrams_tx {
            consider(d.ready_at);
        }
        if let Some(nt) = st.mac.nav_until() {
            if nt > self.core.clock.now() {
                consider(nt);
            }
        }
        if let Some(bt) = st.mac.csma_backoff_until() {
            if bt > self.core.clock.now() {
                consider(bt);
            }
        }
        for rel in &st.pending_auto_relays {
            consider(rel.ready_at);
        }
        if let Some(cw) = &st.pending_cw_id {
            let now = self.core.clock.now();
            if now < cw.not_before {
                consider(cw.not_before);
            } else {
                consider(cw.expires);
            }
        }
        if let Some(retry_t) = st.id_retry_after {
            consider(retry_t);
        }
        if st.beacon_cfg.enabled && st.accept_inbound_connects {
            if let Some(nt) = st.beacon_cfg.next_tx_mono {
                consider(nt);
            }
        }
        if matches!(st.link_state, LinkState::Connecting | LinkState::Connected)
            && st.id_tracker.tx_since_last_id
        {
            if let Some(last_id) = st.id_tracker.last_id_monotonic {
                consider(last_id + Duration::from_secs_f64(st.id_tracker.max_interval_sec));
            }
        }
        if let Some(qt) = st.qsy_state.next_timer_deadline() {
            consider(qt);
        }
        if st.qsy_aborted.is_some() {
            consider(self.core.clock.now());
        }
        if let Some(g) = &st.qsy_guard {
            consider(g.next_probe_at.map_or(g.deadline, |p| p.min(g.deadline)));
        }
        if st.link_state == LinkState::Connected
            && st.in_flight.is_none()
            && st.qsy_state.is_idle()
        {
            if let Some(last_rx) = st.last_peer_rx_mono {
                consider(last_rx + Duration::from_secs_f64(PEER_SILENT_PROBE_SEC));
            }
        }
        best
    }

    pub fn set_callbacks(&self, cbs: EngineCallbacks) {
        *self.core.callbacks.lock().unwrap() = cbs;
    }

    pub fn update_callbacks<F: FnOnce(&mut EngineCallbacks)>(&self, f: F) {
        let mut g = self.core.callbacks.lock().unwrap();
        f(&mut g);
    }

    pub fn set_accept_inbound_connects(&self, accept: bool) {
        let changed = {
            let mut st = self.core.state.lock().unwrap();
            let prev = st.accept_inbound_connects;
            st.accept_inbound_connects = accept;
            if !accept {
                st.pending_auto_relays.clear();
            }
            prev != accept
        };
        if changed {
            self.core.emit_status();
        }
    }

    pub fn set_tx_expire_sec(&self, sec: f64) {
        let val = if sec > 0.0 { Some(sec) } else { None };
        let _ = self.set_tx_expire(val, "api");
    }

    /// Change the pending-TX auto-expire live (`None` / `<= 0` = never). Returns effective setting (`fix11`).
    pub fn set_tx_expire(&self, seconds: Option<f64>, source: &str) -> Option<f64> {
        let (old, new) = {
            let mut st = self.core.state.lock().unwrap();
            let old = st.expire_setting();
            st.tx_expire_sec = normalize_tx_expire(seconds.unwrap_or(0.0));
            let new = st.expire_setting();
            (old, new)
        };
        if old != new {
            let fmt_v = |v: Option<f64>| {
                v.map(|x| format!("{x:.1} s"))
                    .unwrap_or_else(|| "never".to_owned())
            };
            self.core.trace(&format!(
                "[TX] Auto-expire pending TX: {} -> {}",
                fmt_v(old),
                fmt_v(new)
            ));
        }
        if let Some(logger) = &self.core.logger {
            let mut m = JsonMap::new();
            m.insert("source".to_owned(), json!(source));
            m.insert("old".to_owned(), json!(old));
            m.insert("new".to_owned(), json!(new));
            m.insert("changed".to_owned(), json!(old != new));
            logger.log_event("tx_expire_changed", m);
        }
        if old != new {
            self.core.emit_status();
        }
        new
    }

    /// Current live BUSY sensitivity preset and extra threshold offset (`fix11`).
    pub fn busy_settings(&self) -> (String, f64) {
        let st = self.core.state.lock().unwrap();
        (
            st.busy_sensitivity.clone(),
            round2(st.busy_threshold_offset_db),
        )
    }

    /// Change BUSY sensitivity preset (`"normal"` / `"low"`) and/or extra offset (`-6..=12 dB`) live (`fix11`).
    pub fn set_busy_settings(
        &self,
        sensitivity: Option<&str>,
        extra_offset_db: Option<f64>,
        source: &str,
    ) -> Result<(String, f64), String> {
        let (old_preset, old_extra, new_preset, new_extra, settings, applied) = {
            let mut st = self.core.state.lock().unwrap();
            let preset = match sensitivity {
                Some(s) => s.trim().to_ascii_lowercase(),
                None => st.busy_sensitivity.clone(),
            };
            if busy_sensitivity_settings(&preset, 0.0).is_none() {
                return Err(format!(
                    "unknown BUSY sensitivity {preset:?} (use normal or low)"
                ));
            }
            let extra = match extra_offset_db {
                Some(v) => {
                    if !v.is_finite() {
                        return Err("extra_offset_db must be a finite number".to_owned());
                    }
                    v.clamp(-6.0, 12.0)
                }
                None => st.busy_threshold_offset_db,
            };
            let old_p = st.busy_sensitivity.clone();
            let old_e = round2(st.busy_threshold_offset_db);
            st.busy_sensitivity = preset.clone();
            st.busy_threshold_offset_db = extra;
            let new_e = round2(extra);
            let settings = busy_sensitivity_settings(&preset, extra).unwrap();
            // Inside the lock (fix11 review): concurrent calls reach the detector in the exact order
            // they updated the engine, so reported settings always match the detector's.
            let applied = self.core.backend.request_busy_sensitivity(
                settings.offset_db,
                settings.votes_needed,
                settings.votes_window,
            );
            (old_p, old_e, preset, new_e, settings, applied)
        };

        let changed = old_preset != new_preset || (old_extra - new_extra).abs() > 1e-9;
        if changed {
            self.core.trace(&format!(
                "[BUSY] Sensitivity {old_preset} {old_extra:+.1} dB -> {new_preset} {new_extra:+.1} dB \
                 (thresholds {:+.1} dB, {}-of-{} hops)",
                settings.offset_db, settings.votes_needed, settings.votes_window
            ));
        }
        if let Some(logger) = &self.core.logger {
            let mut m = JsonMap::new();
            m.insert("source".to_owned(), json!(source));
            m.insert(
                "old".to_owned(),
                json!({"busy_sensitivity": old_preset, "busy_threshold_offset_db": old_extra}),
            );
            m.insert(
                "new".to_owned(),
                json!({"busy_sensitivity": new_preset, "busy_threshold_offset_db": new_extra}),
            );
            m.insert("changed".to_owned(), json!(changed));
            m.insert("applied_to_detector".to_owned(), json!(applied));
            m.insert("offset_db".to_owned(), json!(round2(settings.offset_db)));
            m.insert(
                "votes".to_owned(),
                json!(format!("{}-of-{}", settings.votes_needed, settings.votes_window)),
            );
            logger.log_event("busy_settings_changed", m);
        }
        if changed {
            self.core.emit_status();
        }
        Ok((new_preset, new_extra))
    }

    /// Directly advance one iteration of the L2 event loop (useful for deterministic tests).
    pub fn run_tick(&self, rx_timeout: Duration) {
        self.core.run_tick(rx_timeout);
    }

    pub fn start(&self) {
        if self.core.running.swap(true, Ordering::SeqCst) {
            return;
        }
        self.core.stopping.store(false, Ordering::SeqCst);
        self.core.backend.clear_tx_stop();
        let tx_hold = self.core.state.lock().unwrap().tx_hold;
        self.core.backend.set_tx_inhibit(tx_hold);
        let core = Arc::clone(&self.core);
        let name = format!("ohf-l2-{}", core.state.lock().unwrap().local_addr.format_call());
        let handle = thread::Builder::new()
            .name(name)
            .spawn(move || {
                while core.running.load(Ordering::SeqCst) {
                    core.run_tick(Duration::from_millis(50));
                }
            })
            .expect("spawn ohf-l2 worker");
        *self.worker.lock().unwrap() = Some(handle);
    }

    pub fn stop(&self) {
        self.core.stopping.store(true, Ordering::SeqCst);
        self.core.running.store(false, Ordering::SeqCst);
        self.core.backend.stop_tx();
        self.core.clear_tx_queue_reason("modem stopped");
        if let Some(h) = self.worker.lock().unwrap().take() {
            let _ = h.join();
        }
        if let Some(h) = self.cal_thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }

    pub fn set_registered_callsigns(&self, callsigns: &[&str]) -> Vec<String> {
        let mut parsed = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for raw in callsigns {
            let tok = raw.trim().to_ascii_uppercase();
            if tok.is_empty() {
                continue;
            }
            if let Ok(addr) = CallsignAddress::parse(&tok) {
                if addr.broadcast {
                    continue;
                }
                let key = (addr.callsign.clone(), addr.ssid);
                if seen.insert(key) {
                    parsed.push(addr);
                }
            }
        }
        if parsed.is_empty() {
            return Vec::new();
        }
        let out: Vec<String> = {
            let mut st = self.core.state.lock().unwrap();
            st.local_addr = parsed[0].clone();
            st.local_aliases = parsed[1..].to_vec();
            st.id_tracker.address = st.local_addr.clone();
            parsed.iter().map(CallsignAddress::format_call).collect()
        };
        self.core.emit_status();
        out
    }

    pub fn connect(
        &self,
        peer_callsign: &str,
        initial_gear: Option<GearId>,
        carrier_hz: Option<f64>,
    ) -> Result<(), EngineError> {
        let peer_addr = CallsignAddress::parse(peer_callsign)?;
        let old_peer = {
            let mut st = self.core.state.lock().unwrap();
            if matches!(st.link_state, LinkState::Connecting | LinkState::Connected) {
                // Issue #62: taking over a live session would leave the old peer repeating DATA with no
                // DISCONNECT. The caller must DISCONNECT (or ABORT) first.
                let cur = st.peer_addr.as_ref().map(|p| p.format_call()).unwrap_or_default();
                return Err(EngineError::Busy(format!(
                    "{} with {cur}; disconnect first",
                    st.link_state.as_str()
                )));
            }
            if let Some(cw) = &st.pending_cw_id {
                if cw.ends_disconnect {
                    st.pending_cw_id = None;
                }
            }
            st.pending_control_tx.retain(|c| !c.ends_disconnect);
            st.restore_base_narrow_mode_locked();
            let keep_q = st.peer_addr.is_none();
            let old_p = st.reset_session_state_locked(keep_q);
            st.peer_addr = Some(peer_addr.clone());
            st.active_called_addr = Some(st.local_addr.clone());
            st.session_id = st.alloc_session_id();
            st.last_disconnect_reason.clear();
            st.connect_originator = "local".to_owned();
            st.session_carrier_hz = carrier_hz.unwrap_or(USB_CARRIER_HZ as f64);
            if (st.session_carrier_hz - USB_CARRIER_HZ as f64).abs() > 50.0 && !st.narrow_only {
                st.session_forced_narrow = true;
                st.narrow_only = true;
                st.acm = AcmController::new(GearId::N1, GearId::G0, GearId::N3, true, true, 0.35);
                st.control_gear = GearId::N1;
            }
            st.link_state = LinkState::Connecting;
            st.last_peer_rx_mono = Some(self.core.clock.now());
            if let Some(ig) = initial_gear {
                let min_g = st.acm.ladder()[st.acm.min_idx].gear_id;
                let max_g = st.acm.ladder()[st.acm.max_idx].gear_id;
                st.acm = AcmController::new(ig, min_g, max_g, true, st.narrow_only, 0.35);
            }
            let seq = st.alloc_seq();
            let comp_vals: Vec<CborValue> = supported_comp_names()
                .into_iter()
                .map(|s| CborValue::Text(s.to_owned()))
                .collect();
            let cap_vals: Vec<CborValue> = st
                .capabilities
                .iter()
                .map(|s| CborValue::Text(s.clone()))
                .collect();
            let mut frame = L2Frame::new(FrameType::Connect, st.local_addr.clone(), peer_addr);
            frame.seq = seq;
            frame.session_id = st.session_id;
            frame.flags = FrameFlags {
                eot_id: true,
                narrow: st.narrow_only,
                ..Default::default()
            }
            .to_u8();
            frame.meta = vec![
                cbor_kv("gear", CborValue::Text(st.acm.current_gear().gear_id.as_str().to_owned())),
                cbor_kv("proto", CborValue::Text("ohf2800-l2-v3.2".to_owned())),
                cbor_kv("comp", CborValue::Array(comp_vals)),
                cbor_kv("caps", CborValue::Array(cap_vals)),
            ];
            frame.flags |= FLAG_WIDE_N1_BRIDGE | FLAG_STREAM_ABORT_CAP;
            let ctrl_g = st.control_gear;
            st.set_in_flight_locked(frame, ctrl_g, 0, Vec::new(), false, None);
            old_p
        };
        if let Some(old_cs) = old_peer {
            self.core.phy.lock().unwrap().clear_peer_entries(&old_cs);
        }
        self.core.emit_state();
        Ok(())
    }

    pub fn disconnect(&self) {
        let dial_hz = self.core.backend.cached_dial_freq_hz();
        let (emit_s, old_peer) = {
            let mut st = self.core.state.lock().unwrap();
            if st.link_state == LinkState::Disconnecting {
                // Already tearing down (queued DISCONNECT or EOT ID in flight): ignore duplicate call.
                return;
            }
            if let Some(peer) = st.peer_addr.clone() {
                let was_connected = st.link_state == LinkState::Connected;
                st.purge_session_control_tx_locked();
                st.link_state = LinkState::Disconnecting;
                if st.session_id != 0 {
                    st.last_disconnected_session = Some((peer.format_call(), st.session_id, self.core.clock.now()));
                }
                let seq = st.alloc_seq();
                let mut frame = L2Frame::new(FrameType::Disconnect, st.session_local_addr(), peer);
                frame.seq = seq;
                frame.session_id = st.session_id;
                frame.flags = FrameFlags {
                    eot_id: true,
                    ..Default::default()
                }
                .to_u8();
                frame.meta = vec![cbor_kv(
                    "id",
                    CborValue::Text(format!("DE {} SK", st.local_addr.format_call())),
                )];
                let ctrl_g = st.control_gear;
                let c_hz = st.session_carrier_hz;
                // When tearing down a live Connected session, transmit DISCONNECT immediately
                // (bypassing passive passband BUSY, waiting only for any active OHF burst);
                // when canceling an unestablished Connecting attempt, keep LBT BUSY active.
                let id = st.queue_control_tx_with_reply_locked(
                    frame,
                    ctrl_g,
                    c_hz,
                    was_connected,
                    false,
                    dial_hz,
                );
                if let Some(item) = st.pending_control_tx.iter_mut().find(|c| c.id == id) {
                    item.ends_disconnect = true;
                }
                st.in_flight = None;
                (false, None)
            } else if st.link_state != LinkState::Idle {
                let op = st.finish_disconnect_to_idle_locked();
                (true, op)
            } else {
                (false, None)
            }
        };
        if let Some(old_cs) = old_peer {
            self.core.phy.lock().unwrap().clear_peer_entries(&old_cs);
        }
        if emit_s {
            self.core.emit_state();
        }
    }

    pub fn abort(&self) {
        if self.is_calibrating_tx() {
            self.stop_calibrate_tx();
        }
        if self.core.backend.is_tx_active() {
            self.core.backend.abort_tx();
        }
        let old_peer = {
            let mut st = self.core.state.lock().unwrap();
            st.pending_control_tx.clear();
            st.pending_dgrams_tx.clear();
            st.pending_beacons_tx.clear();
            st.pending_auto_relays.clear();
            st.pending_cw_id = None;
            st.last_disconnected_session = None;
            let old_p = st.finish_disconnect_to_idle_locked();
            st.last_disconnect_reason = "aborted".to_owned();
            st.tx_event_seq += 1;
            old_p
        };
        if let Some(old_cs) = old_peer {
            self.core.phy.lock().unwrap().clear_peer_entries(&old_cs);
        }
        self.core
            .trace("[L2] Operator ABORT — cleared active session/TX queue and returned to IDLE");
        self.core.emit_state();
    }

    pub fn set_cw_id_enabled(&self, enabled: bool) -> bool {
        let (cur, emit_s, old_peer) = {
            let mut st = self.core.state.lock().unwrap();
            st.cw_id_enabled = enabled;
            let mut emit = false;
            let mut old_p = None;
            if !st.cw_id_enabled {
                if let Some(cw) = &st.pending_cw_id {
                    if cw.reason != "manual" {
                        let is_disc_cw = cw.ends_disconnect;
                        st.pending_cw_id = None;
                        if is_disc_cw && st.link_state == LinkState::Disconnecting {
                            old_p = st.finish_disconnect_to_idle_locked();
                            emit = true;
                        }
                    }
                }
            }
            (st.cw_id_enabled, emit, old_p)
        };
        if let Some(old_cs) = old_peer {
            self.core.phy.lock().unwrap().clear_peer_entries(&old_cs);
        }
        if emit_s {
            self.core.emit_state();
        }
        self.core.trace(&format!(
            "[ID] Audio CW ID {}",
            if cur { "enabled" } else { "disabled" }
        ));
        cur
    }

    pub fn send_cw_id_now(&self, text: &str) {
        let now = self.core.clock.now();
        let mut st = self.core.state.lock().unwrap();
        st.queue_cw_id_locked(now, "manual", text, 0.0, 30.0);
    }

    pub fn send_station_id(&self, text: &str) {
        let dial_hz = self.core.backend.cached_dial_freq_hz();
        let mut st = self.core.state.lock().unwrap();
        let dst = st
            .peer_addr
            .clone()
            .unwrap_or_else(|| CallsignAddress::parse("CQ").unwrap());
        let seq = st.alloc_seq();
        let mut frame = L2Frame::new(FrameType::IdFrame, st.local_addr.clone(), dst);
        frame.seq = seq;
        frame.session_id = if st.link_state == LinkState::Connected {
            st.session_id
        } else {
            0
        };
        frame.flags = FrameFlags {
            eot_id: true,
            ..Default::default()
        }
        .to_u8();
        let id_str = if text.is_empty() {
            format!("DE {} OPEN-HF-2800", st.local_addr.format_call())
        } else {
            text.to_owned()
        };
        frame.meta = vec![cbor_kv("id", CborValue::Text(id_str))];
        let ctrl_g = st.control_gear;
        let c_hz = st.session_carrier_hz;
        st.queue_control_tx_locked(frame, ctrl_g, c_hz, false, dial_hz);
    }

    pub fn set_narrow_only(&self, enabled: bool) -> bool {
        let dial_hz = self.core.backend.get_dial_freq_hz();
        let has_live_cat = self.core.backend.has_live_cat_freq();
        let mut trace_msg: Option<String> = None;
        let ok = {
            let mut st = self.core.state.lock().unwrap();
            if !enabled {
                if st.narrow_locked {
                    st.regulatory_blocks += 1;
                    trace_msg = Some(
                        "[REGULATORY] Wide mode refused: --narrow-only ceiling is locked (<=500 Hz)."
                            .to_owned(),
                    );
                    false
                } else if st.unattended
                    && ((!has_live_cat && st.profile.rules.unattended_requires_cat)
                        || dial_hz.is_none_or(|d| {
                            !in_profile_acds_wide(&st.profile, d, USB_CARRIER_HZ as f64, GearId::G1)
                        }))
                {
                    st.regulatory_blocks += 1;
                    trace_msg = Some(format!(
                        "[REGULATORY] Wide mode refused in --unattended mode under {}: live CAT frequency is unknown or outside wide unattended subbands.",
                        st.profile.name
                    ));
                    false
                } else {
                    let was_narrow = st.narrow_only;
                    st.narrow_only = false;
                    st.base_narrow_only = false;
                    st.session_forced_narrow = false;
                    if was_narrow {
                        st.reset_wide_acm_locked();
                    }
                    // Narrow slot kept for when narrow mode is turned back on (wide TX uses 1500 Hz).
                    true
                }
            } else {
                let was_narrow = st.narrow_only;
                st.narrow_only = true;
                st.base_narrow_only = true;
                st.session_forced_narrow = false;
                if !was_narrow {
                    st.acm = AcmController::new(GearId::N1, GearId::G0, GearId::N3, true, true, 0.35);
                    st.control_gear = GearId::N1;
                    if st.in_flight.is_some() {
                        st.rechunk_in_flight_for_current_gear_locked();
                    }
                }
                true
            }
        };
        if let Some(m) = trace_msg {
            self.core.trace(&m);
        }
        if ok {
            self.core.sync_busy_ohfd_guard();
            self.core.emit_status();
        }
        ok
    }

    /// Configure the `OHFD` beacon sub-band (e.g. `Some((2480.0, 2720.0))`) to exclude from BUSY
    /// detection whenever Narrow QSO mode is active. Wide mode always monitors the full passband.
    pub fn set_ohfd_guard_band_hz(&self, band_hz: Option<(f64, f64)>) {
        {
            let mut st = self.core.state.lock().unwrap();
            st.ohfd_guard_band = band_hz;
        }
        self.core.sync_busy_ohfd_guard();
    }

    /// Replace the active regional bandplan & regulatory profile live.
    pub fn set_profile(
        &self,
        profile: BandplanProfile,
        enforce_bandplan: Option<bool>,
    ) -> Result<(), String> {
        validate_profile(&profile).map_err(|e| e.to_string())?;
        let id_str = profile.id.clone();
        let name_str = profile.name.clone();
        let rev_str = profile.revision.clone();
        let (enf, id_sec) = {
            let mut st = self.core.state.lock().unwrap();
            // The profile decides where an unattended station may transmit (wide ACDS
            // subbands, beacon segments, whether live CAT is required). Swapping it on a
            // running --unattended daemon would let any API client lift those limits, so
            // only an identical profile (e.g. the GUI re-pushing the startup one) is accepted.
            if st.unattended && *st.profile != profile {
                st.regulatory_blocks += 1;
                drop(st);
                let msg = format!(
                    "Bandplan profile change to {id_str} refused in --unattended mode; restart ohf-modemd with --profile {id_str} instead."
                );
                self.core.trace(&format!("[REGULATORY] {msg}"));
                return Err(msg);
            }
            if st.id_interval_from_profile {
                st.id_tracker.max_interval_sec = profile_id_interval_sec(&profile);
            }
            st.profile = Arc::new(profile);
            if let Some(e) = enforce_bandplan {
                st.enforce_bandplan = e;
            }
            (st.enforce_bandplan, st.id_tracker.max_interval_sec)
        };
        self.core.trace(&format!(
            "[BANDPLAN] Active profile set to {} ({}, rev {}, enforce_bandplan={}, id_interval={:.0}s)",
            id_str, name_str, rev_str, enf, id_sec
        ));
        if let Some(logger) = &self.core.logger {
            let mut m = JsonMap::new();
            m.insert("profile_id".to_owned(), json!(id_str));
            m.insert("profile_name".to_owned(), json!(name_str));
            m.insert("profile_revision".to_owned(), json!(rev_str));
            m.insert("enforce_bandplan".to_owned(), json!(enf));
            logger.log_event("profile_changed", m);
        }
        self.core.emit_status();
        Ok(())
    }

    pub fn set_enforce_bandplan(&self, enabled: bool) {
        {
            let mut st = self.core.state.lock().unwrap();
            st.enforce_bandplan = enabled;
        }
        self.core.emit_status();
    }

    /// Current periodic station-ID interval in seconds (profile-derived or `--id-interval-sec`).
    pub fn id_interval_sec(&self) -> f64 {
        self.core.state.lock().unwrap().id_tracker.max_interval_sec
    }

    pub fn active_profile(&self) -> Arc<BandplanProfile> {
        self.core.state.lock().unwrap().profile.clone()
    }

    pub fn is_enforce_bandplan(&self) -> bool {
        self.core.state.lock().unwrap().enforce_bandplan
    }

    pub fn open_stream(
        &self,
        stream_id: u8,
        name: &str,
        compressible: bool,
        urgent: bool,
        resume_offset: u64,
    ) {
        let mut st = self.core.state.lock().unwrap();
        st.open_stream_locked(stream_id, name, compressible, urgent, resume_offset);
    }

    pub fn send_stream_data(
        &self,
        stream_id: u8,
        data: &[u8],
        fin: bool,
        urgent: Option<bool>,
        compressible: Option<bool>,
    ) -> Result<usize, EngineError> {
        let dial_hz = self.core.backend.get_dial_freq_hz();
        let has_live_cat = self.core.backend.has_live_cat_freq();
        let mut reg_trace: Option<String> = None;
        let res = {
            let mut st = self.core.state.lock().unwrap();
            let dec = evaluate_tx_policy_with_profile(
                &st.profile,
                st.enforce_bandplan,
                TxPolicyInput {
                    unattended: st.unattended,
                    narrow_locked: st.narrow_locked,
                    dial_hz,
                    has_live_cat,
                    gear: st.acm.current_gear().gear_id,
                    carrier_hz: USB_CARRIER_HZ as f64,
                    tx_kind: "data",
                    stream_id: Some(stream_id),
                    is_interrogation_reply: st.connect_originator == "remote",
                },
            );
            if !dec.allowed && stream_id == StreamId::Voice as u8 {
                st.regulatory_blocks += 1;
                reg_trace = Some(format!("[REGULATORY] {}", dec.reason));
                Err(EngineError::Regulatory(dec.reason))
            } else {
                if !st.streams.contains_key(&stream_id) {
                    st.open_stream_locked(
                        stream_id,
                        "",
                        compressible.unwrap_or(true),
                        urgent.unwrap_or(false),
                        0,
                    );
                } else {
                    let unacked = st.stream_tx_unacked_bytes_locked(stream_id);
                    let s = st.streams.get_mut(&stream_id).unwrap();
                    if s.tx_closed && s.tx_buf.is_empty() && unacked == 0 {
                        s.tx_offset = 0;
                        s.tx_acked_offset = 0;
                        s.tx_closed = false;
                        s.tx_epoch ^= 1;
                    }
                }
                let s = st.streams.get_mut(&stream_id).unwrap();
                if let Some(u) = urgent {
                    s.urgent = u;
                }
                if let Some(c) = compressible {
                    s.compressible = c;
                }
                s.tx_buf.extend_from_slice(data);
                if fin {
                    s.tx_closed = true;
                }
                Ok(s.tx_buf.len())
            }
        };
        if let Some(m) = reg_trace {
            self.core.trace(&m);
        }
        res
    }

    pub fn request_stream_resume(&self, stream_id: u8, rx_offset: u64) {
        let dial_hz = self.core.backend.cached_dial_freq_hz();
        let mut st = self.core.state.lock().unwrap();
        let Some(peer) = st.peer_addr.clone() else {
            return;
        };
        st.open_stream_locked(stream_id, "", true, false, 0).rx_offset = rx_offset;
        let seq = st.alloc_seq();
        let mut frame = L2Frame::new(FrameType::StreamResume, st.session_local_addr(), peer);
        frame.seq = seq;
        frame.stream_id = stream_id;
        frame.session_id = st.session_id;
        frame.meta = vec![cbor_kv("rx_offset", CborValue::Integer((rx_offset as i64).into()))];
        let ctrl_g = st.control_gear;
        let c_hz = st.session_carrier_hz;
        st.queue_control_tx_locked(frame, ctrl_g, c_hz, true, dial_hz);
    }

    /// Abort an in-progress outgoing (`side == "tx"`) or incoming (`side == "rx"`) stream transfer
    /// without dropping the active L2 connection.
    ///
    /// Wire format: `FrameType::StreamResume` (`0x05`) carrying
    /// `{"rx_offset": 0, "abort": true, "side": "tx"|"rx", "epoch": <next transfer epoch>}`.
    /// `epoch` is the stream epoch the *next* transfer will use, so the receiver accepts only
    /// that epoch and drops late data of the aborted one, however many aborts happened before.
    ///
    /// Older peers read this frame as a plain resume request (and would clear their own TX
    /// queue), so while connected the abort is refused unless the peer advertised
    /// [`CAP_STREAM_ABORT`].
    pub fn abort_stream(&self, stream_id: u8, side: &str) -> Result<bool, String> {
        let side_norm = side.trim().to_ascii_lowercase();
        if side_norm != "tx" && side_norm != "rx" {
            return Err(format!("'side' must be \"tx\" or \"rx\", got {side:?}"));
        }
        let dial_hz = self.core.backend.cached_dial_freq_hz();
        let (had_activity, trace_msg) = {
            let mut st = self.core.state.lock().unwrap();
            let connected_peer = if st.link_state == LinkState::Connected {
                st.peer_addr.clone()
            } else {
                None
            };
            if connected_peer.is_some()
                && !st.peer_capabilities.iter().any(|c| c == CAP_STREAM_ABORT)
            {
                return Err(
                    "The connected station runs an older version that cannot abort a file \
                     transfer; disconnect to stop it."
                        .to_owned(),
                );
            }
            let mut active = false;
            let next_epoch = if side_norm == "tx" {
                let s = st.get_or_create_stream_locked(stream_id);
                if !s.tx_buf.is_empty() || s.tx_closed || s.tx_offset > 0 || s.tx_acked_offset > 0 {
                    active = true;
                }
                s.tx_buf.clear();
                s.tx_offset = 0;
                s.tx_acked_offset = 0;
                s.tx_closed = false;
                if st.purge_stream_tx_locked(stream_id) {
                    active = true;
                }
                let s = st.get_or_create_stream_locked(stream_id);
                // Move to a fresh epoch only if the current one carried (or was about to carry)
                // a transfer. A repeat abort with nothing sent since re-sends the same epoch, so it
                // is a true duplicate of the first: if that first copy was lost, the peer still
                // sees an abort for the transfer it is receiving instead of a "next epoch" that
                // matches it.
                if active {
                    s.tx_epoch ^= 1;
                }
                s.tx_epoch & 1
            } else {
                let s = st.get_or_create_stream_locked(stream_id);
                if s.rx_offset > 0 || !s.rx_ooo.is_empty() || s.rx_fin_offset.is_some() {
                    active = true;
                }
                s.rx_offset = 0;
                s.rx_fin_offset = None;
                s.rx_ooo.clear();
                // Close the stream on the aborted epoch so late bursts of the aborted file (on
                // air before the peer saw the abort) are dropped instead of being spliced into
                // the next file; the peer restarts at `rx_epoch ^ 1`.
                s.rx_closed = true;
                s.rx_aborted = true;
                (s.rx_epoch & 1) ^ 1
            };

            if let Some(peer) = connected_peer {
                let seq = st.alloc_seq();
                let mut frame = L2Frame::new(FrameType::StreamResume, st.session_local_addr(), peer);
                frame.seq = seq;
                frame.stream_id = stream_id;
                frame.session_id = st.session_id;
                frame.meta = vec![
                    cbor_kv("rx_offset", CborValue::Integer(0.into())),
                    cbor_kv("abort", CborValue::Bool(true)),
                    cbor_kv("side", CborValue::Text(side_norm.clone())),
                    cbor_kv("epoch", CborValue::Integer(i64::from(next_epoch).into())),
                ];
                // A newer abort of the same stream side supersedes any unacknowledged older one.
                st.unacked_aborts.retain(|u| {
                    u.frame.stream_id != stream_id
                        || u.frame.meta_get("side").and_then(cbor_as_str) != Some(side_norm.as_str())
                });
                st.unacked_aborts.push(UnackedAbort {
                    seq,
                    frame: frame.clone(),
                    sent_at: None,
                    retries: 0,
                });
                let ctrl_g = st.control_gear;
                let c_hz = st.session_carrier_hz;
                st.queue_control_tx_locked(frame, ctrl_g, c_hz, true, dial_hz);
            }
            let dir_lbl = if side_norm == "tx" { "outgoing" } else { "incoming" };
            (
                active,
                format!("[L2] Aborted {dir_lbl} stream #{stream_id} ({})", port_name(stream_id)),
            )
        };
        self.core.trace(&trace_msg);
        let cb = self.core.callbacks.lock().unwrap().on_stream_abort.clone();
        if let Some(f) = cb {
            f(stream_id, side_norm, "local".to_owned());
        }
        self.core.emit_status();
        Ok(had_activity)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn send_datagram(
        &self,
        dst_callsign: &str,
        payload: &[u8],
        gear_id: Option<GearId>,
        stream_id: u8,
        seq: Option<u16>,
        rv: u8,
        ack_req: bool,
        carrier_hz: Option<f64>,
        backoff_ms: f64,
    ) -> Result<u16, EngineError> {
        let dial_hz = self.core.backend.get_dial_freq_hz();
        let cached_dial = self.core.backend.cached_dial_freq_hz();
        let has_live_cat = self.core.backend.has_live_cat_freq();
        let dst = CallsignAddress::parse(dst_callsign)?;
        let mut reg_trace: Option<String> = None;
        let out = {
            let mut st = self.core.state.lock().unwrap();
            let g = gear_id.unwrap_or(st.control_gear);
            let c_hz = match carrier_hz {
                Some(hz) if g.is_narrow() => hz,
                _ => USB_CARRIER_HZ as f64,
            };
            let dec = evaluate_tx_policy_with_profile(
                &st.profile,
                st.enforce_bandplan,
                TxPolicyInput {
                    unattended: st.unattended,
                    narrow_locked: st.narrow_locked,
                    dial_hz,
                    has_live_cat,
                    gear: g,
                    carrier_hz: c_hz,
                    tx_kind: "dgram",
                    stream_id: Some(stream_id),
                    is_interrogation_reply: false,
                },
            );
            if !dec.allowed && (stream_id == StreamId::Voice as u8 || st.narrow_locked) {
                st.regulatory_blocks += 1;
                reg_trace = Some(format!("[REGULATORY] {}", dec.reason));
                Err(EngineError::Regulatory(dec.reason))
            } else {
                let use_seq = seq.unwrap_or_else(|| st.alloc_seq());
                let use_rv = rv.min(3);
                let mut frame = L2Frame::new(FrameType::Dgram, st.local_addr.clone(), dst);
                frame.seq = use_seq;
                frame.stream_id = stream_id;
                frame.flags = FrameFlags {
                    eot_id: true,
                    ack_req,
                    rv: use_rv,
                    ..Default::default()
                }
                .to_u8();
                frame.payload = payload.to_vec();
                let ready_at = self.core.clock.now() + Duration::from_secs_f64(backoff_ms.max(0.0) / 1000.0);
                let id = st.alloc_item_id();
                let ctx_ignore = st.ignore_busy;
                let ctx_narrow = st.narrow_only;
                st.pending_dgrams_tx.push(PendingDatagram {
                    id,
                    frame,
                    gear_id: g,
                    rv: use_rv,
                    carrier_hz: c_hz,
                    ready_at,
                    held_since: None,
                    ctx_dial_hz: cached_dial,
                    ctx_ignore_busy: ctx_ignore,
                    ctx_narrow,
                });
                if ack_req {
                    st.recent_ack_req_dgrams.insert(use_seq, (self.core.clock.now(), g));
                }
                let kind = format!("DGRAM/{}", port_name(stream_id));
                let rec = st.record_tx_item_locked("queued", &kind, use_seq, g, payload.len(), "", 0.0, None);
                Ok((use_seq, rec, st.expire_setting()))
            }
        };
        if let Some(m) = reg_trace {
            self.core.trace(&m);
        }
        let (use_seq, rec, exp) = out?;
        self.core.log_tx_item(&rec, exp);
        Ok(use_seq)
    }

    pub fn cancel_pending_dgrams(&self) -> usize {
        let now = self.core.clock.now();
        let removed: Vec<DroppedItem> = {
            let mut st = self.core.state.lock().unwrap();
            st.pending_auto_relays.clear();
            st.pending_dgrams_tx
                .drain(..)
                .map(DroppedItem::Datagram)
                .collect()
        };
        let n = removed.len();
        for item in removed {
            self.core.drop_pending_item(item, "canceled", "canceled by operator", now);
        }
        n
    }

    /// Join a `#TALKGROUP` roundtable broadcast channel (normalized uppercase with leading `#`).
    pub fn join_talkgroup(&self, group: &str) -> Result<String, EngineError> {
        let norm = normalize_talkgroup(group)?;
        {
            let mut st = self.core.state.lock().unwrap();
            st.joined_talkgroups.insert(norm.clone());
        }
        self.core.trace(&format!("[ROUNDTABLE] Joined talkgroup {norm}"));
        self.core.emit_status();
        Ok(norm)
    }

    /// Leave a joined `#TALKGROUP` roundtable channel.
    pub fn leave_talkgroup(&self, group: &str) -> Result<String, EngineError> {
        let norm = normalize_talkgroup(group)?;
        {
            let mut st = self.core.state.lock().unwrap();
            st.joined_talkgroups.remove(&norm);
            st.pending_auto_relays
                .retain(|r| !r.msg.group.eq_ignore_ascii_case(&norm));
        }
        self.core.trace(&format!("[ROUNDTABLE] Left talkgroup {norm}"));
        self.core.emit_status();
        Ok(norm)
    }

    pub fn joined_talkgroups(&self) -> Vec<String> {
        self.core
            .state
            .lock()
            .unwrap()
            .joined_talkgroups
            .iter()
            .cloned()
            .collect()
    }

    /// Enable or disable attended-only 1-hop skip-zone roundtable auto-relay.
    /// Hard-refused in `--unattended` mode.
    pub fn set_relay_enabled(&self, enabled: bool) -> Result<bool, String> {
        {
            let mut st = self.core.state.lock().unwrap();
            if enabled && st.unattended {
                st.regulatory_blocks += 1;
                return Err(
                    "1-hop skip-zone relay is attended-only and cannot be enabled in --unattended mode."
                        .to_owned(),
                );
            }
            st.relay_enabled = enabled;
            if !enabled {
                st.pending_auto_relays.clear();
            }
        }
        self.core.trace(&format!(
            "[ROUNDTABLE] Attended 1-hop skip-zone auto-relay {}",
            if enabled { "ENABLED" } else { "DISABLED" }
        ));
        self.core.emit_status();
        Ok(enabled)
    }

    /// Manually relay the most recently heard direct `#TALKGROUP` message (1 hop, attended-only).
    pub fn relay_last_talkgroup(&self, group_filter: Option<&str>) -> Result<u16, String> {
        let filter_norm = match group_filter {
            Some(g) if !g.trim().is_empty() => Some(normalize_talkgroup(g).map_err(|e| e.to_string())?),
            _ => None,
        };
        let msg = {
            let mut st = self.core.state.lock().unwrap();
            if st.unattended {
                st.regulatory_blocks += 1;
                return Err(
                    "Manual 1-hop relay is attended-only and blocked in --unattended mode."
                        .to_owned(),
                );
            }
            let Some(m) = st.last_relayable_msg.clone() else {
                return Err("No recent direct #TALKGROUP message available to relay.".to_owned());
            };
            if let Some(ref want) = filter_norm {
                if !m.group.eq_ignore_ascii_case(want) {
                    return Err(format!(
                        "Most recent relayable message was on {}, not {want}.",
                        m.group
                    ));
                }
            }
            m
        };
        let env = RelayEnvelope {
            orig: msg.orig.clone(),
            seq: msg.seq,
            hop: 1,
            stream_id: msg.stream_id,
            payload: msg.payload.clone(),
        };
        let wire_body = pack_relay_envelope(&env).map_err(|e| e.to_string())?;
        let seq = self
            .send_datagram(
                &msg.group,
                &wire_body,
                Some(msg.gear_id),
                StreamId::Relay as u8,
                None,
                0,
                false,
                Some(msg.carrier_hz),
                0.0,
            )
            .map_err(|e| e.to_string())?;
        {
            let mut st = self.core.state.lock().unwrap();
            st.relay_tx_count += 1;
            st.pending_auto_relays.retain(|r| {
                !(r.msg.orig == msg.orig && r.msg.seq == msg.seq && r.msg.group == msg.group)
            });
        }
        self.core.trace(&format!(
            "[RELAY] Queued manual 1-hop relay of {} (seq={}) to {}",
            msg.orig, msg.seq, msg.group
        ));
        self.core.emit_status();
        Ok(seq)
    }

    /// Segment and queue a FLAMP-style multicast bulletin (`StreamId::Bulletin = 13`) to `dst`
    /// (`#TALKGROUP`, `QST`, `ALL`, or `CQ`). Returns `(bid, total_blocks)`.
    /// Hard-refused in `--unattended` mode (attended-only; passive bulletin RX remains enabled).
    pub fn send_bulletin(
        &self,
        dst: &str,
        title: &str,
        payload: &[u8],
        gear: Option<GearId>,
        carrier_hz: Option<f64>,
        compress: bool,
    ) -> Result<(u16, u16), String> {
        let dst_addr = CallsignAddress::parse(dst).map_err(|e| e.to_string())?;
        let dst_fmt = dst_addr.format_call();
        let now = self.core.clock.now();
        let (orig_call, eff_gear, block_size) = {
            let mut st = self.core.state.lock().unwrap();
            if st.unattended {
                st.regulatory_blocks += 1;
                return Err(
                    "Multicast bulletin origination is attended-only and blocked in --unattended mode."
                        .to_owned(),
                );
            }
            let g = gear.unwrap_or(st.control_gear);
            let bsz = if g.is_narrow() || st.narrow_only || st.narrow_locked {
                DEFAULT_BULLETIN_BLOCK_NARROW
            } else {
                DEFAULT_BULLETIN_BLOCK_WIDE
            };
            (st.local_addr.format_call(), g, bsz)
        };
        let tx_b = TxBulletin::prepare(&orig_call, &dst_fmt, title, payload, block_size, compress, now)?;
        let bid = tx_b.bid;
        let total_blocks = tx_b.total_blocks;
        let total_bytes = tx_b.total_bytes;
        let hdr_bytes = tx_b.pack_header().map_err(|e| e.to_string())?;
        let mut blk_frames = Vec::with_capacity(total_blocks as usize);
        for idx in 0..total_blocks {
            let b = tx_b
                .pack_block(idx)
                .ok_or_else(|| "missing prepared block".to_owned())?
                .map_err(|e| e.to_string())?;
            blk_frames.push(b);
        }

        // Queue header first, then all data blocks (all validated by regulatory policy inside send_datagram)
        self.send_datagram(
            &dst_fmt,
            &hdr_bytes,
            Some(eff_gear),
            StreamId::Bulletin as u8,
            None,
            0,
            false,
            carrier_hz,
            0.0,
        )
        .map_err(|e| e.to_string())?;
        for blk in blk_frames {
            self.send_datagram(
                &dst_fmt,
                &blk,
                Some(eff_gear),
                StreamId::Bulletin as u8,
                None,
                0,
                false,
                carrier_hz,
                0.0,
            )
            .map_err(|e| e.to_string())?;
        }

        let tx_ev = BulletinEvent {
            phase: "tx_started".into(),
            bid,
            orig: orig_call,
            dst: dst_fmt.clone(),
            title: tx_b.title.clone(),
            total_blocks,
            received_blocks: total_blocks,
            missing_blocks: Vec::new(),
            want_header: false,
            total_bytes,
            sha256_hex: None,
            sha_ok: None,
            data_b64: None,
            requester: None,
            snr_db: None,
            error: None,
        };
        self.core.state.lock().unwrap().bulletins.register_tx(tx_b);
        if let Some(cb) = self.core.callbacks.lock().unwrap().on_bulletin_rx.clone() {
            cb(tx_ev);
        }
        self.core.trace(&format!(
            "[BULLETIN] Queued bid={bid} to {dst_fmt} ({total_bytes} B in {total_blocks} blocks @ {})",
            eff_gear.as_str()
        ));
        self.core.emit_status();
        Ok((bid, total_blocks))
    }

    /// Transmit a compact FLAMP-style missing-block fill request (`op="req"`) for an incomplete inbound bulletin.
    /// Hard-refused in `--unattended` mode.
    pub fn request_bulletin_fills(
        &self,
        orig: &str,
        bid: u16,
        dst: &str,
        gear: Option<GearId>,
        carrier_hz: Option<f64>,
    ) -> Result<u16, String> {
        let req_bytes = {
            let mut st = self.core.state.lock().unwrap();
            if st.unattended {
                st.regulatory_blocks += 1;
                return Err(
                    "Bulletin fill requests are attended-only and blocked in --unattended mode."
                        .to_owned(),
                );
            }
            st.bulletins.build_fill_request(orig, bid)?
        };
        let seq = self
            .send_datagram(
                dst,
                &req_bytes,
                gear,
                StreamId::Bulletin as u8,
                None,
                0,
                false,
                carrier_hz,
                0.0,
            )
            .map_err(|e| e.to_string())?;
        self.core.trace(&format!(
            "[BULLETIN] Queued fill request for {orig} bid={bid} -> {dst}"
        ));
        self.core.emit_status();
        Ok(seq)
    }

    /// Rebroadcast missing blocks (and optionally header) for a local/completed bulletin.
    /// `orig` names the bulletin's author; `None` works only when one held bulletin has `bid`.
    /// Hard-refused in `--unattended` mode.
    #[allow(clippy::too_many_arguments)]
    pub fn send_bulletin_fills(
        &self,
        bid: u16,
        orig: Option<&str>,
        dst_override: Option<&str>,
        explicit_blocks: &[u16],
        include_header: bool,
        gear: Option<GearId>,
        carrier_hz: Option<f64>,
    ) -> Result<usize, String> {
        let clean_dst_override = dst_override.map(str::trim).filter(|s| !s.is_empty());
        if let Some(d) = clean_dst_override {
            CallsignAddress::parse(d)
                .map_err(|e| format!("Invalid bulletin fill destination {d:?}: {e}"))?;
        }
        let (default_dst, frames) = {
            let mut st = self.core.state.lock().unwrap();
            if st.unattended {
                st.regulatory_blocks += 1;
                return Err(
                    "Bulletin fill rebroadcast is attended-only and blocked in --unattended mode."
                        .to_owned(),
                );
            }
            if st.narrow_locked && gear.is_some_and(|g| !g.is_narrow()) {
                st.regulatory_blocks += 1;
                return Err(
                    "Wide gear refused for bulletin fills: --narrow-only ceiling is locked (<= 500 Hz)."
                        .to_owned(),
                );
            }
            st.bulletins
                .collect_fills(orig, bid, explicit_blocks, include_header)?
        };
        let target_dst = clean_dst_override.unwrap_or(&default_dst);
        let count = frames.len();
        for f in frames {
            self.send_datagram(
                target_dst,
                &f,
                gear,
                StreamId::Bulletin as u8,
                None,
                0,
                false,
                carrier_hz,
                0.0,
            )
            .map_err(|e| e.to_string())?;
        }
        self.core.trace(&format!(
            "[BULLETIN] Queued {count} fill frame(s) for bid={bid} -> {target_dst}"
        ));
        self.core.emit_status();
        Ok(count)
    }

    pub fn cancel_pending_tx(&self, seq: Option<u16>, kind: Option<&str>) -> usize {
        let now = self.core.clock.now();
        let norm_kind = kind.map(|k| k.trim().to_ascii_uppercase());
        let mut removed = Vec::new();
        {
            let mut st = self.core.state.lock().unwrap();
            if let Some(target) = seq {
                if norm_kind.as_deref().is_none_or(|k| k.starts_with("DGRAM")) {
                    let mut keep = Vec::new();
                    for d in st.pending_dgrams_tx.drain(..) {
                        let d_kind = format!("DGRAM/{}", port_name(d.frame.stream_id)).to_ascii_uppercase();
                        let kind_ok = norm_kind
                            .as_deref()
                            .is_none_or(|k| k == "DGRAM" || k == d_kind);
                        if d.frame.seq == target && kind_ok && removed.is_empty() {
                            removed.push(DroppedItem::Datagram(d));
                        } else {
                            keep.push(d);
                        }
                    }
                    st.pending_dgrams_tx = keep;
                }
                if (norm_kind.is_none() && removed.is_empty())
                    || norm_kind.as_deref() == Some("BEACON")
                {
                    let mut keep = Vec::new();
                    for b in st.pending_beacons_tx.drain(..) {
                        if b.seq_num == target && removed.is_empty() {
                            removed.push(DroppedItem::Beacon(b));
                        } else {
                            keep.push(b);
                        }
                    }
                    st.pending_beacons_tx = keep;
                }
                if (norm_kind.is_none() && removed.is_empty())
                    || norm_kind
                        .as_deref()
                        .is_some_and(|k| k != "BEACON" && !k.starts_with("DGRAM"))
                {
                    let mut keep = Vec::new();
                    for c in st.pending_control_tx.drain(..) {
                        let c_kind = control_kind(&c.frame).to_ascii_uppercase();
                        let kind_ok = norm_kind.as_deref().is_none_or(|k| k == c_kind);
                        if c.frame.seq == target && kind_ok && removed.is_empty() {
                            removed.push(DroppedItem::Control(c));
                        } else {
                            keep.push(c);
                        }
                    }
                    st.pending_control_tx = keep;
                }
            } else {
                removed.extend(st.pending_dgrams_tx.drain(..).map(DroppedItem::Datagram));
                removed.extend(st.pending_beacons_tx.drain(..).map(DroppedItem::Beacon));
                removed.extend(st.pending_control_tx.drain(..).map(DroppedItem::Control));
            }
        }
        let n = removed.len();
        for item in removed {
            self.core.drop_pending_item(item, "canceled", "canceled by operator", now);
        }
        if n > 0 {
            self.core.emit_status();
        }
        n
    }

    pub fn clear_tx_queue(&self, reason: &str) -> usize {
        self.core.clear_tx_queue_reason(reason)
    }

    pub fn set_monitor_dgrams(&self, enabled: bool) {
        let changed = {
            let mut st = self.core.state.lock().unwrap();
            let ch = st.monitor_dgrams != enabled;
            st.monitor_dgrams = enabled;
            ch
        };
        if changed {
            self.core.emit_status();
        }
    }

    /// Reconfigure active 500 Hz narrowband monitor slots live without restarting the daemon or
    /// resetting the adaptive channel-busy noise floor.
    pub fn set_narrow_slots_hz(&self, slots_hz: &[f64]) -> Result<Vec<f32>, String> {
        // A session on an off-center slot (e.g. S1 600 Hz) is only heard by that slot's detector:
        // never remove it mid-session, or the link goes deaf until it times out.
        {
            let st = self.core.state.lock().unwrap();
            let carrier = st.session_carrier_hz;
            if st.link_state != LinkState::Idle
                && (carrier - USB_CARRIER_HZ as f64).abs() > 50.0
                && !slots_hz.iter().any(|&f| (f - carrier).abs() <= 50.0)
            {
                return Err(format!(
                    "Cannot remove the {carrier:.0} Hz slot while a session is using it; \
                     change 4-Slot 500 Hz RX after the QSO ends"
                ));
            }
        }
        let Some(applied) = self.backend().set_narrow_slots_hz(slots_hz) else {
            return Err(
                "Live multi-slot 500 Hz RX switching is not supported by this backend".to_owned(),
            );
        };
        if applied.is_empty() {
            self.core
                .trace("[RX] Multi-slot 500 Hz RX disabled (single-carrier 1500 Hz mode).");
        } else {
            let list: Vec<String> = applied.iter().map(|f| format!("{f:.0} Hz")).collect();
            self.core.trace(&format!(
                "[RX] Multi-slot 500 Hz RX active: {}",
                list.join(", ")
            ));
        }
        self.core.emit_status();
        Ok(applied)
    }

    pub fn set_ignore_busy(&self, enabled: bool) -> bool {
        let (ok, changed) = {
            let mut st = self.core.state.lock().unwrap();
            if enabled && st.unattended {
                (false, false)
            } else {
                let ch = st.ignore_busy != enabled;
                st.ignore_busy = enabled;
                (true, ch)
            }
        };
        if !ok {
            self.core
                .trace("[BUSY] Override refused: not available in --unattended mode.");
            return false;
        }
        self.core.trace(&format!(
            "[BUSY] Operator override {}{}",
            if enabled {
                "ON: listen before transmitting!"
            } else {
                "OFF"
            },
            if changed { "" } else { " (already set)" }
        ));
        if changed {
            if let Some(logger) = &self.core.logger {
                let mut m = JsonMap::new();
                m.insert("enabled".to_owned(), json!(enabled));
                logger.log_event("busy_override", m);
            }
            self.core.emit_status();
        }
        true
    }

    pub fn set_tx_hold(&self, enabled: bool) -> bool {
        let changed = {
            let mut st = self.core.state.lock().unwrap();
            let ch = st.tx_hold != enabled;
            st.tx_hold = enabled;
            self.core.backend.set_tx_inhibit(enabled);
            ch
        };
        if changed {
            self.core.trace(&format!(
                "[TX QUEUE] TX Hold {}",
                if enabled {
                    "ON: nothing will key; queued items stay pending"
                } else {
                    "OFF"
                }
            ));
            if let Some(logger) = &self.core.logger {
                let mut m = JsonMap::new();
                m.insert("enabled".to_owned(), json!(enabled));
                logger.log_event("tx_hold", m);
            }
            if enabled && self.core.backend.is_tx_active() {
                self.core.backend.abort_tx();
                self.core
                    .trace("[TX QUEUE] TX Hold aborted the burst in progress and dropped PTT");
            }
        }
        enabled
    }

    pub fn is_calibrating_tx(&self) -> bool {
        self.core.state.lock().unwrap().calibrating_tx
    }

    pub fn set_dial_freq_hz(&self, freq_hz: f64) -> (bool, String, Option<f64>) {
        if self.is_calibrating_tx() || self.core.backend.is_tx_active() {
            return (
                false,
                "Cannot QSY while transmitting or calibrating TX".to_owned(),
                self.core.backend.get_dial_freq_hz(),
            );
        }
        let (ok, detail) = self.core.backend.set_dial_freq_hz(freq_hz);
        let actual = self.core.backend.get_dial_freq_hz();
        if ok {
            self.core.check_busy_context();
            self.core.service_tx_queue(self.core.clock.now(), false);
            let shown = actual.unwrap_or(freq_hz);
            self.core
                .trace(&format!("[QSY] Tuned to {:.4} MHz ({detail})", shown / 1e6));
            if let Some(logger) = &self.core.logger {
                let mut m = JsonMap::new();
                m.insert("freq_hz".to_owned(), json!(round1(shown)));
                m.insert("source".to_owned(), json!(detail));
                logger.log_event("qsy", m);
            }
            return (true, detail, actual);
        }
        self.core.trace(&format!(
            "[QSY] Refused/failed ({:.4} MHz): {detail}",
            freq_hz / 1e6
        ));
        (false, detail, actual)
    }

    /// Return the current coordinated CAT QSY auto-accept configuration.
    pub fn qsy_config(&self) -> QsyConfig {
        self.core.state.lock().unwrap().qsy_config.clone()
    }

    /// Update coordinated CAT QSY policy (`auto_accept_same_band` and `auto_bands` antenna whitelist).
    pub fn set_qsy_config(
        &self,
        auto_accept_same_band: Option<bool>,
        auto_bands: Option<Vec<String>>,
    ) -> Result<QsyConfig, String> {
        let norm_bands = match auto_bands {
            Some(list) => Some(normalize_auto_bands(&list)?),
            None => None,
        };
        let cfg = {
            let mut st = self.core.state.lock().unwrap();
            let same_changes = auto_accept_same_band
                .is_some_and(|a| a != st.qsy_config.auto_accept_same_band);
            let bands_changes = norm_bands
                .as_ref()
                .is_some_and(|b| b != &st.qsy_config.auto_bands);
            if st.unattended && (same_changes || bands_changes) {
                st.regulatory_blocks += 1;
                return Err(
                    "Changing coordinated QSY auto-accept policy is blocked in --unattended mode."
                        .to_owned(),
                );
            }
            if let Some(a) = auto_accept_same_band {
                st.qsy_config.auto_accept_same_band = a;
            }
            if let Some(b) = norm_bands {
                st.qsy_config.auto_bands = b;
            }
            st.qsy_config.clone()
        };
        self.core.trace(&format!(
            "[QSY] Policy updated: auto_same_band={}, auto_bands={:?}",
            cfg.auto_accept_same_band, cfg.auto_bands
        ));
        self.core.emit_status();
        Ok(cfg)
    }

    /// Initiate a fail-safe coordinated CAT QSY (`QSY_REQ` / `QSY_ACK`) on the active 1-to-1 session.
    ///
    /// Requires live CAT control, an active `CONNECTED` session, and a legally authorized target
    /// frequency under the active regional bandplan profile. Cross-band targets outside
    /// `auto_bands` (and frequencies carrying a voluntary bandplan advisory) require `confirmed = true`.
    pub fn propose_qsy(
        &self,
        target_freq_hz: f64,
        fallback_sec: Option<u16>,
        narrow: Option<bool>,
        reason: Option<&str>,
        confirmed: bool,
    ) -> Result<u16, String> {
        self.propose_qsy_detailed(target_freq_hz, fallback_sec, narrow, reason, confirmed)
            .map_err(|e| e.message)
    }

    /// Like [`Self::propose_qsy`], but the error says whether resending with
    /// `confirmed = true` would get past it (cross-band without `auto_bands`, or a voluntary
    /// bandplan advisory), so a frontend can offer a confirm dialog instead of a dead end.
    pub fn propose_qsy_detailed(
        &self,
        target_freq_hz: f64,
        fallback_sec: Option<u16>,
        narrow: Option<bool>,
        reason: Option<&str>,
        confirmed: bool,
    ) -> Result<u16, QsyProposeError> {
        let mut needs_confirm = false;
        self.propose_qsy_inner(
            target_freq_hz,
            fallback_sec,
            narrow,
            reason,
            confirmed,
            &mut needs_confirm,
        )
        .map_err(|message| QsyProposeError {
            message,
            needs_confirm,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn propose_qsy_inner(
        &self,
        target_freq_hz: f64,
        fallback_sec: Option<u16>,
        narrow: Option<bool>,
        reason: Option<&str>,
        confirmed: bool,
        needs_confirm: &mut bool,
    ) -> Result<u16, String> {
        if self.is_calibrating_tx() || self.core.backend.is_tx_active() {
            return Err("Cannot propose QSY while transmitting or calibrating TX.".to_owned());
        }
        let valid_band_range = (1_800_000.0..=54_000_000.0).contains(&target_freq_hz)
            || (70_000_000.0..=71_000_000.0).contains(&target_freq_hz);
        if !target_freq_hz.is_finite() || !valid_band_range {
            return Err(format!(
                "Target QSY frequency {:.4} MHz is outside HF/6m/4m (1.8-54.0 / 70.0-71.0 MHz).",
                target_freq_hz / 1e6
            ));
        }
        let has_live_cat = self.core.backend.has_live_cat_freq();
        let old_freq_hz = self.core.backend.get_dial_freq_hz();
        if !has_live_cat || old_freq_hz.is_none() {
            return Err(
                "Coordinated CAT QSY requires live CAT frequency control (FLRIG / rigctld / CI-V / Kenwood)."
                    .to_owned(),
            );
        }
        let old_hz = old_freq_hz.unwrap();
        let target_hz = target_freq_hz.round();
        if (target_hz - old_hz).abs() < 500.0 {
            return Err(format!(
                "Target {:.4} MHz is within 500 Hz of current dial {:.4} MHz.",
                target_hz / 1e6,
                old_hz / 1e6
            ));
        }

        let fb_sec = fallback_sec
            .unwrap_or(QSY_DEFAULT_FALLBACK_SEC)
            .clamp(QSY_MIN_FALLBACK_SEC, QSY_MAX_FALLBACK_SEC);
        let reason_str: String = reason
            .unwrap_or("")
            .trim()
            .chars()
            .take(crate::qsy::MAX_QSY_REASON_CHARS)
            .collect();
        let now = self.core.clock.now();

        let (qid, ev) = {
            let mut st = self.core.state.lock().unwrap();
            if st.link_state != LinkState::Connected || st.session_id == 0 {
                return Err("Coordinated QSY requires an active CONNECTED session.".to_owned());
            }
            let Some(peer) = st.peer_addr.clone() else {
                return Err("Coordinated QSY requires an active connected peer.".to_owned());
            };
            if !st.qsy_state.is_idle() {
                return Err(format!(
                    "Coordinated QSY already in progress ({}).",
                    st.qsy_state.label()
                ));
            }
            if st.qsy_guard.is_some() {
                return Err(
                    "Waiting for peer to confirm previous QSY commit — try again in a moment."
                        .to_owned(),
                );
            }
            let old_narrow = st.narrow_only;
            let target_narrow = narrow.unwrap_or(st.narrow_only || st.narrow_locked);
            if st.narrow_locked && !target_narrow {
                st.regulatory_blocks += 1;
                return Err(
                    "Wide QSY refused: --narrow-only ceiling is locked (<= 500 Hz).".to_owned(),
                );
            }
            let probe_gear = if target_narrow { GearId::N1 } else { GearId::G1 };
            let probe_carrier_hz = if target_narrow {
                st.session_carrier_hz
            } else {
                USB_CARRIER_HZ as f64
            };
            let dec = evaluate_tx_policy_with_profile(
                &st.profile,
                st.enforce_bandplan,
                TxPolicyInput {
                    unattended: st.unattended,
                    narrow_locked: st.narrow_locked,
                    dial_hz: Some(target_hz),
                    has_live_cat: true,
                    gear: probe_gear,
                    carrier_hz: probe_carrier_hz,
                    tx_kind: "data",
                    stream_id: Some(StreamId::Chat as u8),
                    is_interrogation_reply: st.connect_originator == "remote",
                },
            );
            if !dec.allowed {
                st.regulatory_blocks += 1;
                return Err(format!(
                    "Target {:.4} MHz blocked by {}: {}",
                    target_hz / 1e6,
                    st.profile.name,
                    dec.reason
                ));
            }
            let advisory = evaluate_bandplan_advisory(
                &st.profile,
                Some(target_hz),
                probe_carrier_hz,
                target_narrow,
            )
            .map(|a| a.message);
            let old_band = freq_to_band_name(old_hz);
            let new_band = freq_to_band_name(target_hz);
            let is_cross_band = old_band != new_band || old_band.is_none();

            if st.unattended && is_cross_band && !st.qsy_config.band_is_whitelisted(new_band) {
                st.regulatory_blocks += 1;
                return Err(format!(
                    "Cross-band QSY ({} -> {}) is blocked in --unattended mode unless '{}' is in auto_bands.",
                    old_band.unwrap_or("?"),
                    new_band.unwrap_or("?"),
                    new_band.unwrap_or("band")
                ));
            }
            if is_cross_band && !st.qsy_config.band_is_whitelisted(new_band) && !confirmed {
                *needs_confirm = true;
                return Err(format!(
                    "Cross-band QSY ({} -> {}) requires explicit confirmation (antenna/ATU check) or adding '{}' to auto_bands.",
                    old_band.unwrap_or("?"),
                    new_band.unwrap_or("?"),
                    new_band.unwrap_or("band")
                ));
            }
            if let Some(ref adv) = advisory {
                if !confirmed {
                    *needs_confirm = true;
                    return Err(format!(
                        "Bandplan advisory at {:.4} MHz: {adv} — confirm explicitly or select 500 Hz Narrow.",
                        target_hz / 1e6
                    ));
                }
            }

            let qid = st.alloc_qsy_qid();
            let req_payload = QsyReqPayload {
                qid,
                freq_hz: target_hz as u64,
                fallback_sec: fb_sec,
                narrow: target_narrow,
                reason: reason_str.clone(),
            };
            let seq = st.alloc_seq();
            let mut frame = L2Frame::new(FrameType::QsyReq, st.session_local_addr(), peer.clone());
            frame.seq = seq;
            frame.session_id = st.session_id;
            frame.meta = pack_qsy_req_meta(&req_payload);
            let ctrl_g = st.control_gear;
            let c_hz = st.session_carrier_hz;
            st.queue_control_tx_with_reply_locked(frame, ctrl_g, c_hz, true, false, Some(old_hz));

            let (retry_sec, timeout_sec) = qsy_proposal_timing(ctrl_g);
            st.qsy_state = QsyState::Proposing {
                qid,
                peer: peer.format_call(),
                old_freq_hz: old_hz,
                target_freq_hz: target_hz,
                old_narrow,
                target_narrow,
                is_cross_band,
                fallback_sec: fb_sec,
                reason: reason_str.clone(),
                advisory: advisory.clone(),
                next_retry_at: now + Duration::from_secs_f64(retry_sec),
                retries_sent: 0,
                deadline: now + Duration::from_secs_f64(timeout_sec),
            };
            let ev = QsyPhaseEvent::new(
                "proposed",
                qid,
                peer.format_call(),
                old_hz,
                target_hz,
                target_narrow,
                fb_sec,
                false,
                advisory,
                if reason_str.is_empty() {
                    None
                } else {
                    Some(reason_str)
                },
            );
            (qid, ev)
        };

        self.core.trace(&format!(
            "[QSY] Proposed coordinated QSY qid={qid}: {:.4} -> {:.4} MHz (fallback {}s)",
            old_hz / 1e6,
            target_hz / 1e6,
            fb_sec
        ));
        self.core.emit_qsy(ev);
        self.core.emit_status();
        Ok(qid)
    }

    /// Accept or decline an incoming coordinated QSY request awaiting operator confirmation.
    pub fn respond_qsy(&self, accept: bool, qid_filter: Option<u16>) -> Result<(), String> {
        let has_live_cat = self.core.backend.has_live_cat_freq();
        let ev = {
            let mut st = self.core.state.lock().unwrap();
            let QsyState::AwaitingApproval {
                qid,
                peer,
                old_freq_hz,
                target_freq_hz,
                old_narrow,
                target_narrow,
                is_cross_band,
                fallback_sec,
                reason,
                advisory,
                ..
            } = st.qsy_state.clone()
            else {
                return Err("No incoming QSY request is awaiting approval.".to_owned());
            };
            if qid_filter.is_some_and(|q| q != qid) {
                return Err(format!("QSY qid mismatch (active qid={qid})."));
            }
            let Some(peer_addr) = st.peer_addr.clone() else {
                st.qsy_state = QsyState::Idle;
                return Err("Session is no longer connected.".to_owned());
            };

            if !accept {
                let seq = st.alloc_seq();
                let mut frame = L2Frame::new(FrameType::QsyAck, st.session_local_addr(), peer_addr);
                frame.seq = seq;
                frame.session_id = st.session_id;
                frame.meta = pack_qsy_ack_meta(&QsyAckPayload {
                    qid,
                    ok: false,
                    stage: QsyAckStage::Reject,
                    freq_hz: target_freq_hz as u64,
                    reason: "operator_declined".into(),
                });
                let ctrl_g = st.control_gear;
                let c_hz = st.session_carrier_hz;
                st.queue_control_tx_with_reply_locked(
                    frame,
                    ctrl_g,
                    c_hz,
                    true,
                    false,
                    Some(old_freq_hz),
                );
                st.qsy_state = QsyState::Idle;
                QsyPhaseEvent::new(
                    "rejected",
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    target_narrow,
                    fallback_sec,
                    false,
                    advisory,
                    Some("operator_declined".into()),
                )
            } else {
                if !has_live_cat {
                    return Err("Live CAT control is unavailable — cannot accept QSY.".to_owned());
                }
                let probe_gear = if target_narrow { GearId::N1 } else { GearId::G1 };
                let probe_carrier_hz = if target_narrow {
                    st.session_carrier_hz
                } else {
                    USB_CARRIER_HZ as f64
                };
                let dec = evaluate_tx_policy_with_profile(
                    &st.profile,
                    st.enforce_bandplan,
                    TxPolicyInput {
                        unattended: st.unattended,
                        narrow_locked: st.narrow_locked,
                        dial_hz: Some(target_freq_hz),
                        has_live_cat: true,
                        gear: probe_gear,
                        carrier_hz: probe_carrier_hz,
                        tx_kind: "data",
                        stream_id: Some(StreamId::Chat as u8),
                        is_interrogation_reply: st.connect_originator == "remote",
                    },
                );
                if !dec.allowed {
                    st.regulatory_blocks += 1;
                    return Err(format!(
                        "Cannot accept QSY to {:.4} MHz: {}",
                        target_freq_hz / 1e6,
                        dec.reason
                    ));
                }

                let seq = st.alloc_seq();
                let mut frame = L2Frame::new(FrameType::QsyAck, st.session_local_addr(), peer_addr);
                frame.seq = seq;
                frame.session_id = st.session_id;
                frame.meta = pack_qsy_ack_meta(&QsyAckPayload {
                    qid,
                    ok: true,
                    stage: QsyAckStage::Accept,
                    freq_hz: target_freq_hz as u64,
                    reason: String::new(),
                });
                let ctrl_g = st.control_gear;
                let c_hz = st.session_carrier_hz;
                let accept_ctrl_id = st.queue_control_tx_with_reply_locked(
                    frame,
                    ctrl_g,
                    c_hz,
                    true,
                    false,
                    Some(old_freq_hz),
                );
                st.qsy_state = QsyState::TuningAfterAccept {
                    qid,
                    peer: peer.clone(),
                    old_freq_hz,
                    target_freq_hz,
                    old_narrow,
                    target_narrow,
                    is_cross_band,
                    fallback_sec,
                    reason: reason.clone(),
                    advisory: advisory.clone(),
                    accept_ctrl_id,
                    deadline: self.core.clock.now()
                        + Duration::from_secs_f64(QSY_ACCEPT_TX_TIMEOUT_SEC),
                };
                QsyPhaseEvent::new(
                    "accepted",
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    target_narrow,
                    fallback_sec,
                    false,
                    advisory,
                    if reason.is_empty() { None } else { Some(reason) },
                )
            }
        };

        self.core.trace(&format!(
            "[QSY] Operator {} incoming QSY qid={} ({:.4} -> {:.4} MHz)",
            if accept { "ACCEPTED" } else { "DECLINED" },
            ev.qid,
            ev.from_hz / 1e6,
            ev.to_hz / 1e6
        ));
        self.core.emit_qsy(ev);
        self.core.emit_status();
        Ok(())
    }

    /// Cancel an active coordinated QSY (rolling back CAT immediately if currently probing).
    pub fn cancel_qsy(&self) -> Result<(), String> {
        enum CancelAction {
            Idle,
            DeclineApproval,
            RollbackProbing,
            Cancelled(QsyPhaseEvent, u16),
        }
        let action = {
            let mut st = self.core.state.lock().unwrap();
            match st.qsy_state.clone() {
                QsyState::Idle => CancelAction::Idle,
                QsyState::AwaitingApproval { .. } => CancelAction::DeclineApproval,
                QsyState::Probing { .. } => CancelAction::RollbackProbing,
                QsyState::Proposing {
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    target_narrow,
                    fallback_sec,
                    advisory,
                    ..
                }
                | QsyState::TuningAfterAccept {
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    target_narrow,
                    fallback_sec,
                    advisory,
                    ..
                } => {
                    st.pending_control_tx.retain(|c| {
                        !matches!(c.frame.ftype, FrameType::QsyReq | FrameType::QsyAck)
                    });
                    st.qsy_state = QsyState::Idle;
                    // Tell the peer, so it drops its approval prompt / never retunes alone.
                    st.queue_qsy_ack_locked(
                        qid,
                        QsyAckStage::Reject,
                        false,
                        target_freq_hz as u64,
                        "cancelled",
                        true,
                        Some(old_freq_hz),
                    );
                    let ev = QsyPhaseEvent::new(
                        "cancelled",
                        qid,
                        peer,
                        old_freq_hz,
                        target_freq_hz,
                        target_narrow,
                        fallback_sec,
                        false,
                        advisory,
                        Some("operator_cancelled".into()),
                    );
                    CancelAction::Cancelled(ev, qid)
                }
            }
        };
        match action {
            CancelAction::Idle => Err("No coordinated QSY is in progress.".to_owned()),
            CancelAction::DeclineApproval => self.respond_qsy(false, None),
            CancelAction::RollbackProbing => {
                self.core
                    .rollback_qsy_to_old_freq(self.core.clock.now(), "operator_cancelled");
                Ok(())
            }
            CancelAction::Cancelled(ev, qid) => {
                self.core
                    .trace(&format!("[QSY] Cancelled coordinated QSY qid={qid}"));
                self.core.emit_qsy(ev);
                self.core.emit_status();
                Ok(())
            }
        }
    }

    pub fn set_tx_gain(&self, gain: f64) -> f64 {
        let applied = self.core.backend.set_tx_gain(gain);
        self.core
            .trace(&format!("[TX] Digital TX gain set to {applied:.2}"));
        self.core.emit_status();
        applied
    }

    pub fn start_calibrate_tx(
        &self,
        mode: &str,
        duration_sec: Option<f64>,
        gain: Option<f64>,
    ) -> Result<JsonValue, String> {
        let m = if mode.trim().is_empty() {
            "burst_g4".to_owned()
        } else {
            mode.trim().to_ascii_lowercase()
        };
        if m != "burst_g4" && m != "tone" {
            return Err(format!("Unsupported CALIBRATE_TX mode: {mode:?}"));
        }
        let (narrow_only, narrow_locked, callsign, profile, enforce_bandplan) = {
            let st = self.core.state.lock().unwrap();
            if st.unattended {
                return Err("CALIBRATE_TX is disabled in --unattended mode".to_owned());
            }
            if st.tx_hold {
                return Err("CALIBRATE_TX is blocked while TX Hold is enabled".to_owned());
            }
            if self.core.stopping.load(Ordering::SeqCst) {
                return Err("Modem is stopping".to_owned());
            }
            if st.calibrating_tx || self.core.backend.is_tx_active() {
                return Err("Transmitter is already active".to_owned());
            }
            (
                st.narrow_only,
                st.narrow_locked,
                st.local_addr.format_call(),
                st.profile.clone(),
                st.enforce_bandplan,
            )
        };
        let cal_gear = if narrow_only { GearId::N1 } else { GearId::G4 };
        let dec = evaluate_tx_policy_with_profile(
            &profile,
            enforce_bandplan,
            TxPolicyInput {
                unattended: false,
                narrow_locked,
                dial_hz: self.core.backend.get_dial_freq_hz(),
                has_live_cat: self.core.backend.has_live_cat_freq(),
                gear: cal_gear,
                carrier_hz: USB_CARRIER_HZ as f64,
                tx_kind: "dgram",
                stream_id: None,
                is_interrogation_reply: false,
            },
        );
        if !dec.allowed {
            return Err(dec.reason);
        }
        if let Some(g) = gain {
            self.core.backend.set_tx_gain(g);
        }
        let wd_sec = self.core.backend.get_tx_timeout_sec();
        let req_dur = duration_sec.unwrap_or_else(|| wd_sec.min(15.0));
        let max_sec = req_dur.min(wd_sec).max(1.0);
        let (loop_audio, cal_gear) = {
            let phy = self.core.phy.lock().unwrap();
            build_calibration_waveform(&m, &callsign, narrow_only, Some(&phy))
                .map_err(|e| e.to_string())?
        };
        {
            let mut st = self.core.state.lock().unwrap();
            if self.core.stopping.load(Ordering::SeqCst)
                || st.tx_hold
                || st.calibrating_tx
                || self.core.backend.is_tx_active()
            {
                return Err("Transmitter is already active".to_owned());
            }
            st.calibrating_tx = true;
            st.cal_mode = Some(m.clone());
        }

        let core = Arc::clone(&self.core);
        let m_worker = m.clone();
        let tx_gain_used = self.core.backend.get_tx_gain();
        let handle = thread::Builder::new()
            .name("ohf-calibrate-tx".to_owned())
            .spawn(move || {
                core.trace(&format!(
                    "[CALIBRATE] Live TX started (mode={}, gear={}, max={:.1}s, tx_gain={:.2})",
                    m_worker,
                    cal_gear.as_str(),
                    max_sec,
                    tx_gain_used
                ));
                core.emit_ptt(true);
                core.emit_status();
                let res = core.backend.transmit_continuous(&loop_audio, max_sec);
                {
                    let mut st = core.state.lock().unwrap();
                    st.calibrating_tx = false;
                    st.cal_mode = None;
                    if res.keyed {
                        st.id_tracker.record_tx(core.clock.now(), false);
                    }
                }
                if let Some(logger) = &core.logger {
                    let mut m = JsonMap::new();
                    m.insert("mode".to_owned(), json!(m_worker));
                    m.insert("gear".to_owned(), json!(cal_gear.as_str()));
                    if m_worker == "burst_g4" {
                        m.insert("seq".to_owned(), json!(1));
                    }
                    m.insert("tx_gain".to_owned(), json!(round3(tx_gain_used)));
                    m.insert("max_sec".to_owned(), json!(round2(max_sec)));
                    m.insert("elapsed_sec".to_owned(), json!(round2(res.elapsed_sec)));
                    m.insert("timed_out".to_owned(), json!(res.timed_out));
                    m.insert("keyed".to_owned(), json!(res.keyed));
                    logger.log_event("tx_calibrate", m);
                }
                core.emit_ptt(false);
                core.trace(&format!(
                    "[CALIBRATE] Live TX stopped (mode={}, elapsed={:.2}s, timed_out={})",
                    m_worker, res.elapsed_sec, res.timed_out
                ));
                core.emit_status();
            })
            .map_err(|e| e.to_string())?;
        *self.cal_thread.lock().unwrap() = Some(handle);

        Ok(json!({
            "mode": m,
            "gear": cal_gear.as_str(),
            "duration_sec": round2(max_sec),
            "max_sec": round2(max_sec),
            "tx_gain": round3(self.core.backend.get_tx_gain()),
        }))
    }

    pub fn stop_calibrate_tx(&self) {
        self.core.backend.abort_tx();
        if let Some(h) = self.cal_thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }

    pub fn configure_beacon(
        &self,
        grid: &str,
        pwr_dbm: u8,
        interval_sec: f64,
        caps: u8,
        narrow_mode: bool,
        carrier_hz: f64,
    ) -> BeaconConfig {
        let mut st = self.core.state.lock().unwrap();
        let iv = interval_sec.max(0.0);
        let next_tx_mono = if iv > 0.0 {
            let jitter = st.rng.gen_uniform(0.9, 1.1);
            Some(self.core.clock.now() + Duration::from_secs_f64(iv * jitter))
        } else {
            None
        };
        st.beacon_cfg = BeaconConfig {
            enabled: iv > 0.0,
            grid: grid.trim().to_owned(),
            pwr_dbm: pwr_dbm.min(63),
            caps,
            interval_sec: iv,
            narrow_mode,
            carrier_hz,
            next_tx_mono,
        };
        st.beacon_cfg.clone()
    }

    pub fn send_beacon_now(
        &self,
        grid: Option<&str>,
        pwr_dbm: Option<u8>,
        caps: Option<u8>,
        narrow_mode: Option<bool>,
        carrier_hz: Option<f64>,
    ) -> u16 {
        let dial_hz = self.core.backend.cached_dial_freq_hz();
        let (bseq, rec, exp) = {
            let mut st = self.core.state.lock().unwrap();
            st.beacon_seq = (st.beacon_seq + 1) & 0xFF;
            let bseq = st.beacon_seq;
            let use_narrow = narrow_mode.unwrap_or(st.beacon_cfg.narrow_mode);
            let b_grid = grid
                .map(|g| g.trim().to_owned())
                .unwrap_or_else(|| st.beacon_cfg.grid.clone());
            let b_pwr = pwr_dbm.unwrap_or(st.beacon_cfg.pwr_dbm).min(63);
            let b_caps = caps.unwrap_or(st.beacon_cfg.caps);
            let b_hz = carrier_hz.unwrap_or(st.beacon_cfg.carrier_hz);
            let id = st.alloc_item_id();
            let ctx_ignore = st.ignore_busy;
            let ctx_narrow = st.narrow_only;
            st.pending_beacons_tx.push(PendingBeacon {
                id,
                grid: b_grid,
                pwr_dbm: b_pwr,
                caps: b_caps,
                seq_num: bseq,
                narrow_mode: use_narrow,
                carrier_hz: b_hz,
                held_since: None,
                ctx_dial_hz: dial_hz,
                ctx_ignore_busy: ctx_ignore,
                ctx_narrow,
            });
            let gear = if use_narrow { GearId::G0 } else { GearId::G1 };
            let rec = st.record_tx_item_locked("queued", "BEACON", bseq, gear, 0, "", 0.0, None);
            (bseq, rec, st.expire_setting())
        };
        self.core.log_tx_item(&rec, exp);
        bseq
    }

    pub fn get_heard(&self, max_age_sec: Option<f64>) -> Vec<JsonValue> {
        let now = self.core.clock.now();
        let mut items: Vec<HeardStation> = self
            .core
            .state
            .lock()
            .unwrap()
            .heard
            .values()
            .cloned()
            .collect();
        if let Some(max_age) = max_age_sec {
            items.retain(|h| now.saturating_duration_since(h.last_seen_mono).as_secs_f64() <= max_age);
        }
        items.sort_by_key(|a| std::cmp::Reverse(a.last_seen_mono));
        items.iter().map(|h| h.to_json_value(now)).collect()
    }

    pub fn stream_tx_unacked_bytes(&self, stream_id: u8) -> u64 {
        self.core
            .state
            .lock()
            .unwrap()
            .stream_tx_unacked_bytes_locked(stream_id)
    }

    pub fn is_tx_held(&self) -> bool {
        self.core.is_tx_held()
    }

    pub fn is_burst_active(&self) -> bool {
        self.core.backend.is_burst_active()
    }

    pub fn is_tx_active(&self) -> bool {
        self.core.backend.is_tx_active()
    }

    pub fn is_tx_idle(&self) -> bool {
        let st = self.core.state.lock().unwrap();
        st.in_flight.is_none()
            && st.retry_subframes.is_empty()
            && st.pending_control_tx.is_empty()
            && st.pending_dgrams_tx.is_empty()
            && st.pending_beacons_tx.is_empty()
            && st.streams.values().all(|s| s.tx_buf.is_empty())
    }

    pub fn get_status(&self) -> LinkStatus {
        self.core.get_status()
    }

    /// Force the § 97.119 periodic ID timer to look overdue (for tests).
    pub fn force_periodic_id_due(&self) {
        let mut st = self.core.state.lock().unwrap();
        st.id_tracker.tx_since_last_id = true;
        st.id_tracker.last_id_monotonic =
            Some(self.core.clock.now() - Duration::from_secs_f64(st.id_tracker.max_interval_sec + 10.0));
    }

    /// True while OHFD deep-SNR scans should pause: a link is not idle, or the RX path recently
    /// shed scans under CPU load. Cheap (one state lock + RX-health snapshot) so the OHFD worker can
    /// poll it per audio block instead of building a full [`LinkStatus`] with `get_status`.
    pub fn ohfd_scans_should_pause(&self) -> bool {
        let busy_link = self.core.state.lock().unwrap().link_state != LinkState::Idle;
        busy_link || self.core.backend.rx_health().rx_scans_shed_recent > 0
    }

    /// Test helper: expose current link state.
    pub fn link_state(&self) -> LinkState {
        self.core.state.lock().unwrap().link_state
    }

    /// Test helper: expose current ACM TX gear.
    pub fn current_tx_gear(&self) -> GearId {
        self.core.state.lock().unwrap().acm.current_gear().gear_id
    }

    /// Local station address (base callsign + native SSID).
    pub fn local_address(&self) -> CallsignAddress {
        self.core.state.lock().unwrap().local_addr.clone()
    }

    /// Whether `base_call` (no SSID) is this station's callsign or one of its registered aliases.
    /// Deep-SNR `OHFD` frames may only identify as the station itself (§97.119).
    pub fn is_own_base_callsign(&self, base_call: &str) -> bool {
        let c = base_call.trim().to_ascii_uppercase();
        let st = self.core.state.lock().unwrap();
        !c.is_empty()
            && (st.local_addr.callsign == c || st.local_aliases.iter().any(|a| a.callsign == c))
    }

    /// Gate for a Deep-SNR `OHFD` beacon, which is keyed outside the ARQ engine's own TX path.
    /// Applies the same refusals as other operator-initiated TX (unattended, TX Hold, transmitter
    /// busy), requires an idle link and a clear channel, and evaluates the bandplan policy for a
    /// narrow emission at `carrier_hz`.
    pub fn check_ohfd_tx_allowed(&self, carrier_hz: f64) -> Result<(), String> {
        let (narrow_locked, profile, enforce_bandplan) = {
            let st = self.core.state.lock().unwrap();
            if st.unattended {
                return Err("OHFD_TX refused in unattended mode".to_owned());
            }
            if st.tx_hold {
                return Err("TX Hold is active".to_owned());
            }
            if self.core.stopping.load(Ordering::SeqCst) {
                return Err("Modem is stopping".to_owned());
            }
            if st.calibrating_tx || self.core.backend.is_tx_active() {
                return Err("Transmitter is already active".to_owned());
            }
            if st.link_state != LinkState::Idle {
                return Err(format!(
                    "OHFD_TX refused while a link session is {}",
                    st.link_state.as_str()
                ));
            }
            if st.busy_hold_started.is_some() {
                return Err("OHFD_TX refused: queued TX is waiting for a busy channel".to_owned());
            }
            (st.narrow_locked, st.profile.clone(), st.enforce_bandplan)
        };
        if self.core.backend.is_channel_busy() {
            return Err("OHFD_TX refused: channel is busy".to_owned());
        }
        let dec = evaluate_tx_policy_with_profile(
            &profile,
            enforce_bandplan,
            TxPolicyInput {
                unattended: false,
                narrow_locked,
                dial_hz: self.core.backend.get_dial_freq_hz(),
                has_live_cat: self.core.backend.has_live_cat_freq(),
                gear: GearId::N1,
                carrier_hz,
                tx_kind: "ohfd",
                stream_id: None,
                is_interrogation_reply: false,
            },
        );
        if !dec.allowed {
            return Err(dec.reason);
        }
        Ok(())
    }

    /// Local station callsign string.
    pub fn local_callsign(&self) -> String {
        self.core.state.lock().unwrap().local_addr.format_call()
    }

    /// Active called station alias (if different from primary callsign) or primary callsign.
    pub fn active_called_callsign(&self) -> String {
        let st = self.core.state.lock().unwrap();
        st.active_called_addr
            .as_ref()
            .unwrap_or(&st.local_addr)
            .format_call()
    }

    /// The session peer advertised the wide-ladder N1 bridge ([`FLAG_WIDE_N1_BRIDGE`]).
    pub fn peer_supports_wide_n1(&self) -> bool {
        self.core.state.lock().unwrap().peer_wide_n1_bridge
    }

    /// `"local"` or `"remote"` depending on who initiated the active session.
    pub fn connect_originator(&self) -> String {
        self.core.state.lock().unwrap().connect_originator.clone()
    }

    /// Active connected peer callsign, if any.
    pub fn peer_callsign(&self) -> Option<String> {
        self.core
            .state
            .lock()
            .unwrap()
            .peer_addr
            .as_ref()
            .map(CallsignAddress::format_call)
    }

    /// Most recent decoded RX SNR (dB), if any.
    pub fn last_rx_snr_db(&self) -> Option<f64> {
        self.core.state.lock().unwrap().last_rx_snr_db
    }

    /// Current ACM gear net bitrate (bps).
    pub fn current_tx_bps(&self) -> u32 {
        self.core.state.lock().unwrap().acm.current_gear().net_bps
    }

    pub fn is_unattended(&self) -> bool {
        self.core.state.lock().unwrap().unattended
    }

    pub fn is_tx_hold(&self) -> bool {
        self.core.state.lock().unwrap().tx_hold
    }

    pub fn is_ignore_busy(&self) -> bool {
        self.core.state.lock().unwrap().ignore_busy
    }

    pub fn is_narrow_only(&self) -> bool {
        self.core.state.lock().unwrap().narrow_only
    }

    /// Register an upper-layer capability string (e.g. `"winlink"`, `"kiss"`) advertised on connect.
    pub fn add_capability(&self, cap: &str) {
        let mut st = self.core.state.lock().unwrap();
        if !st.capabilities.iter().any(|c| c == cap) {
            st.capabilities.push(cap.to_owned());
        }
    }

    /// Emit a trace line through the engine's registered `on_trace` callback.
    pub fn trace_line(&self, msg: &str) {
        self.core.trace(msg);
    }

    /// Write a structured JSONL event to the attached `FieldTrialLogger`, if configured.
    pub fn log_event(&self, kind: &str, fields: JsonMap<String, JsonValue>) {
        if let Some(ref logger) = self.core.logger {
            logger.log_event(kind, fields);
        }
    }

    /// Access the underlying rig backend.
    pub fn backend(&self) -> &Arc<dyn L2RigBackend> {
        &self.core.backend
    }
}

impl Drop for OpenHFLinkEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// EngineCore implementation (protocol state machine & event loop)
// ---------------------------------------------------------------------------

impl EngineCore {
    fn is_tx_held(&self) -> bool {
        let ignore = self.state.lock().unwrap().ignore_busy;
        if ignore {
            self.backend.is_burst_active()
        } else {
            self.backend.is_rx_active()
        }
    }

    /// An incoming Open-HF burst overlapping *our* session band (#62). A burst from another QSO on a
    /// different narrow slot of the same passband must not hold our SACKs, teardown, or DATA.
    fn session_burst_active_locked(&self, st: &EngineState) -> bool {
        self.backend
            .is_burst_active_near(st.session_carrier_hz, st.session_is_narrow_locked())
    }

    fn session_burst_active(&self) -> bool {
        let st = self.state.lock().unwrap();
        self.session_burst_active_locked(&st)
    }

    /// Hold for Connected-session DATA (#62). A narrow session ignores passband BUSY (mostly other
    /// slots) and defers only to a burst on its own slot; a Wide session occupies the whole passband,
    /// so any BUSY is in-band and it keeps full listen-before-talk.
    fn connected_data_held(&self) -> bool {
        let (narrow, burst) = {
            let st = self.state.lock().unwrap();
            (st.session_is_narrow_locked(), self.session_burst_active_locked(&st))
        };
        if narrow {
            burst
        } else {
            self.is_tx_held()
        }
    }

    fn trace(&self, msg: &str) {
        let cb = self.callbacks.lock().unwrap().on_trace.clone();
        if let Some(f) = cb {
            f(msg.to_owned());
        }
    }

    /// Emit trace lines queued by `EngineState` while the state lock was held. Call with the lock released.
    fn flush_deferred_traces(&self) {
        let msgs = std::mem::take(&mut self.state.lock().unwrap().deferred_traces);
        for m in msgs {
            self.trace(&m);
        }
    }

    fn emit_ptt(&self, keyed: bool) {
        let cb = self.callbacks.lock().unwrap().on_ptt_change.clone();
        if let Some(f) = cb {
            f(keyed);
        }
    }

    fn sync_busy_ohfd_guard(&self) {
        let slots = self.backend.get_narrow_slots_hz();
        let exclude = {
            let mut st = self.state.lock().unwrap();
            let exclude = effective_busy_exclude_band(st.narrow_only, st.ohfd_guard_band, &slots);
            if st.applied_busy_exclude == Some(exclude) {
                return;
            }
            st.applied_busy_exclude = Some(exclude);
            exclude
        };
        self.backend.set_busy_exclude_band_hz(exclude);
    }

    fn emit_status(&self) {
        self.sync_busy_ohfd_guard();
        let cb = self.callbacks.lock().unwrap().on_status_update.clone();
        if let Some(f) = cb {
            f(self.get_status());
        }
    }

    fn emit_qsy(&self, ev: QsyPhaseEvent) {
        if let Some(logger) = &self.logger {
            let mut m = JsonMap::new();
            m.insert("phase".to_owned(), json!(ev.phase));
            m.insert("qid".to_owned(), json!(ev.qid));
            m.insert("peer".to_owned(), json!(ev.peer));
            m.insert("from_hz".to_owned(), json!(round1(ev.from_hz)));
            m.insert("to_hz".to_owned(), json!(round1(ev.to_hz)));
            m.insert("is_cross_band".to_owned(), json!(ev.is_cross_band));
            m.insert("narrow".to_owned(), json!(ev.narrow));
            m.insert("fallback_sec".to_owned(), json!(ev.fallback_sec));
            m.insert("reason".to_owned(), json!(ev.reason));
            logger.log_event("qsy_coord", m);
        }
        let cb = self.callbacks.lock().unwrap().on_qsy_event.clone();
        if let Some(f) = cb {
            f(ev);
        }
    }

    fn emit_state(&self) {
        let (state_s, peer_s) = {
            let st = self.state.lock().unwrap();
            (
                st.link_state.as_str(),
                st.peer_addr.as_ref().map(CallsignAddress::format_call),
            )
        };
        let cb = self.callbacks.lock().unwrap().on_state_change.clone();
        if let Some(f) = cb {
            f(state_s, peer_s.as_deref());
        }
        self.emit_status();
    }

    fn log_tx_item(&self, rec: &TxHistoryItem, expire_sec: Option<f64>) {
        if let Some(logger) = &self.logger {
            let mut m = JsonMap::new();
            m.insert("utc".to_owned(), json!(rec.utc));
            m.insert("state".to_owned(), json!(rec.state));
            m.insert("item_kind".to_owned(), json!(rec.kind));
            m.insert("seq".to_owned(), json!(rec.seq));
            m.insert("gear".to_owned(), json!(rec.gear));
            m.insert("bytes".to_owned(), json!(rec.bytes));
            m.insert("held_sec".to_owned(), json!(rec.held_sec));
            m.insert("dur_sec".to_owned(), json!(rec.dur_sec));
            m.insert("reason".to_owned(), json!(rec.reason));
            m.insert("expire_sec".to_owned(), json!(expire_sec));
            logger.log_event("tx_item", m);
        }
    }

    fn get_status(&self) -> LinkStatus {
        let now = self.clock.now();
        let dial_hz = self.backend.get_dial_freq_hz();
        let cat = self.backend.cat_status();
        let rx_health = self.backend.rx_health();
        let channel_busy = self.backend.is_channel_busy();
        let narrow_slots_hz = self.backend.get_narrow_slots_hz();
        let tx_gain = round3(self.backend.get_tx_gain()) as f32;
        let tx_check = self.tx_quality.status();

        let st = self.state.lock().unwrap();
        let tx_q_bytes: u64 = st.streams.values().map(|s| s.tx_buf.len() as u64).sum::<u64>()
            + st.retry_subframes.iter().map(|sf| sf.raw_data.len() as u64).sum::<u64>();
        let g = st.acm.current_gear();

        let (tx_waiting_busy, tx_waiting_desc, tx_waiting_sec) = match st.busy_hold_started {
            None => (false, None, None),
            Some(started) => {
                let queued = st.queued_tx_items_locked();
                let desc = if queued.is_empty() {
                    None
                } else if queued.len() > 3 {
                    Some(format!("{}; +{} more", queued[..3].join("; "), queued.len() - 3))
                } else {
                    Some(queued.join("; "))
                };
                (
                    true,
                    desc,
                    Some(round1(now.saturating_duration_since(started).as_secs_f64())),
                )
            }
        };

        let tx_pending = st.build_tx_pending_locked(now);
        let hist_start = st.tx_history.len().saturating_sub(50);
        let tx_history = st.tx_history[hist_start..].to_vec();

        let stream_tx_acked: BTreeMap<String, u64> = st
            .streams
            .iter()
            .map(|(sid, s)| (sid.to_string(), s.tx_acked_offset))
            .collect();
        let stream_tx_queued: BTreeMap<String, u64> = st
            .streams
            .iter()
            .map(|(sid, s)| (sid.to_string(), s.tx_buf.len() as u64))
            .collect();
        let stream_tx_unacked: BTreeMap<String, u64> = st
            .streams
            .keys()
            .map(|&sid| (sid.to_string(), st.stream_tx_unacked_bytes_locked(sid)))
            .collect();

        LinkStatus {
            callsign: st.local_addr.format_call(),
            state: st.link_state.as_str().to_owned(),
            peer: st.peer_addr.as_ref().map(CallsignAddress::format_call),
            session_id: st.session_id,
            last_disconnect_reason: if st.last_disconnect_reason.is_empty() {
                None
            } else {
                Some(st.last_disconnect_reason.clone())
            },
            tx_gear: g.gear_id.as_str().to_owned(),
            tx_bps: g.net_bps,
            narrow_only: st.narrow_only,
            narrow_locked: st.narrow_locked,
            unattended: st.unattended,
            regulatory_blocks: st.regulatory_blocks,
            channel_busy,
            ignore_busy: st.ignore_busy,
            session_carrier_hz: round1(st.session_carrier_hz) as f32,
            narrow_slots_hz,
            monitor_dgrams: st.monitor_dgrams,
            dial_freq_hz: dial_hz.map(round1),
            cat_live: cat.cat_live,
            cat_rig_model: cat.cat_rig_model,
            cat_rig_name: cat.cat_rig_name,
            tx_waiting_busy,
            tx_waiting_desc,
            tx_waiting_sec,
            tx_hold: st.tx_hold,
            tx_expire_sec: st.expire_setting(),
            busy_sensitivity: Some(st.busy_sensitivity.clone()),
            busy_threshold_offset_db: Some(round2(st.busy_threshold_offset_db)),
            tx_pending,
            tx_history,
            rx_snr_db: st.last_rx_snr_db.map(|v| round2(v) as f32),
            rx_evm_db: st.last_rx_evm_db.map(|v| round2(v) as f32),
            tx_check,
            rx_cfo_hz: round2(st.last_rx_cfo_hz) as f32,
            hum_freq_hz: round2(st.last_hum_freq_hz) as f32,
            delay_spread_ms: round3(st.last_delay_spread_ms) as f32,
            doppler_coherence: round3(st.last_doppler_coherence) as f32,
            tx_queue_bytes: tx_q_bytes,
            pending_dgrams: st.pending_dgrams_tx.len() as u64,
            pending_beacons: st.pending_beacons_tx.len() as u64,
            heard_count: st.heard.len() as u64,
            in_flight_seq: st.in_flight.as_ref().map(|inf| inf.seq),
            in_flight_rv: st.in_flight.as_ref().map(|inf| inf.rv),
            frames_tx: st.frames_tx,
            frames_rx: st.frames_rx,
            harq_repairs_tx: st.harq_repairs_tx,
            harq_repairs_rx: st.harq_repairs_rx,
            bytes_tx_app: st.bytes_tx_app,
            bytes_rx_app: st.bytes_rx_app,
            bytes_tx_wire: st.bytes_tx_wire,
            stream_tx_acked,
            stream_tx_queued,
            stream_tx_unacked,
            capabilities: st.capabilities.clone(),
            peer_capabilities: st.peer_capabilities.clone(),
            beacon_enabled: st.beacon_cfg.enabled,
            beacon_grid: st.beacon_cfg.grid.clone(),
            beacon_interval_sec: st.beacon_cfg.interval_sec,
            id_count: st.id_tracker.id_count,
            id_due_in_sec: round1(st.id_tracker.seconds_until_id_due(now)),
            cw_id_enabled: st.cw_id_enabled,
            cw_id_tx_count: st.cw_id_tx_count,
            calibrating_tx: st.calibrating_tx,
            tx_gain: Some(tx_gain),
            rx_audio_drops: rx_health.rx_audio_drops,
            rx_queue_depth: rx_health.rx_queue_depth,
            rx_scans_shed: rx_health.rx_scans_shed,
            rx_scans_shed_recent: rx_health.rx_scans_shed_recent,
            rx_channel_seq: st.rx_channel_seq,
            rx_doppler_hz: round2(st.last_rx_doppler_hz) as f32,
            rx_blanked_frac: round4(st.last_rx_blanked_frac) as f32,
            rx_h_profile_db: st.last_rx_h_profile_db.clone(),
            rx_h_profile_wide: st.last_rx_h_profile_wide,
            peer_report_seq: st.peer_report_seq,
            peer_rx_snr_db: st.last_peer_rx_snr_db.map(|v| round2(v) as f32),
            peer_rx_evm_db: st.last_peer_rx_evm_db.map(|v| round2(v) as f32),
            peer_tx_gear: st.last_peer_tx_gear.map(|g| g.as_str().to_owned()),
            profile_id: st.profile.id.clone(),
            profile_name: st.profile.name.clone(),
            enforce_bandplan: st.enforce_bandplan,
            bandplan_advisory: evaluate_bandplan_advisory(
                &st.profile,
                dial_hz,
                if st.narrow_only || st.narrow_locked {
                    st.session_carrier_hz
                } else {
                    USB_CARRIER_HZ as f64
                },
                st.narrow_only || st.narrow_locked,
            ),
            nav_remaining_sec: round1(st.mac.nav_remaining_sec(now)) as f32,
            nav_source: st.mac.nav_source(now).map(str::to_owned),
            csma_backoff_sec: round1(st.mac.csma_remaining_sec(now)) as f32,
            accept_inbound_connects: st.accept_inbound_connects,
            joined_talkgroups: st.joined_talkgroups.iter().cloned().collect(),
            relay_enabled: st.relay_enabled && !st.unattended,
            relay_tx_count: st.relay_tx_count,
            qsy_state: st.qsy_state.label().to_owned(),
            qsy_qid: st.qsy_state.qid(),
            qsy_target_hz: st.qsy_state.target_freq_hz(),
            qsy_old_hz: st.qsy_state.old_freq_hz(),
            qsy_remaining_sec: (st.qsy_state.remaining_sec(now) * 10.0).round() / 10.0,
            qsy_cross_band: st.qsy_state.is_cross_band(),
            qsy_reason: st.qsy_state.reason(),
            qsy_advisory: st.qsy_state.advisory(),
            qsy_auto_same_band: st.qsy_config.auto_accept_same_band,
            qsy_auto_bands: st.qsy_config.auto_bands.clone(),
            pskreporter_active: None,
            ohfd_enabled: None,
            ohfd_center_hz: None,
            ohfd_rx_count: 0,
            ohfd_tx_count: 0,
            ohfd_tx_active: false,
            ohfd_tx_backoff_supported: false,
            ohfd_last_scan_ms: None,
            ohfd_last_error: None,
            ohfd_log_path: None,
            igate_active: None,
            igate_aprs_sent: 0,
            igate_sondehub_sent: 0,
            igate_psk_forwarded: 0,
            igate_last_error: None,
            igate_aprs_passcode_set: None,
        }
    }

    fn check_busy_context(&self) {
        struct DialChangedLog {
            old_freq_hz: Option<f64>,
            new_freq_hz: Option<f64>,
            old_band: Option<String>,
            new_band: Option<String>,
            reason: &'static str,
        }
        struct ContextAction {
            initial_band: Option<String>,
            reset_band: Option<Option<String>>,
            trace_msg: Option<String>,
            dial_log: Option<DialChangedLog>,
        }
        let dial = self.backend.cached_dial_freq_hz();
        let action = {
            let mut st = self.state.lock().unwrap();
            let narrow = st.narrow_only;
            let Some((mut p_dial, p_narrow)) = st.busy_ctx else {
                st.busy_ctx = Some((dial, narrow));
                let init_band = busy_band_key(dial, narrow);
                drop(st);
                if let Some(key) = init_band {
                    self.backend.request_busy_band_context(&key, true);
                }
                return;
            };
            let mut initial_band = None;
            if p_dial.is_none() && dial.is_some() {
                p_dial = dial;
                st.busy_ctx = Some((dial, p_narrow));
                initial_band = busy_band_key(dial, p_narrow);
            }
            let moved = match (dial, p_dial) {
                (Some(d), Some(pd)) => (d - pd).abs() >= BUSY_RELEARN_QSY_HZ,
                _ => false,
            };
            if moved || narrow != p_narrow {
                if moved {
                    st.mac.reset_on_qsy();
                    st.pending_auto_relays.clear();
                }
                let new_dial = dial.or(p_dial);
                st.busy_ctx = Some((new_dial, narrow));
                let old_band = busy_band_key(p_dial, p_narrow);
                let new_band = busy_band_key(new_dial, narrow);
                let why = if moved {
                    format!(
                        "QSY {:.4} -> {:.4} MHz",
                        p_dial.unwrap_or(0.0) / 1e6,
                        dial.unwrap_or(0.0) / 1e6
                    )
                } else {
                    "mode changed (wide/narrow)".to_owned()
                };
                ContextAction {
                    initial_band,
                    reset_band: Some(new_band.clone()),
                    trace_msg: Some(format!(
                        "[BUSY] {why}: relearning the noise baseline (or restoring this band's)"
                    )),
                    dial_log: Some(DialChangedLog {
                        old_freq_hz: p_dial.map(round1),
                        new_freq_hz: new_dial.map(round1),
                        old_band,
                        new_band,
                        reason: if moved { "qsy" } else { "mode" },
                    }),
                }
            } else {
                ContextAction {
                    initial_band,
                    reset_band: None,
                    trace_msg: None,
                    dial_log: None,
                }
            }
        };

        if let Some(key) = action.initial_band {
            self.backend.request_busy_band_context(&key, true);
        }
        if let Some(band_opt) = action.reset_band {
            self.backend.reset_busy_baseline(band_opt.as_deref());
        }
        if let Some(msg) = action.trace_msg {
            self.trace(&msg);
        }
        if let Some(dlog) = action.dial_log {
            if let Some(logger) = &self.logger {
                let mut m = JsonMap::new();
                m.insert("old_freq_hz".to_owned(), json!(dlog.old_freq_hz));
                m.insert("new_freq_hz".to_owned(), json!(dlog.new_freq_hz));
                m.insert("old_band".to_owned(), json!(dlog.old_band));
                m.insert("new_band".to_owned(), json!(dlog.new_band));
                m.insert("reason".to_owned(), json!(dlog.reason));
                logger.log_event("dial_changed", m);
            }
        }
    }

    fn track_busy_hold(&self, now: MonoTime, held: bool) {
        struct BusyLogAction {
            what: String,
            held_sec: f64,
            items: Vec<String>,
            ignore_busy: bool,
            expire_sec: Option<f64>,
        }
        let log_action: Option<BusyLogAction> = {
            let mut st = self.state.lock().unwrap();
            let queued = if held || st.busy_hold_started.is_some() {
                st.queued_tx_items_locked()
            } else {
                Vec::new()
            };
            let holding = held && !queued.is_empty();
            if holding && st.busy_hold_started.is_none() {
                st.busy_hold_started = Some(now);
                st.busy_hold_logged = Some(now);
                st.busy_hold_items = queued.clone();
                Some(BusyLogAction {
                    what: "TX held by BUSY".to_owned(),
                    held_sec: 0.0,
                    items: queued,
                    ignore_busy: st.ignore_busy,
                    expire_sec: st.expire_setting(),
                })
            } else if holding
                && st
                    .busy_hold_logged
                    .is_some_and(|t| now.saturating_duration_since(t).as_secs_f64() >= 5.0)
            {
                st.busy_hold_logged = Some(now);
                st.busy_hold_items = queued.clone();
                let held_sec = st
                    .busy_hold_started
                    .map(|t| now.saturating_duration_since(t).as_secs_f64())
                    .unwrap_or(0.0);
                Some(BusyLogAction {
                    what: "TX still held by BUSY".to_owned(),
                    held_sec,
                    items: queued,
                    ignore_busy: st.ignore_busy,
                    expire_sec: st.expire_setting(),
                })
            } else if !holding && st.busy_hold_started.is_some() {
                let held_sec = st
                    .busy_hold_started
                    .map(|t| now.saturating_duration_since(t).as_secs_f64())
                    .unwrap_or(0.0);
                let reason = if held {
                    "nothing queued any more"
                } else if st.ignore_busy {
                    "released by operator override"
                } else {
                    "channel clear"
                };
                let items = std::mem::take(&mut st.busy_hold_items);
                st.busy_hold_started = None;
                st.busy_hold_logged = None;
                Some(BusyLogAction {
                    what: format!("TX hold ended ({reason})"),
                    held_sec,
                    items,
                    ignore_busy: st.ignore_busy,
                    expire_sec: st.expire_setting(),
                })
            } else {
                None
            }
        };
        if let Some(BusyLogAction {
            what,
            held_sec,
            items,
            ignore_busy,
            expire_sec,
        }) = log_action
        {
            let levels = self.backend.busy_levels();
            let desc = if items.len() > 4 {
                format!("{}; +{} more", items[..4].join("; "), items.len() - 4)
            } else {
                items.join("; ")
            };
            let ov = if ignore_busy { "on" } else { "off" };
            self.trace(&format!(
                "[BUSY] {what}: {desc} — held {held_sec:.1}s, override {ov}{}",
                levels.format_suffix()
            ));
            if let Some(logger) = &self.logger {
                let mut m = JsonMap::new();
                m.insert("what".to_owned(), json!(what));
                m.insert("queued".to_owned(), json!(items));
                m.insert("held_sec".to_owned(), json!(round2(held_sec)));
                m.insert("ignore_busy".to_owned(), json!(ignore_busy));
                m.insert("expire_sec".to_owned(), json!(expire_sec));
                for (k, v) in levels.fields {
                    m.insert(k, v);
                }
                logger.log_event("tx_busy_hold", m);
            }
        }
    }

    fn drop_pending_item(&self, item: DroppedItem, state: &str, reason: &str, now: MonoTime) {
        let (kind, seq, gear, size, held, emit_state, old_peer) = match item {
            DroppedItem::Datagram(d) => {
                let held = d
                    .held_since
                    .map(|t| now.saturating_duration_since(t).as_secs_f64())
                    .unwrap_or(0.0);
                (
                    format!("DGRAM/{}", port_name(d.frame.stream_id)),
                    d.frame.seq,
                    d.gear_id,
                    d.frame.payload.len(),
                    held,
                    false,
                    None,
                )
            }
            DroppedItem::Beacon(b) => {
                let held = b
                    .held_since
                    .map(|t| now.saturating_duration_since(t).as_secs_f64())
                    .unwrap_or(0.0);
                (
                    "BEACON".to_owned(),
                    b.seq_num,
                    if b.narrow_mode { GearId::G0 } else { GearId::G1 },
                    0,
                    held,
                    false,
                    None,
                )
            }
            DroppedItem::Control(c) => {
                let held = c
                    .held_since
                    .map(|t| now.saturating_duration_since(t).as_secs_f64())
                    .unwrap_or(0.0);
                let mut emit_s = false;
                let mut old_p = None;
                {
                    let mut st = self.state.lock().unwrap();
                    if (c.frame.ftype == FrameType::Disconnect || c.ends_disconnect)
                        && st.link_state == LinkState::Disconnecting
                    {
                        old_p = st.finish_disconnect_to_idle_locked();
                        emit_s = true;
                    } else if c.frame.ftype == FrameType::IdFrame {
                        let retry_at = now + Duration::from_secs_f64(ID_DROP_RETRY_SEC);
                        st.id_retry_after = Some(st.id_retry_after.map_or(retry_at, |p| p.max(retry_at)));
                    }
                }
                (
                    control_kind(&c.frame),
                    c.frame.seq,
                    c.gear_id,
                    c.frame.payload.len(),
                    held,
                    emit_s,
                    old_p,
                )
            }
        };
        if let Some(old_cs) = old_peer {
            self.phy.lock().unwrap().clear_peer_entries(&old_cs);
        }
        if emit_state {
            self.emit_state();
        }
        self.trace(&format!(
            "[TX QUEUE] {}: {kind} seq={seq} — {reason}",
            state.to_ascii_uppercase()
        ));
        let (rec, exp) = {
            let mut st = self.state.lock().unwrap();
            let rec = st.record_tx_item_locked(state, &kind, seq, gear, size, reason, held, None);
            (rec, st.expire_setting())
        };
        self.log_tx_item(&rec, exp);
    }

    fn clear_tx_queue_reason(&self, reason: &str) -> usize {
        let now = self.clock.now();
        let removed: Vec<DroppedItem> = {
            let mut st = self.state.lock().unwrap();
            let mut r = Vec::new();
            r.extend(st.pending_dgrams_tx.drain(..).map(DroppedItem::Datagram));
            r.extend(st.pending_beacons_tx.drain(..).map(DroppedItem::Beacon));
            r.extend(st.pending_control_tx.drain(..).map(DroppedItem::Control));
            st.active_tx_item = None;
            r
        };
        let n = removed.len();
        for item in removed {
            self.drop_pending_item(item, "canceled", reason, now);
        }
        n
    }

    fn service_tx_queue(&self, now: MonoTime, busy_held: bool) {
        let dial = self.backend.cached_dial_freq_hz();
        let mut drops: Vec<(DroppedItem, &'static str, String)> = Vec::new();
        let mut wait_logs: Vec<(TxHistoryItem, Option<f64>)> = Vec::new();
        let mut cw_disc_emit_state = false;
        let mut cw_disc_old_peer: Option<String> = None;

        {
            let mut st = self.state.lock().unwrap();
            let tx_hold = st.tx_hold;
            let blocked = busy_held || tx_hold;
            let cur_ignore = st.ignore_busy;
            let cur_narrow = st.narrow_only;
            let timeout = st.tx_expire_sec;
            let exp_set = st.expire_setting();

            // 1. Datagrams
            let mut keep_d = Vec::new();
            let dgrams = std::mem::take(&mut st.pending_dgrams_tx);
            for mut item in dgrams {
                if item.ctx_dial_hz.is_none() && dial.is_some() && item.held_since.is_none() {
                    item.ctx_dial_hz = dial;
                }
                if cur_ignore && !item.ctx_ignore_busy {
                    item.ctx_ignore_busy = true;
                }
                if blocked && item.held_since.is_none() {
                    item.held_since = Some(now);
                    if item.ctx_dial_hz.is_none() {
                        item.ctx_dial_hz = dial;
                    }
                    item.ctx_ignore_busy = item.ctx_ignore_busy || cur_ignore;
                    item.ctx_narrow = cur_narrow;
                    let wait_reason = if tx_hold { "TX Hold" } else { "channel busy" };
                    let kind = format!("DGRAM/{}", port_name(item.frame.stream_id));
                    let rec = st.record_tx_item_locked(
                        "waiting",
                        &kind,
                        item.frame.seq,
                        item.gear_id,
                        item.frame.payload.len(),
                        wait_reason,
                        0.0,
                        None,
                    );
                    wait_logs.push((rec, exp_set));
                }
                if let Some((drop_st, reason)) = check_drop_condition(
                    now,
                    item.held_since,
                    item.ctx_dial_hz,
                    dial,
                    item.ctx_narrow,
                    cur_narrow,
                    item.ctx_ignore_busy,
                    cur_ignore,
                    timeout,
                    tx_hold,
                    None,
                ) {
                    drops.push((DroppedItem::Datagram(item), drop_st, reason));
                } else {
                    keep_d.push(item);
                }
            }
            st.pending_dgrams_tx = keep_d;

            // 2. Beacons
            let mut keep_b = Vec::new();
            let beacons = std::mem::take(&mut st.pending_beacons_tx);
            for mut item in beacons {
                if item.ctx_dial_hz.is_none() && dial.is_some() && item.held_since.is_none() {
                    item.ctx_dial_hz = dial;
                }
                if cur_ignore && !item.ctx_ignore_busy {
                    item.ctx_ignore_busy = true;
                }
                if blocked && item.held_since.is_none() {
                    item.held_since = Some(now);
                    if item.ctx_dial_hz.is_none() {
                        item.ctx_dial_hz = dial;
                    }
                    item.ctx_ignore_busy = item.ctx_ignore_busy || cur_ignore;
                    item.ctx_narrow = cur_narrow;
                    let wait_reason = if tx_hold { "TX Hold" } else { "channel busy" };
                    let gear = if item.narrow_mode { GearId::G0 } else { GearId::G1 };
                    let rec = st.record_tx_item_locked(
                        "waiting",
                        "BEACON",
                        item.seq_num,
                        gear,
                        0,
                        wait_reason,
                        0.0,
                        None,
                    );
                    wait_logs.push((rec, exp_set));
                }
                if let Some((drop_st, reason)) = check_drop_condition(
                    now,
                    item.held_since,
                    item.ctx_dial_hz,
                    dial,
                    item.ctx_narrow,
                    cur_narrow,
                    item.ctx_ignore_busy,
                    cur_ignore,
                    timeout,
                    tx_hold,
                    None,
                ) {
                    drops.push((DroppedItem::Beacon(item), drop_st, reason));
                } else {
                    keep_b.push(item);
                }
            }
            st.pending_beacons_tx = keep_b;

            // 3. Control frames
            let mut keep_c = Vec::new();
            let ctrls = std::mem::take(&mut st.pending_control_tx);
            for mut item in ctrls {
                let item_blocked = tx_hold
                    || if item.session_bound {
                        self.backend
                            .is_burst_active_near(item.carrier_hz, item.gear_id.is_narrow())
                    } else {
                        busy_held
                    };
                if item.ctx_dial_hz.is_none() && dial.is_some() && item.held_since.is_none() {
                    item.ctx_dial_hz = dial;
                }
                if cur_ignore && !item.ctx_ignore_busy {
                    item.ctx_ignore_busy = true;
                }
                if item_blocked && item.held_since.is_none() {
                    item.held_since = Some(now);
                    if item.ctx_dial_hz.is_none() {
                        item.ctx_dial_hz = dial;
                    }
                    item.ctx_ignore_busy = item.ctx_ignore_busy || cur_ignore;
                    item.ctx_narrow = cur_narrow;
                    st.tx_event_seq += 1;
                }
                let max_hold = if item.ends_disconnect {
                    Some(DISCONNECT_MAX_HOLD_SEC)
                } else if item.frame.ftype == FrameType::Disconnect {
                    Some(STALE_DISCONNECT_MAX_HOLD_SEC)
                } else {
                    None
                };
                if let Some((drop_st, reason)) = check_drop_condition(
                    now,
                    item.held_since,
                    item.ctx_dial_hz,
                    dial,
                    item.ctx_narrow,
                    cur_narrow,
                    item.ctx_ignore_busy,
                    cur_ignore,
                    timeout,
                    tx_hold,
                    max_hold,
                ) {
                    drops.push((DroppedItem::Control(item), drop_st, reason));
                } else {
                    keep_c.push(item);
                }
            }
            st.pending_control_tx = keep_c;

            // 4. Expire pending CW ID (even under tx_hold so Disconnecting never wedges).
            if let Some(cw) = &st.pending_cw_id {
                if now > cw.expires {
                    let is_disc_cw = cw.ends_disconnect;
                    st.pending_cw_id = None;
                    if is_disc_cw && st.link_state == LinkState::Disconnecting {
                        cw_disc_old_peer = st.finish_disconnect_to_idle_locked();
                        cw_disc_emit_state = true;
                    }
                }
            }
        }

        if let Some(old_cs) = cw_disc_old_peer {
            self.phy.lock().unwrap().clear_peer_entries(&old_cs);
        }
        if cw_disc_emit_state {
            self.emit_state();
        }
        for (rec, exp) in wait_logs {
            self.log_tx_item(&rec, exp);
        }
        let had_drops = !drops.is_empty();
        for (item, drop_st, reason) in drops {
            self.drop_pending_item(item, drop_st, &reason, now);
        }
        if had_drops {
            self.emit_status();
        }
    }

    fn check_tx_allowed(
        &self,
        tx_kind: &str,
        gear_id: GearId,
        carrier_hz: f64,
        stream_id: Option<u8>,
        is_interrogation_reply: bool,
    ) -> TxPolicyDecision {
        let dial_hz = self.backend.get_dial_freq_hz();
        let has_live_cat = self.backend.has_live_cat_freq();
        let (unattended, narrow_locked, profile, enforce_bandplan) = {
            let st = self.state.lock().unwrap();
            (
                st.unattended,
                st.narrow_locked,
                st.profile.clone(),
                st.enforce_bandplan,
            )
        };
        let dec = evaluate_tx_policy_with_profile(
            &profile,
            enforce_bandplan,
            TxPolicyInput {
                unattended,
                narrow_locked,
                dial_hz,
                has_live_cat,
                gear: gear_id,
                carrier_hz,
                tx_kind,
                stream_id,
                is_interrogation_reply,
            },
        );
        if !dec.allowed {
            self.state.lock().unwrap().regulatory_blocks += 1;
            self.trace(&format!("[REGULATORY] {}", dec.reason));
            if let Some(logger) = &self.logger {
                let mut m = JsonMap::new();
                m.insert("tx_kind".to_owned(), json!(tx_kind));
                m.insert("gear".to_owned(), json!(gear_id.as_str()));
                m.insert("carrier_hz".to_owned(), json!(round1(carrier_hz)));
                m.insert("dial_freq_hz".to_owned(), json!(dial_hz));
                m.insert("reason".to_owned(), json!(dec.reason));
                logger.log_event("regulatory_block", m);
            }
        }
        dec
    }

    #[allow(clippy::too_many_arguments)]
    fn transmit_wire<F>(
        &self,
        wire_bytes: &[u8],
        gear_id: GearId,
        seq_num: u16,
        rv: u8,
        explicit_id: bool,
        label: &str,
        mut carrier_hz: f64,
        stream_id: Option<u8>,
        force_interrogation_reply: bool,
        pre_tx_gate: Option<F>,
    ) -> bool
    where
        F: FnOnce() -> bool,
    {
        if !gear_id.is_narrow() {
            carrier_hz = USB_CARRIER_HZ as f64;
        }
        let lbl = label.to_ascii_uppercase();
        let tx_kind = lbl.to_ascii_lowercase();
        let (is_reply, local_call) = {
            let st = self.state.lock().unwrap();
            let rep = force_interrogation_reply
                || match lbl.as_str() {
                    "CONN_ACK" | "CONN_BUSY" | "SACK" => true,
                    "DATA" | "DATA_BURST" | "DISCONNECT" | "STREAM_RESUME" | "QSY_REQ"
                    | "QSY_ACK" => st.connect_originator == "remote",
                    "ID_FRAME" => {
                        let now_id = self.clock.now();
                        st.connect_originator == "remote"
                            || st
                                .last_interrogation_mono
                                .is_some_and(|t| now_id.saturating_duration_since(t).as_secs_f64() <= 600.0)
                    }
                    _ => false,
                };
            (rep, st.local_addr.format_call())
        };
        let eff_stream_id = stream_id.or_else(|| {
            if wire_bytes.len() >= 4 && matches!(lbl.as_str(), "DATA" | "DATA_BURST" | "DGRAM") {
                Some(wire_bytes[3])
            } else {
                None
            }
        });
        let dec = self.check_tx_allowed(&tx_kind, gear_id, carrier_hz, eff_stream_id, is_reply);
        if !dec.allowed {
            return false;
        }

        let tx_res = {
            let phy = self.phy.lock().unwrap();
            match phy.encode_harq_burst(
                wire_bytes,
                gear_id,
                &local_call,
                seq_num,
                rv,
                carrier_hz,
                DEFAULT_PEAK_DBFS,
            ) {
                Ok(r) => r,
                Err(e) => {
                    self.trace(&format!("[TX] Encode error for {label}: {e}"));
                    return false;
                }
            }
        };

        if self.state.lock().unwrap().tx_hold || self.stopping.load(Ordering::SeqCst) {
            return false;
        }
        // Half-duplex RX-to-TX turnaround guard on real soundcard rigs:
        // let the peer finish its post-TX tail + PTT drop + RX unmute before our preamble hits
        // the air (measured from burst arrival so LDPC encode time overlaps with the wait).
        if !self.wait_rx_turnaround_guard() {
            return false;
        }
        let had_gate = pre_tx_gate.is_some();
        if let Some(gate) = pre_tx_gate {
            if !gate() {
                return false;
            }
        }
        if self.state.lock().unwrap().tx_hold || self.stopping.load(Ordering::SeqCst) {
            return false;
        }
        // fix10: Close any BUSY hold now, as LBT-cleared sending starts, so "TX hold ended" does
        // not count the blocking TX air time as held (including DATA/DATA_BURST/CONNECT).
        if had_gate || matches!(label, "DATA" | "DATA_BURST" | "CONNECT") {
            self.track_busy_hold(self.clock.now(), false);
        }

        let slot_s = if (carrier_hz - USB_CARRIER_HZ as f64).abs() > 1.0 {
            format!(" @{carrier_hz:.0}Hz")
        } else {
            String::new()
        };
        self.trace(&format!(
            "[TX] {label} seq={seq_num} gear={} rv={rv}{slot_s} ({} B, {:.2}s)",
            gear_id.as_str(),
            wire_bytes.len(),
            tx_res.duration_sec
        ));
        if let Some(logger) = &self.logger {
            let mut m = JsonMap::new();
            m.insert("ftype".to_owned(), json!(label));
            m.insert("seq".to_owned(), json!(seq_num));
            m.insert("gear".to_owned(), json!(gear_id.as_str()));
            m.insert("rv".to_owned(), json!(rv));
            m.insert("carrier_hz".to_owned(), json!(round1(carrier_hz)));
            m.insert("wire_bytes".to_owned(), json!(wire_bytes.len()));
            m.insert("dur_sec".to_owned(), json!(round3(tx_res.duration_sec)));
            logger.log_event("tx", m);
        }

        self.emit_ptt(true);
        self.backend.transmit(&tx_res.baseband_iq, &tx_res.usb_audio);
        self.emit_ptt(false);

        let was_aborted = self.account_tx(explicit_id);
        if !was_aborted {
            let mut st = self.state.lock().unwrap();
            st.bytes_tx_wire += wire_bytes.len() as u64;
            if rv > 0 {
                st.harq_repairs_tx += 1;
            }
        }
        self.emit_status();
        !was_aborted
    }

    fn account_tx(&self, explicit_id: bool) -> bool {
        let was_aborted = self.backend.was_tx_aborted();
        if !was_aborted {
            let mut st = self.state.lock().unwrap();
            st.frames_tx += 1;
            if matches!(
                st.link_state,
                LinkState::Connecting | LinkState::Connected | LinkState::Disconnecting
            ) {
                st.session_had_tx = true;
            }
            st.id_tracker.record_tx(self.clock.now(), explicit_id);
            return false;
        }
        let keyed = self.backend.was_tx_keyed();
        if keyed {
            let mut st = self.state.lock().unwrap();
            if matches!(
                st.link_state,
                LinkState::Connecting | LinkState::Connected | LinkState::Disconnecting
            ) {
                st.session_had_tx = true;
            }
            st.id_tracker.record_tx(self.clock.now(), false);
        }
        true
    }

    fn transmit_cw_id(&self, reason: &str, text: &str) -> bool {
        let (unattended, wpm, tone_hz) = {
            let st = self.state.lock().unwrap();
            if self.stopping.load(Ordering::SeqCst) || st.tx_hold || st.calibrating_tx {
                return false;
            }
            (st.unattended, st.cw_id_wpm, st.cw_id_tone_hz)
        };
        if unattended {
            let dial_hz = self.backend.get_dial_freq_hz();
            if !self.backend.has_live_cat_freq() || dial_hz.is_none_or(|d| d <= 0.0) {
                self.state.lock().unwrap().regulatory_blocks += 1;
                self.trace(
                    "[REGULATORY] CW ID blocked in --unattended mode: live CAT dial frequency is unknown.",
                );
                return false;
            }
        }
        let params = CwAudioParams {
            fs_hz: AUDIO_FS_HZ as f64,
            tone_hz,
            wpm,
            ..Default::default()
        };
        let cw_audio = match generate_cw_audio(text, params) {
            Ok(a) => a,
            Err(e) => {
                self.trace(&format!("[ID] CW ID synthesis failed for {text:?}: {e}"));
                return false;
            }
        };
        self.trace(&format!(
            "[ID] Sending CW ID '{text}' ({wpm:.0} WPM @ {tone_hz:.0} Hz, reason={reason})"
        ));
        self.emit_ptt(true);
        let completed = self.backend.transmit_cw(&cw_audio);
        self.emit_ptt(false);

        if completed {
            {
                let mut st = self.state.lock().unwrap();
                st.id_tracker.record_id_sent(self.clock.now());
                st.cw_id_tx_count += 1;
            }
            if let Some(logger) = &self.logger {
                let mut m = JsonMap::new();
                m.insert("text".to_owned(), json!(text));
                m.insert("reason".to_owned(), json!(reason));
                m.insert("wpm".to_owned(), json!(round1(wpm)));
                m.insert("tone_hz".to_owned(), json!(round1(tone_hz)));
                m.insert(
                    "duration_sec".to_owned(),
                    json!(round2(cw_audio.len() as f64 / AUDIO_FS_HZ as f64)),
                );
                logger.log_event("cw_id_tx", m);
            }
        } else if self.backend.was_tx_keyed() {
            self.state
                .lock()
                .unwrap()
                .id_tracker
                .record_tx(self.clock.now(), false);
        }
        self.emit_status();
        completed
    }

    fn transmit_beacon<F>(&self, bcn: &PendingBeacon, pre_tx_gate: Option<F>) -> bool
    where
        F: FnOnce() -> bool,
    {
        let bcn_gear = if bcn.narrow_mode { GearId::G0 } else { GearId::G1 };
        let eff_carrier = if bcn.narrow_mode {
            bcn.carrier_hz
        } else {
            USB_CARRIER_HZ as f64
        };
        let dec = self.check_tx_allowed("beacon", bcn_gear, eff_carrier, None, false);
        if !dec.allowed {
            return false;
        }
        let local_call = self.state.lock().unwrap().local_addr.format_call();
        let tx_res = {
            let phy = self.phy.lock().unwrap();
            match phy.encode_beacon(
                &local_call,
                &bcn.grid,
                bcn.pwr_dbm,
                bcn.caps,
                bcn.seq_num,
                bcn.narrow_mode,
                eff_carrier,
                DEFAULT_PEAK_DBFS,
            ) {
                Ok(r) => r,
                Err(e) => {
                    self.trace(&format!("[TX] Beacon encode error: {e}"));
                    return false;
                }
            }
        };
        if self.state.lock().unwrap().tx_hold || self.stopping.load(Ordering::SeqCst) {
            return false;
        }
        if !self.wait_rx_turnaround_guard() {
            return false;
        }
        let had_gate = pre_tx_gate.is_some();
        if let Some(gate) = pre_tx_gate {
            if !gate() {
                return false;
            }
        }
        if self.state.lock().unwrap().tx_hold || self.stopping.load(Ordering::SeqCst) {
            return false;
        }
        // fix10: Close any BUSY hold now, as gated sending starts, so "TX hold ended" does not
        // count the blocking TX air time as held.
        if had_gate {
            self.track_busy_hold(self.clock.now(), false);
        }

        let mode_s = if bcn.narrow_mode {
            "G0/500Hz"
        } else {
            "G1/Wide"
        };
        let grid_s = if bcn.grid.is_empty() { "-" } else { &bcn.grid };
        self.trace(&format!(
            "[TX] BEACON seq={} {mode_s} @{eff_carrier:.0}Hz grid={grid_s} pwr={}dBm ({:.2}s)",
            bcn.seq_num, bcn.pwr_dbm, tx_res.duration_sec
        ));
        if let Some(logger) = &self.logger {
            let mut m = JsonMap::new();
            m.insert("ftype".to_owned(), json!("BEACON"));
            m.insert("seq".to_owned(), json!(bcn.seq_num));
            m.insert("gear".to_owned(), json!(tx_res.header.gear_id.as_str()));
            m.insert("carrier_hz".to_owned(), json!(round1(eff_carrier)));
            m.insert("grid".to_owned(), json!(bcn.grid));
            m.insert("pwr_dbm".to_owned(), json!(bcn.pwr_dbm));
            m.insert("caps".to_owned(), json!(bcn.caps));
            m.insert("dur_sec".to_owned(), json!(round3(tx_res.duration_sec)));
            logger.log_event("tx", m);
        }
        self.emit_ptt(true);
        self.backend.transmit(&tx_res.baseband_iq, &tx_res.usb_audio);
        self.emit_ptt(false);

        let was_aborted = self.account_tx(true);
        self.emit_status();
        !was_aborted
    }

    fn record_tx_quality(&self, peer_evm: Option<f64>, gear: GearId, peer: &str) {
        let valid_wide_evm = gear.is_wide()
            && peer_evm.is_some_and(|e| e.is_finite() && -64.0 < e && e < 0.0);
        let newly_confirmed = self.tx_quality.record(peer_evm, gear, Some(peer));
        if !valid_wide_evm && !newly_confirmed {
            return;
        }
        let st = self.tx_quality.status();
        let best_evm_f64 = st.best_evm_db.map(|v| (f64::from(v) * 10.0).round() / 10.0);
        let cat = self.backend.cat_status();
        let dial_hz = self.backend.cached_dial_freq_hz();
        if let Some(logger) = &self.logger {
            if let Some(evm) = peer_evm.filter(|_| valid_wide_evm) {
                let mut m = JsonMap::new();
                m.insert("peer".to_owned(), json!(peer));
                m.insert("gear".to_owned(), json!(gear.as_str()));
                m.insert("evm_db".to_owned(), json!((evm * 10.0).round() / 10.0));
                m.insert("best_evm_db".to_owned(), json!(best_evm_f64));
                m.insert("reports".to_owned(), json!(st.reports));
                m.insert("state".to_owned(), json!(st.state));
                m.insert("cat_rig_model".to_owned(), json!(cat.cat_rig_model));
                m.insert("cat_rig_name".to_owned(), json!(cat.cat_rig_name));
                m.insert(
                    "dial_freq_hz".to_owned(),
                    json!(dial_hz.map(|f| f.round() as i64)),
                );
                logger.log_event("tx_check_report", m);
            }
        }
        if newly_confirmed {
            self.trace(&format!(
                "[TX-CHECK] Transmitter confirmed clean: {peer} measured {:?} dB EVM on {} (splatter about -31.5 dBc or better)",
                best_evm_f64,
                gear.as_str()
            ));
            if let Some(logger) = &self.logger {
                let mut m = JsonMap::new();
                m.insert("peer".to_owned(), json!(peer));
                m.insert("gear".to_owned(), json!(gear.as_str()));
                m.insert("evm_db".to_owned(), json!(best_evm_f64));
                m.insert("reports".to_owned(), json!(st.reports));
                m.insert("cat_rig_model".to_owned(), json!(cat.cat_rig_model));
                m.insert("cat_rig_name".to_owned(), json!(cat.cat_rig_name));
                m.insert(
                    "dial_freq_hz".to_owned(),
                    json!(dial_hz.map(|f| f.round() as i64)),
                );
                logger.log_event("tx_check_confirmed", m);
            }
        }
    }

    /// Wait out any remaining real-radio RX-to-TX turnaround guard (0 ms on simulated/UDP backends).
    /// Returns `false` if aborted by TX Hold or shutdown while waiting.
    fn wait_rx_turnaround_guard(&self) -> bool {
        let guard = self.backend.rx_turnaround_guard();
        if guard.is_zero() {
            return true;
        }
        let last_rx = self.state.lock().unwrap().last_rx_burst_mono;
        if let Some(rx_t) = last_rx {
            let target = rx_t + guard;
            while self.clock.now() < target {
                if self.state.lock().unwrap().tx_hold || self.stopping.load(Ordering::SeqCst) {
                    return false;
                }
                let rem = target.saturating_duration_since(self.clock.now());
                self.clock.sleep(rem.min(Duration::from_millis(20)));
            }
        }
        !(self.state.lock().unwrap().tx_hold || self.stopping.load(Ordering::SeqCst))
    }

    #[allow(clippy::too_many_arguments)]
    fn send_sack(
        &self,
        dst: CallsignAddress,
        ack_seq: u16,
        ok: bool,
        next_rv: u8,
        rx_res: &HarqRxResult,
        reply_narrow: Option<bool>,
        carrier_hz: f64,
        session_id: u16,
        ack_bitmap: Option<u16>,
        sub_count: u8,
        force_robust: bool,
        expect_peer_followup: bool,
    ) {
        let dial_hz = self.backend.cached_dial_freq_hz();
        let mut st = self.state.lock().unwrap();
        let use_narrow = reply_narrow.unwrap_or(st.narrow_only);
        let heard_narrow = rx_res.header.as_ref().is_some_and(|h| h.narrow_mode);
        let g2_idx = st.acm.index_of(GearId::G2);
        let fast_ok = ok
            && !force_robust
            && rx_res.est_snr_db >= 8.0
            && g2_idx.is_some_and(|i| st.acm.max_idx >= i && st.acm.current_idx >= i)
            && !heard_narrow;
        let wide_reply = if fast_ok { GearId::G2 } else { st.control_gear };
        let (mut ack_gear, rec_gear) = st.reply_and_rec_gear_locked(rx_res, use_narrow, wide_reply);
        let rec_gear = st.rec_gear_for_peer_locked(rec_gear, use_narrow);
        let sess_bound = session_id != 0
            || (st.link_state == LinkState::Connected && st.peer_addr.as_ref() == Some(&dst));
        // Asymmetric HF path optimization: if the incoming peer burst was weak/narrow (G0/N1)
        // but our OWN outbound path toward this peer has proven wide G1+ (or N1) headroom via
        // peer SACKs, send our SACK at G1 (1.09 s) or N1 (2.7 s) instead of burning 7.94 s on G0.
        let now = self.clock.now();
        let fresh_outbound = st.outbound_report_at.is_some_and(|t| {
            now.saturating_duration_since(t).as_secs_f64() <= SACK_UPGRADE_MAX_REPORT_AGE_SEC
                && st.sack_upgrade_blocked_at.is_none_or(|b| t > b)
        });
        if sess_bound && ok && !force_robust && !use_narrow && fresh_outbound {
            if let Some(out_snr) = st.acm.snr_ewma_db {
                let out_gear = st.acm.current_gear().gear_id;
                if matches!(ack_gear, GearId::G0 | GearId::N1) {
                    if rx_res.delay_spread_ms < 2.25 && out_gear.is_wide() && out_snr >= 3.0 {
                        ack_gear = st.control_gear;
                    } else if ack_gear == GearId::G0 && out_gear == GearId::N1 && out_snr >= -1.5 {
                        ack_gear = GearId::N1;
                    }
                }
            }
        } else if force_robust && heard_narrow {
            // Peer re-sent a duplicate narrow frame (our previous SACK was lost): step strictly
            // down from whatever faster SACK gear we tried last so the link recovers in 1 over,
            // and stop upgrading SACKs until the peer reports on our outbound path again.
            if let Some(prev_g) = st.last_sent_sack.as_ref().map(|ls| ls.gear_id) {
                if prev_g != GearId::G0 {
                    st.sack_upgrade_blocked_at = Some(now);
                }
                if prev_g.is_wide() && ack_gear.is_wide() {
                    ack_gear = if rx_res.est_snr_db >= NARROW_EST_SNR_FOR_N1_DB {
                        GearId::N1
                    } else {
                        GearId::G0
                    };
                } else if prev_g == GearId::N1 && ack_gear == GearId::N1 {
                    ack_gear = GearId::G0;
                }
            }
        }

        let mut meta = vec![
            cbor_kv("ack_seq", CborValue::Integer((ack_seq as i64).into())),
            cbor_kv("ok", CborValue::Bool(ok)),
            cbor_kv("next_rv", CborValue::Integer((next_rv as i64).into())),
            cbor_kv("sub_count", CborValue::Integer((sub_count as i64).into())),
            cbor_kv("snr", CborValue::Float(round1(rx_res.est_snr_db))),
            cbor_kv("evm", CborValue::Float(round1(rx_res.evm_db))),
            cbor_kv("rec_gear", CborValue::Text(rec_gear.as_str().to_owned())),
        ];
        if let Some(bm) = ack_bitmap {
            meta.push(cbor_kv("ack_bitmap", CborValue::Integer((bm as i64).into())));
        }
        let seq = st.alloc_seq();
        let mut sack = L2Frame::new(FrameType::Sack, st.session_local_addr(), dst.clone());
        sack.seq = seq;
        sack.session_id = session_id;
        sack.flags = FrameFlags {
            narrow: use_narrow,
            ..Default::default()
        }
        .to_u8();
        sack.meta = meta;
        if sess_bound {
            st.last_sent_sack = Some(LastSentSack {
                sack_seq: seq,
                frame: sack.clone(),
                carrier_hz,
                sess_bound,
                gear_id: ack_gear,
                retried: false,
            });
        }
        st.queue_control_tx_locked(sack, ack_gear, carrier_hz, sess_bound, dial_hz);
        if sess_bound && (!ok || expect_peer_followup) {
            if let Some(last) = st.pending_control_tx.last_mut() {
                last.expect_peer_followup = true;
            }
        }
    }

    fn maybe_reply_stale_disconnect_locked(
        st: &mut EngineState,
        now: MonoTime,
        frame: &L2Frame,
        rx: &HarqRxResult,
        pkt: &RxBurstPacket,
        dial_hz: Option<f64>,
    ) -> Option<String> {
        if st.link_state != LinkState::Idle
            || st.tx_hold
            || !st.accept_inbound_connects
            || frame.session_id == 0
        {
            return None;
        }
        let (peer_str, disc_sid, disc_mono) = st.last_disconnected_session.clone()?;
        if now.saturating_duration_since(disc_mono).as_secs_f64() > 120.0 {
            st.last_disconnected_session = None;
            return None;
        }
        if frame.src.format_call() != peer_str || frame.session_id != disc_sid {
            return None;
        }
        if st
            .stale_disc_reply_mono
            .is_some_and(|t| now.saturating_duration_since(t).as_secs_f64() < 6.0)
        {
            return None;
        }
        st.stale_disc_reply_mono = Some(now);
        let heard_narrow = rx.header.as_ref().is_some_and(|h| h.narrow_mode);
        let use_narrow = heard_narrow || st.narrow_only || st.narrow_locked;
        let (reply_gear, _) = st.reply_and_rec_gear_locked(rx, use_narrow, st.control_gear);
        let reply_slot = if heard_narrow {
            pkt.carrier_hz
        } else {
            USB_CARRIER_HZ as f64
        };
        let seq = st.alloc_seq();
        let mut disc = L2Frame::new(FrameType::Disconnect, st.local_addr.clone(), frame.src.clone());
        disc.seq = seq;
        disc.session_id = disc_sid;
        disc.flags = FrameFlags {
            eot_id: true,
            narrow: use_narrow,
            ..Default::default()
        }
        .to_u8();
        disc.meta = vec![cbor_kv(
            "id",
            CborValue::Text(format!("DE {} SK", st.local_addr.format_call())),
        )];
        st.queue_control_tx_with_reply_locked(disc, reply_gear, reply_slot, false, true, dial_hz);
        Some(format!(
            "[L2] Stale DATA from recently disconnected {peer_str} (sid=0x{disc_sid:04x}) — re-sending DISCONNECT ({})",
            reply_gear.as_str()
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn record_heard_and_spot(
        &self,
        src_call: &str,
        rx: &HarqRxResult,
        pkt: &RxBurstPacket,
        ftype_name: &str,
        dst_str: &str,
        grid: &str,
        pwr_dbm: Option<u8>,
        caps: u8,
        stream_id: Option<u8>,
        emit_spot: bool,
    ) -> JsonValue {
        let now_mono = self.clock.now();
        let now_utc = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let dial_hz = self.backend.get_dial_freq_hz();
        let carrier_hz = pkt.carrier_hz;
        let rf_freq_hz = dial_hz.and_then(|d| {
            if d > 0.0 {
                Some(d + carrier_hz + rx.total_cfo_hz)
            } else {
                None
            }
        });
        let heard_narrow = rx.header.as_ref().is_some_and(|h| h.narrow_mode);
        let wide_est = if heard_narrow {
            rx.est_snr_db - NARROW_SNR_OFFSET_DB
        } else {
            rx.est_snr_db
        };
        let wide_evm = if heard_narrow {
            rx.evm_db + NARROW_SNR_OFFSET_DB
        } else {
            rx.evm_db
        };
        let narrow_est = if heard_narrow {
            rx.est_snr_db
        } else {
            rx.est_snr_db + NARROW_SNR_OFFSET_DB
        };
        let narrow_evm = if heard_narrow {
            rx.evm_db
        } else {
            rx.evm_db - NARROW_SNR_OFFSET_DB
        };
        let gear_id = rx.header.as_ref().map_or(GearId::G0, |h| h.gear_id);
        let cs_key = src_call.trim().to_ascii_uppercase();

        let local_call = {
            let mut st = self.state.lock().unwrap();
            let rec_wide = if !st.narrow_only {
                st.acm.recommend_gear_for_channel(
                    wide_est,
                    Some(wide_evm),
                    rx.delay_spread_ms,
                    rx.doppler_coherence,
                )
            } else {
                GearId::G2
            };
            let rec_narrow =
                recommend_narrow_gear_for_channel(narrow_est, Some(narrow_evm), rx.delay_spread_ms);
            let prev = st.heard.get(&cs_key).cloned();
            st.heard.insert(
                cs_key.clone(),
                HeardStation {
                    callsign: cs_key.clone(),
                    last_seen_utc: now_utc.clone(),
                    last_seen_mono: now_mono,
                    snr_db: rx.est_snr_db,
                    evm_db: rx.evm_db,
                    cfo_hz: rx.total_cfo_hz,
                    carrier_hz,
                    rf_freq_hz,
                    gear_id,
                    rec_wide_gear: rec_wide,
                    rec_narrow_gear: rec_narrow,
                    delay_spread_ms: rx.delay_spread_ms,
                    doppler_coherence: rx.doppler_coherence,
                    grid: if !grid.is_empty() {
                        grid.to_owned()
                    } else {
                        prev.as_ref().map(|p| p.grid.clone()).unwrap_or_default()
                    },
                    pwr_dbm: pwr_dbm.or_else(|| prev.as_ref().and_then(|p| p.pwr_dbm)),
                    caps: if caps != 0 {
                        caps
                    } else {
                        prev.as_ref().map_or(0, |p| p.caps)
                    },
                    last_ftype: ftype_name.to_owned(),
                    last_dst: dst_str.to_owned(),
                    rx_count: prev.as_ref().map_or(1, |p| p.rx_count + 1),
                },
            );
            st.heard
                .retain(|_, h| now_mono.saturating_duration_since(h.last_seen_mono).as_secs_f64() <= HEARD_TTL_SEC);
            while st.heard.len() > MAX_HEARD_STATIONS {
                if let Some(oldest_key) = st
                    .heard
                    .iter()
                    .min_by_key(|(_, h)| h.last_seen_mono)
                    .map(|(k, _)| k.clone())
                {
                    st.heard.remove(&oldest_key);
                } else {
                    break;
                }
            }
            st.local_addr.format_call()
        };

        let spot = json!({
            "ts_utc": now_utc,
            "rx_call": local_call,
            "src": cs_key,
            "dst": dst_str,
            "ftype": ftype_name,
            "stream_id": stream_id,
            "gear": gear_id.as_str(),
            "mode": if heard_narrow { "OHF500" } else { "OHF2800" },
            "rf_freq_hz": rf_freq_hz.map(round1),
            "dial_freq_hz": dial_hz.map(round1),
            "carrier_hz": round1(carrier_hz),
            "cfo_hz": round2(rx.total_cfo_hz),
            "snr_db": round2(rx.est_snr_db),
            "evm_db": round2(rx.evm_db),
            "delay_spread_ms": round3(rx.delay_spread_ms),
            "coherence": round3(rx.doppler_coherence),
            "tx_grid": grid,
            "tx_pwr_dbm": pwr_dbm,
            "caps": caps,
        });

        let (spot_cb, telem_cb) = {
            let cbs = self.callbacks.lock().unwrap();
            (cbs.on_spot_rx.clone(), cbs.on_burst_telemetry.clone())
        };
        if emit_spot {
            if let Some(f) = spot_cb {
                f(spot.clone());
            }
        }
        if let Some(f) = telem_cb {
            f(rx.clone(), spot.clone());
        }
        spot
    }

    fn run_tick(&self, rx_timeout: Duration) {
        self.check_busy_context();
        let now = self.clock.now();
        let held = self.is_tx_held();
        self.track_busy_hold(now, held);
        self.service_tx_queue(now, held);

        // 1. Process incoming RF bursts first
        if let Some(pkt) = self.backend.receive(rx_timeout) {
            self.handle_rx_packet(pkt);
        }

        self.service_tx_queue(self.clock.now(), self.is_tx_held());
        self.service_qsy_timers(self.clock.now());
        self.service_abort_retries(self.clock.now());

        // Operator TX Hold or active live calibration: normal L2 TX must not key concurrently.
        {
            let st = self.state.lock().unwrap();
            if st.tx_hold || st.calibrating_tx {
                return;
            }
        }

        // 2. Enforce § 97.119 periodic 10-minute ID timer (active links only — never key up while IDLE)
        let now = self.clock.now();
        {
            let dial_hz = self.backend.cached_dial_freq_hz();
            let mut st = self.state.lock().unwrap();
            let retry_ok = st.id_retry_after.is_none_or(|t| now >= t);
            let link_active = matches!(st.link_state, LinkState::Connecting | LinkState::Connected);
            if link_active && st.id_tracker.id_due_periodic(now) && retry_ok {
                if st.cw_id_enabled {
                    if st.pending_cw_id.is_none() {
                        st.queue_cw_id_locked(now, "periodic", "", 0.0, 30.0);
                    }
                } else if !st
                    .pending_control_tx
                    .iter()
                    .any(|c| c.frame.ftype == FrameType::IdFrame)
                {
                    let dst = st
                        .peer_addr
                        .clone()
                        .unwrap_or_else(|| CallsignAddress::parse("CQ").unwrap());
                    let seq = st.alloc_seq();
                    let mut frame = L2Frame::new(FrameType::IdFrame, st.local_addr.clone(), dst);
                    frame.seq = seq;
                    frame.session_id = if st.link_state == LinkState::Connected {
                        st.session_id
                    } else {
                        0
                    };
                    frame.flags = FrameFlags {
                        eot_id: true,
                        ..Default::default()
                    }
                    .to_u8();
                    frame.meta = vec![cbor_kv(
                        "id",
                        CborValue::Text(format!("DE {} OPEN-HF-2800", st.local_addr.format_call())),
                    )];
                    let ctrl_g = st.control_gear;
                    let c_hz = st.session_carrier_hz;
                    let s_bound = st.link_state == LinkState::Connected;
                    let id = st.queue_control_tx_with_reply_locked(frame, ctrl_g, c_hz, s_bound, false, dial_hz);
                    if let Some(item) = st.pending_control_tx.iter_mut().find(|c| c.id == id) {
                        item.is_periodic_id = true;
                    }
                }
            }
        }

        // 3. Drain immediate control frames
        let ctrl_cand = {
            let held_now = self.is_tx_held();
            let st = self.state.lock().unwrap();
            st.pending_control_tx
                .iter()
                .find(|c| {
                    if c.session_bound {
                        !self
                            .backend
                            .is_burst_active_near(c.carrier_hz, c.gear_id.is_narrow())
                    } else {
                        !held_now
                    }
                })
                .cloned()
        };
        if let Some(ctrl_item) = ctrl_cand {
            let frm = ctrl_item.frame.clone();
            let g = ctrl_item.gear_id;
            let c_hz = ctrl_item.carrier_hz;
            let item_id = ctrl_item.id;
            let session_bound = ctrl_item.session_bound;
            let expect_peer_followup = ctrl_item.expect_peer_followup;
            let ends_disconnect = ctrl_item.ends_disconnect;
            let is_id = matches!(
                frm.ftype,
                FrameType::IdFrame
                    | FrameType::Disconnect
                    | FrameType::Connect
                    | FrameType::ConnAck
                    | FrameType::ConnBusy
            );

            let gate_passed = Arc::new(AtomicBool::new(false));
            let held_or_gone = Arc::new(AtomicBool::new(false));
            let gp = Arc::clone(&gate_passed);
            let hog = Arc::clone(&held_or_gone);

            let wire = pack_l2_frame(&frm).unwrap_or_default();
            let sent_ctrl = self.transmit_wire(
                &wire,
                g,
                frm.seq,
                0,
                is_id,
                ftype_name(frm.ftype),
                c_hz,
                None,
                ctrl_item.is_interrogation_reply,
                Some(|| {
                    let h = self.is_tx_held();
                    self.service_tx_queue(self.clock.now(), h);
                    let mut st = self.state.lock().unwrap();
                    let Some(pos) = st.pending_control_tx.iter().position(|c| c.id == item_id) else {
                        hog.store(true, Ordering::SeqCst);
                        return false;
                    };
                    if self.stopping.load(Ordering::SeqCst)
                        || st.tx_hold
                        || if session_bound {
                            self.backend
                                .is_burst_active_near(c_hz, g.is_narrow())
                        } else {
                            h
                        }
                    {
                        hog.store(true, Ordering::SeqCst);
                        return false;
                    }
                    st.pending_control_tx.remove(pos);
                    st.tx_event_seq += 1;
                    gp.store(true, Ordering::SeqCst);
                    true
                }),
            );

            let passed = gate_passed.load(Ordering::SeqCst);
            let deferred = held_or_gone.load(Ordering::SeqCst);
            let tx_hold_now = self.state.lock().unwrap().tx_hold;
            let stopping_now = self.stopping.load(Ordering::SeqCst);
            let held_mid_encode = !sent_ctrl && !deferred && (tx_hold_now || stopping_now);

            if held_mid_encode && passed && !stopping_now {
                let mut st = self.state.lock().unwrap();
                if !st.pending_control_tx.iter().any(|c| c.id == item_id) {
                    st.pending_control_tx.insert(0, ctrl_item);
                    st.tx_event_seq += 1;
                }
            } else if !passed && !deferred && !held_mid_encode {
                let mut st = self.state.lock().unwrap();
                if let Some(pos) = st.pending_control_tx.iter().position(|c| c.id == item_id) {
                    st.pending_control_tx.remove(pos);
                    st.tx_event_seq += 1;
                }
            }

            if sent_ctrl && frm.ftype == FrameType::Sack && expect_peer_followup {
                let y = self.backend.post_sack_yield();
                if !y.is_zero() {
                    self.state.lock().unwrap().sack_yield_until = Some(self.clock.now() + y);
                }
            }

            if !sent_ctrl && frm.ftype == FrameType::IdFrame && !tx_hold_now {
                self.state.lock().unwrap().id_retry_after =
                    Some(self.clock.now() + Duration::from_secs_f64(5.0));
            }

            if sent_ctrl && frm.ftype == FrameType::QsyAck {
                self.maybe_complete_qsy_tune_after_accept(item_id);
            }
            if sent_ctrl && frm.ftype == FrameType::QsyReq {
                let req_qid = unpack_qsy_req_meta(&frm.meta).ok().map(|p| p.qid);
                let now_req = self.clock.now();
                self.state
                    .lock()
                    .unwrap()
                    .rearm_qsy_proposal_after_req_tx_locked(req_qid, now_req);
            }

            if (frm.ftype == FrameType::Disconnect || ends_disconnect)
                && !held_mid_encode
                && (passed || !deferred)
            {
                let now_disc = self.clock.now();
                let (emit_s, old_p) = {
                    let mut st = self.state.lock().unwrap();
                    if st.link_state == LinkState::Disconnecting {
                        if frm.ftype == FrameType::Disconnect
                            && st.cw_id_enabled
                            && sent_ctrl
                            && !stopping_now
                            && !st.tx_hold
                        {
                            let op = st.reset_session_state_locked(false);
                            st.purge_session_control_tx_locked();
                            st.peer_addr = None;
                            st.active_called_addr = None;
                            st.connect_originator.clear();
                            st.session_carrier_hz = USB_CARRIER_HZ as f64;
                            st.queue_cw_id_locked(now_disc, "disconnect", "", 0.0, DISCONNECT_MAX_HOLD_SEC);
                            // Hold Disconnecting until the EOT CW ID completes so shared-radio hosts
                            // (e.g. linbpq) do not see DISCONNECTED while PTT is still about to key.
                            (false, op)
                        } else {
                            let op = st.finish_disconnect_to_idle_locked();
                            (true, op)
                        }
                    } else {
                        (false, None)
                    }
                };
                if let Some(old_cs) = old_p {
                    self.phy.lock().unwrap().clear_peer_entries(&old_cs);
                }
                if emit_s {
                    self.emit_state();
                }
            }
            return;
        }

        // 3a. Drain queued audio CW ID
        let (cw_job, cw_expired_emit, cw_expired_old_p): (Option<PendingCwId>, bool, Option<String>) = {
            let now_cw = self.clock.now();
            let burst_cw = self.session_burst_active();
            let mut st = self.state.lock().unwrap();
            if let Some(cw) = st.pending_cw_id.clone() {
                if now_cw > cw.expires {
                    let is_disc_cw = cw.ends_disconnect;
                    st.pending_cw_id = None;
                    if is_disc_cw && st.link_state == LinkState::Disconnecting {
                        (None, true, st.finish_disconnect_to_idle_locked())
                    } else {
                        (None, false, None)
                    }
                } else if now_cw >= cw.not_before && (cw.reason != "peer_disconnect" || !burst_cw) {
                    st.pending_cw_id = None;
                    (Some(cw), false, None)
                } else {
                    (None, false, None)
                }
            } else {
                (None, false, None)
            }
        };
        if let Some(old_cs) = cw_expired_old_p {
            self.phy.lock().unwrap().clear_peer_entries(&old_cs);
        }
        if cw_expired_emit {
            self.emit_state();
        }
        if let Some(cw) = cw_job {
            let sent_cw = self.transmit_cw_id(&cw.reason, &cw.text);
            if !sent_cw && cw.reason == "periodic" && !self.state.lock().unwrap().tx_hold {
                self.state.lock().unwrap().id_retry_after =
                    Some(self.clock.now() + Duration::from_secs_f64(5.0));
            }
            if cw.ends_disconnect {
                let (emit_s, old_p) = {
                    let mut st = self.state.lock().unwrap();
                    if st.link_state == LinkState::Disconnecting {
                        (true, st.finish_disconnect_to_idle_locked())
                    } else {
                        (false, None)
                    }
                };
                if let Some(old_cs) = old_p {
                    self.phy.lock().unwrap().clear_peer_entries(&old_cs);
                }
                if emit_s {
                    self.emit_state();
                }
            }
            return;
        }

        // 3b. Dead-peer watchdog while channel is continuously busy (#5)
        {
            let now = self.clock.now();
            let held_now = self.is_tx_held();
            let conn_held_now = self.connected_data_held();
            let mut watchdog_fired: Option<(String, f64, Option<String>, bool)> = None;
            {
                let mut st = self.state.lock().unwrap();
                let wants_tx = matches!(st.link_state, LinkState::Connecting | LinkState::Connected)
                    && (st.in_flight.as_ref().is_some_and(|inf| !inf.is_probe)
                        || !st.retry_subframes.is_empty()
                        || st.streams.values().any(|s| !s.tx_buf.is_empty()));
                // VARA HF / PACTOR LBT semantics: Connecting defers to full passband BUSY, while an
                // already-Connected narrow link only defers to a burst on its own slot (#62).
                let data_held_now = if st.link_state == LinkState::Connected {
                    conn_held_now
                } else {
                    held_now
                };
                if wants_tx && data_held_now {
                    let since = *st.busy_tx_wait_since.get_or_insert(now);
                    let busy_dead_sec = (st.max_link_timeouts as f64 * st.ack_timeout_sec * 2.0)
                        .max(st.ack_timeout_sec * 3.0);
                    let elapsed = now.saturating_duration_since(since).as_secs_f64();
                    if elapsed >= busy_dead_sec {
                        let peer_s = st
                            .peer_addr
                            .as_ref()
                            .map(CallsignAddress::format_call)
                            .unwrap_or_else(|| "peer".to_owned());
                        // Channel has been continuously occupied for busy_dead_sec — drop cleanly
                        // to IDLE without queuing a delayed EOT ID_FRAME onto a busy frequency.
                        let eot_skipped = st.eot_id_owed_locked();
                        let old_p = st.finish_disconnect_to_idle_locked();
                        st.last_disconnect_reason = "timeout".to_owned();
                        watchdog_fired = Some((peer_s, elapsed, old_p, eot_skipped));
                    }
                } else {
                    st.busy_tx_wait_since = None;
                }
            }
            if let Some((peer_s, elapsed, old_p, eot_skipped)) = watchdog_fired {
                if let Some(old_cs) = old_p {
                    self.phy.lock().unwrap().clear_peer_entries(&old_cs);
                }
                self.trace(&format!(
                    "[WATCHDOG] Peer {peer_s} unreachable while channel busy for {elapsed:.1}s — auto-disconnecting to IDLE"
                ));
                if let Some(logger) = &self.logger {
                    let mut m = JsonMap::new();
                    m.insert("peer".to_owned(), json!(peer_s));
                    m.insert("silent_sec".to_owned(), json!(round2(elapsed)));
                    m.insert("eot_id_skipped".to_owned(), json!(eot_skipped));
                    logger.log_event("dead_peer_busy_timeout", m);
                }
                if eot_skipped {
                    // § 97.119 audit trail: the owed end-of-communication ID is deliberately not sent
                    // onto a channel that has been occupied for the whole hold (#62).
                    self.trace(&format!(
                        "[ID] EOT station ID skipped: channel occupied {elapsed:.0} s (dead_peer_busy_timeout)"
                    ));
                }
                self.emit_state();
                return;
            }
        }

        // Listen-Before-Talk (LBT) + CSMA/CA deferral tracking for connectionless traffic (auto-relays,
        // datagrams, beacons) and outbound CONNECT setup. Connected narrow-session DATA below bypasses passive
        // passband BUSY (VARA HF / PACTOR semantics) and defers only to a burst on its own slot (#62).
        let lbt_held = self.is_tx_held();
        if lbt_held {
            let mut st = self.state.lock().unwrap();
            if !st.pending_dgrams_tx.is_empty() {
                st.mac.note_deferred();
            }
        }

        // 3c. Promote any matured attended-only 1-hop auto-relays into pending_dgrams_tx
        if !lbt_held {
            let now = self.clock.now();
            let matured: Vec<LastRelayableMsg> = {
                let mut st = self.state.lock().unwrap();
                if st.unattended || !st.relay_enabled || st.tx_hold || !st.accept_inbound_connects {
                    st.pending_auto_relays.clear();
                    Vec::new()
                } else {
                    let mut ready = Vec::new();
                    let mut keep = Vec::new();
                    for item in st.pending_auto_relays.drain(..) {
                        if now >= item.ready_at {
                            ready.push(item.msg);
                        } else {
                            keep.push(item);
                        }
                    }
                    st.pending_auto_relays = keep;
                    ready
                }
            };
            for msg in matured {
                let env = RelayEnvelope {
                    orig: msg.orig.clone(),
                    seq: msg.seq,
                    hop: 1,
                    stream_id: msg.stream_id,
                    payload: msg.payload.clone(),
                };
                if let Ok(wire_body) = pack_relay_envelope(&env) {
                    if let Ok(dst_addr) = CallsignAddress::parse(&msg.group) {
                        let cached_dial = self.backend.cached_dial_freq_hz();
                        let mut st = self.state.lock().unwrap();
                        let rate_ok = st.last_auto_relay_mono.is_none_or(|t| {
                            now.saturating_duration_since(t).as_secs_f64() >= RELAY_MIN_INTERVAL_SEC
                        });
                        if rate_ok && !st.unattended && st.relay_enabled && !st.tx_hold && st.accept_inbound_connects {
                            let use_seq = st.alloc_seq();
                            let mut frame =
                                L2Frame::new(FrameType::Dgram, st.local_addr.clone(), dst_addr);
                            frame.seq = use_seq;
                            frame.stream_id = StreamId::Relay as u8;
                            frame.flags = FrameFlags {
                                eot_id: true,
                                ..Default::default()
                            }
                            .to_u8();
                            frame.payload = wire_body;
                            let id = st.alloc_item_id();
                            let ctx_ignore = st.ignore_busy;
                            let ctx_narrow = st.narrow_only;
                            st.pending_dgrams_tx.push(PendingDatagram {
                                id,
                                frame,
                                gear_id: msg.gear_id,
                                rv: 0,
                                carrier_hz: msg.carrier_hz,
                                ready_at: now,
                                held_since: None,
                                ctx_dial_hz: cached_dial,
                                ctx_ignore_busy: ctx_ignore,
                                ctx_narrow,
                            });
                            st.relay_tx_count += 1;
                            st.last_auto_relay_mono = Some(now);
                            st.deferred_traces.push(format!(
                                "[RELAY] Auto-relaying 1-hop {} (seq={}) to {}",
                                msg.orig, msg.seq, msg.group
                            ));
                        } else if !rate_ok && !st.unattended && st.relay_enabled && !st.tx_hold && st.accept_inbound_connects {
                            // Rate-limited: defer (never drop) until the minimum relay spacing has
                            // passed. Another station's relay of the same message still cancels it.
                            let next_at = st
                                .last_auto_relay_mono
                                .map(|t| t + Duration::from_secs_f64(RELAY_MIN_INTERVAL_SEC))
                                .unwrap_or(now);
                            if st.pending_auto_relays.len() >= MAX_PENDING_AUTO_RELAYS {
                                st.pending_auto_relays.remove(0);
                                st.deferred_traces.push(
                                    "[RELAY] Auto-relay backlog full; dropped the oldest pending relay"
                                        .to_owned(),
                                );
                            }
                            st.deferred_traces.push(format!(
                                "[RELAY] Rate limit: deferring 1-hop relay of {} (seq={}) to {} by {:.1}s",
                                msg.orig,
                                msg.seq,
                                msg.group,
                                next_at.saturating_duration_since(now).as_secs_f64()
                            ));
                            st.pending_auto_relays.push(PendingAutoRelay {
                                msg,
                                ready_at: next_at,
                            });
                        }
                    }
                }
            }
            self.flush_deferred_traces();
        }

        // 4. Drain connectionless FEC-only datagrams (gated by Virtual Carrier Sense NAV + CSMA/CA)
        let dgram_cand = if lbt_held {
            None
        } else {
            let now = self.clock.now();
            let mut st = self.state.lock().unwrap();
            if st.in_flight.is_none() {
                let has_ready = st.pending_dgrams_tx.first().is_some_and(|d| now >= d.ready_at);
                if has_ready {
                    let bypass_mac = st.ignore_busy && !st.unattended;
                    let mac_ready = if bypass_mac {
                        true
                    } else {
                        let nav_held = st.mac.is_nav_active(now);
                        let rng_val = st.rng.next_u64() as u32;
                        st.mac.poll_csma_ready(now, nav_held, rng_val)
                    };
                    if mac_ready {
                        st.pending_dgrams_tx.first().cloned()
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(dgram_item) = dgram_cand {
            let kind = format!("DGRAM/{}", port_name(dgram_item.frame.stream_id));
            let size = dgram_item.frame.payload.len();
            let item_id = dgram_item.id;
            let seq = dgram_item.frame.seq;
            let gear = dgram_item.gear_id;

            let started = Arc::new(AtomicBool::new(false));
            let deferred = Arc::new(AtomicBool::new(false));
            let held_out = Arc::new(Mutex::new(0.0_f64));
            let t0_out = Arc::new(Mutex::new(self.clock.now()));

            let s_flag = Arc::clone(&started);
            let d_flag = Arc::clone(&deferred);
            let h_ref = Arc::clone(&held_out);
            let t0_ref = Arc::clone(&t0_out);

            let wire = pack_l2_frame(&dgram_item.frame).unwrap_or_default();
            let sent = self.transmit_wire(
                &wire,
                gear,
                seq,
                dgram_item.rv,
                true,
                "DGRAM",
                dgram_item.carrier_hz,
                Some(dgram_item.frame.stream_id),
                false,
                Some(|| {
                    let h = self.is_tx_held();
                    self.service_tx_queue(self.clock.now(), h);
                    let (rec, exp) = {
                        let mut st = self.state.lock().unwrap();
                        let Some(pos) = st.pending_dgrams_tx.iter().position(|d| d.id == item_id) else {
                            d_flag.store(true, Ordering::SeqCst);
                            return false;
                        };
                        if self.stopping.load(Ordering::SeqCst)
                            || st.tx_hold
                            || h
                            || st.in_flight.is_some()
                        {
                            d_flag.store(true, Ordering::SeqCst);
                            return false;
                        }
                        let removed = st.pending_dgrams_tx.remove(pos);
                        let now_send = self.clock.now();
                        let held_sec = removed
                            .held_since
                            .map(|t| now_send.saturating_duration_since(t).as_secs_f64())
                            .unwrap_or(0.0);
                        *h_ref.lock().unwrap() = held_sec;
                        st.active_tx_item = Some(TxQueueItem {
                            kind: kind.clone(),
                            seq,
                            gear: gear.as_str().to_owned(),
                            bytes: size as u64,
                            state: "sending".to_owned(),
                            reason: String::new(),
                            held_sec: round1(held_sec),
                            expires_in_sec: None,
                        });
                        s_flag.store(true, Ordering::SeqCst);
                        *t0_ref.lock().unwrap() = now_send;
                        let rec = st.record_tx_item_locked("sending", &kind, seq, gear, size, "", held_sec, None);
                        (rec, st.expire_setting())
                    };
                    self.log_tx_item(&rec, exp);
                    self.emit_status();
                    true
                }),
            );
            self.state.lock().unwrap().active_tx_item = None;

            if started.load(Ordering::SeqCst) {
                let aborted = self.backend.was_tx_aborted();
                let tx_hold_now = self.state.lock().unwrap().tx_hold;
                let (end_state, end_reason) = if sent && !aborted {
                    self.state.lock().unwrap().mac.on_shared_tx_completed();
                    ("sent", "")
                } else {
                    (
                        "canceled",
                        if tx_hold_now {
                            "aborted by TX Hold"
                        } else if self.stopping.load(Ordering::SeqCst) {
                            "modem stopped"
                        } else {
                            "TX aborted"
                        },
                    )
                };
                let held_sec = *held_out.lock().unwrap();
                let dur = self
                    .clock
                    .now()
                    .saturating_duration_since(*t0_out.lock().unwrap())
                    .as_secs_f64();
                let (rec, exp) = {
                    let mut st = self.state.lock().unwrap();
                    let rec = st.record_tx_item_locked(
                        end_state,
                        &kind,
                        seq,
                        gear,
                        size,
                        end_reason,
                        held_sec,
                        Some(dur),
                    );
                    (rec, st.expire_setting())
                };
                self.log_tx_item(&rec, exp);
                self.emit_status();
            } else if !deferred.load(Ordering::SeqCst)
                && !self.state.lock().unwrap().tx_hold
                && !self.stopping.load(Ordering::SeqCst)
            {
                let removed = {
                    let mut st = self.state.lock().unwrap();
                    st.pending_dgrams_tx
                        .iter()
                        .position(|d| d.id == item_id)
                        .map(|pos| {
                            let d = st.pending_dgrams_tx.remove(pos);
                            let held_sec = d
                                .held_since
                                .map(|t| self.clock.now().saturating_duration_since(t).as_secs_f64())
                                .unwrap_or(0.0);
                            let rec = st.record_tx_item_locked(
                                "failed",
                                &kind,
                                seq,
                                gear,
                                size,
                                "TX not allowed (regulatory)",
                                held_sec,
                                None,
                            );
                            (rec, st.expire_setting())
                        })
                };
                if let Some((rec, exp)) = removed {
                    self.log_tx_item(&rec, exp);
                    self.emit_status();
                }
            }
            return;
        }

        // 4b. Drain queued or scheduled periodic micro-beacons
        let (beacon_cand, queued_beacon) = if lbt_held {
            (None, false)
        } else {
            let now = self.clock.now();
            let mut st = self.state.lock().unwrap();
            if st.in_flight.is_none() && !st.pending_beacons_tx.is_empty() {
                (Some(st.pending_beacons_tx[0].clone()), true)
            } else if st.link_state == LinkState::Idle
                && st.accept_inbound_connects
                && st.in_flight.is_none()
                && st.beacon_cfg.enabled
                && st.beacon_cfg.next_tx_mono.is_some_and(|t| now >= t)
                && !self.backend.is_rx_active()
            {
                let iv = st.beacon_cfg.interval_sec;
                let jitter = st.rng.gen_uniform(0.9, 1.1);
                st.beacon_cfg.next_tx_mono = Some(now + Duration::from_secs_f64(iv * jitter));
                st.beacon_seq = (st.beacon_seq + 1) & 0xFF;
                let bseq = st.beacon_seq;
                let id = st.alloc_item_id();
                let b = PendingBeacon {
                    id,
                    grid: st.beacon_cfg.grid.clone(),
                    pwr_dbm: st.beacon_cfg.pwr_dbm,
                    caps: st.beacon_cfg.caps,
                    seq_num: bseq,
                    narrow_mode: st.beacon_cfg.narrow_mode,
                    carrier_hz: st.beacon_cfg.carrier_hz,
                    held_since: None,
                    ctx_dial_hz: None,
                    ctx_ignore_busy: false,
                    ctx_narrow: st.narrow_only,
                };
                (Some(b), false)
            } else {
                (None, false)
            }
        };
        if let Some(bcn_item) = beacon_cand {
            let bcn_gear = if bcn_item.narrow_mode { GearId::G0 } else { GearId::G1 };
            let item_id = bcn_item.id;
            let bseq = bcn_item.seq_num;

            let started = Arc::new(AtomicBool::new(false));
            let deferred = Arc::new(AtomicBool::new(false));
            let held_out = Arc::new(Mutex::new(0.0_f64));
            let t0_out = Arc::new(Mutex::new(self.clock.now()));

            let s_flag = Arc::clone(&started);
            let d_flag = Arc::clone(&deferred);
            let h_ref = Arc::clone(&held_out);
            let t0_ref = Arc::clone(&t0_out);

            let sent_bcn = self.transmit_beacon(
                &bcn_item,
                Some(|| {
                    let h = self.is_tx_held();
                    self.service_tx_queue(self.clock.now(), h);
                    let mut log_rec = None;
                    {
                        let mut st = self.state.lock().unwrap();
                        if queued_beacon {
                            let Some(pos) = st.pending_beacons_tx.iter().position(|b| b.id == item_id) else {
                                d_flag.store(true, Ordering::SeqCst);
                                return false;
                            };
                            if self.stopping.load(Ordering::SeqCst)
                                || st.tx_hold
                                || h
                                || st.in_flight.is_some()
                            {
                                d_flag.store(true, Ordering::SeqCst);
                                return false;
                            }
                            let removed = st.pending_beacons_tx.remove(pos);
                            let now_bcn = self.clock.now();
                            let held_sec = removed
                                .held_since
                                .map(|t| now_bcn.saturating_duration_since(t).as_secs_f64())
                                .unwrap_or(0.0);
                            *h_ref.lock().unwrap() = held_sec;
                            st.active_tx_item = Some(TxQueueItem {
                                kind: "BEACON".to_owned(),
                                seq: bseq,
                                gear: bcn_gear.as_str().to_owned(),
                                bytes: 0,
                                state: "sending".to_owned(),
                                reason: String::new(),
                                held_sec: round1(held_sec),
                                expires_in_sec: None,
                            });
                            let rec = st.record_tx_item_locked("sending", "BEACON", bseq, bcn_gear, 0, "", held_sec, None);
                            log_rec = Some((rec, st.expire_setting()));
                        } else if self.stopping.load(Ordering::SeqCst)
                            || st.tx_hold
                            || self.backend.is_rx_active()
                            || st.in_flight.is_some()
                        {
                            d_flag.store(true, Ordering::SeqCst);
                            return false;
                        }
                        s_flag.store(true, Ordering::SeqCst);
                        *t0_ref.lock().unwrap() = self.clock.now();
                    }
                    if let Some((rec, exp)) = log_rec {
                        self.log_tx_item(&rec, exp);
                        self.emit_status();
                    }
                    true
                }),
            );
            self.state.lock().unwrap().active_tx_item = None;

            if queued_beacon {
                if started.load(Ordering::SeqCst) {
                    let aborted = self.backend.was_tx_aborted();
                    let tx_hold_now = self.state.lock().unwrap().tx_hold;
                    let (end_state, end_reason) = if sent_bcn && !aborted {
                        ("sent", "")
                    } else {
                        (
                            "canceled",
                            if tx_hold_now {
                                "aborted by TX Hold"
                            } else if self.stopping.load(Ordering::SeqCst) {
                                "modem stopped"
                            } else {
                                "TX aborted"
                            },
                        )
                    };
                    let held_sec = *held_out.lock().unwrap();
                    let dur = self
                    .clock
                    .now()
                    .saturating_duration_since(*t0_out.lock().unwrap())
                    .as_secs_f64();
                    let (rec, exp) = {
                        let mut st = self.state.lock().unwrap();
                        let rec = st.record_tx_item_locked(
                            end_state,
                            "BEACON",
                            bseq,
                            bcn_gear,
                            0,
                            end_reason,
                            held_sec,
                            Some(dur),
                        );
                        (rec, st.expire_setting())
                    };
                    self.log_tx_item(&rec, exp);
                    self.emit_status();
                } else if !deferred.load(Ordering::SeqCst)
                    && !self.state.lock().unwrap().tx_hold
                    && !self.stopping.load(Ordering::SeqCst)
                {
                    let removed = {
                        let mut st = self.state.lock().unwrap();
                        st.pending_beacons_tx
                            .iter()
                            .position(|b| b.id == item_id)
                            .map(|pos| {
                                let b = st.pending_beacons_tx.remove(pos);
                                let held_sec = b
                                    .held_since
                                    .map(|t| self.clock.now().saturating_duration_since(t).as_secs_f64())
                                    .unwrap_or(0.0);
                                let rec = st.record_tx_item_locked(
                                    "failed",
                                    "BEACON",
                                    bseq,
                                    bcn_gear,
                                    0,
                                    "TX not allowed (regulatory)",
                                    held_sec,
                                    None,
                                );
                                (rec, st.expire_setting())
                            })
                    };
                    if let Some((rec, exp)) = removed {
                        self.log_tx_item(&rec, exp);
                        self.emit_status();
                    }
                }
            }
            return;
        }

        // 5. Schedule next reliable DATA / DATA_BURST or retransmit/timeout active in-flight frame.
        // VARA HF / PACTOR LBT semantics: outbound CONNECT obeys full passband BUSY (`lbt_held`),
        // whereas an already-Connected narrow ARQ link only defers to a burst on its own slot; a Wide
        // session fills the passband, so it keeps full LBT (`connected_data_held`, #62).
        {
            let connected = self.state.lock().unwrap().link_state == LinkState::Connected;
            let in_flight_held = if connected {
                self.connected_data_held()
            } else {
                lbt_held
            };
            if in_flight_held {
                return;
            }
        }
        struct ScheduledTx {
            wire_bytes: Vec<u8>,
            gear_id: GearId,
            seq: u16,
            rv: u8,
            is_id: bool,
            label: &'static str,
            carrier_hz: f64,
        }
        let mut watchdog_drop: Option<(String, u32, GearId, Option<String>)> = None;
        let dial_eot = self.backend.cached_dial_freq_hz();
        let to_tx: Option<ScheduledTx> = {
            let now = self.clock.now();
            let mut st = self.state.lock().unwrap();
            let qsy_active = !st.qsy_state.is_idle();
            let yielding_after_sack = st.sack_yield_until.is_some_and(|t| now < t);
            if !qsy_active && !yielding_after_sack && st.in_flight.is_none() {
                if let Some((frm, g, chosen)) = st.pick_next_data_frame_locked() {
                    st.set_in_flight_locked(frm, g, 0, Vec::new(), false, Some(chosen));
                }
            }
            let mut out = None;
            if !qsy_active {
            if let Some(inf_snapshot) = st.in_flight.clone() {
                let is_data_frame = matches!(
                    inf_snapshot.frame.ftype,
                    FrameType::Data | FrameType::DataBurst
                );
                let blocked = inf_snapshot.blocked_until.is_some_and(|t| now < t)
                    || (yielding_after_sack && is_data_frame);
                let timed_out = inf_snapshot
                    .last_tx_time
                    .is_some_and(|t| {
                        now.saturating_duration_since(t).as_secs_f64()
                            >= inf_snapshot.retry_timeout_sec
                    });
                if !blocked && (inf_snapshot.attempts == 0 || inf_snapshot.nack_ready || timed_out) {
                    let probe_limit = PEER_PROBE_ATTEMPTS.min(st.max_harq_attempts);
                    let probe_failed = inf_snapshot.is_probe && inf_snapshot.attempts >= probe_limit;
                    let is_data_like = matches!(
                        inf_snapshot.frame.ftype,
                        FrameType::Data | FrameType::DataBurst
                    );
                    let attempt_limit = if is_data_like
                        && !inf_snapshot.is_probe
                        && st.consecutive_link_timeouts > 0
                        && !inf_snapshot.had_harq_nack
                        && !inf_snapshot.peer_has_rv0
                    {
                        st.max_harq_attempts.min(SILENT_CYCLE_HARQ_ATTEMPTS)
                    } else {
                        st.max_harq_attempts
                    };
                    if probe_failed || inf_snapshot.attempts >= attempt_limit {
                        st.consecutive_link_timeouts += 1;
                        let min_gear_id = st.acm.ladder()[st.acm.min_idx].gear_id;
                        // DATA only gives up after a cycle at the survival floor (#4); the final
                        // cycle below jumps straight there, so this costs at most one extra cycle.
                        let at_survival_floor = !is_data_like || inf_snapshot.gear_id == min_gear_id;
                        if probe_failed
                            || (at_survival_floor && st.consecutive_link_timeouts >= st.max_link_timeouts)
                        {
                            let peer_s = st
                                .peer_addr
                                .as_ref()
                                .map(CallsignAddress::format_call)
                                .unwrap_or_else(|| "peer".to_owned());
                            let cycles = st.consecutive_link_timeouts;
                            let last_g = inf_snapshot.gear_id;
                            let old_p = st.end_session_after_eot_locked(now, 0.0, dial_eot);
                            st.last_disconnect_reason = "timeout".to_owned();
                            watchdog_drop = Some((peer_s, cycles, last_g, old_p));
                        } else {
                            let final_cycle =
                                st.consecutive_link_timeouts >= st.max_link_timeouts.saturating_sub(1);
                            let new_gear = if final_cycle {
                                st.acm.reset_to(min_gear_id);
                                min_gear_id
                            } else {
                                st.acm.update_from_feedback(None, None, None, false, 0)
                            };
                            if is_data_like {
                                if !st.rechunk_in_flight_for_current_gear_locked() {
                                    let new_seq = st.alloc_seq();
                                    if let Some(inf) = st.in_flight.as_mut() {
                                        inf.gear_id = new_gear;
                                        inf.rv = 0;
                                        inf.attempts = 0;
                                        inf.nack_ready = false;
                                        inf.peer_has_rv0 = false;
                                        inf.had_harq_nack = false;
                                        inf.frame.seq = new_seq;
                                        inf.seq = new_seq;
                                        inf.wire_bytes = pack_l2_frame(&inf.frame).unwrap_or_default();
                                    }
                                }
                            } else {
                                let new_seq = st.alloc_seq();
                                let use_g = if final_cycle {
                                    min_gear_id
                                } else {
                                    st.control_gear
                                };
                                if let Some(inf) = st.in_flight.as_mut() {
                                    inf.gear_id = use_g;
                                    inf.rv = 0;
                                    inf.attempts = 0;
                                    inf.nack_ready = false;
                                    inf.peer_has_rv0 = false;
                                    inf.had_harq_nack = false;
                                    inf.frame.seq = new_seq;
                                    inf.seq = new_seq;
                                    inf.wire_bytes = pack_l2_frame(&inf.frame).unwrap_or_default();
                                }
                            }
                        }
                    } else if let Some(inf) = st.in_flight.as_mut() {
                        if inf.nack_ready {
                            inf.nack_ready = false;
                        } else if inf.attempts > 0 && is_data_like {
                            if !inf.peer_has_rv0 {
                                inf.rv = if inf.rv == 0 { 3 } else { 0 };
                            } else {
                                inf.rv = if inf.rv >= 2 { 3 } else { inf.rv + 1 };
                            }
                        }
                    }

                    if watchdog_drop.is_none() {
                        let min_g = st.acm.ladder()[st.acm.min_idx].gear_id;
                        let carrier = st.session_carrier_hz;
                        let is_probe_cur = st.in_flight.as_ref().is_some_and(|i| i.is_probe);
                        let retry_t = st.compute_retry_timeout_locked(is_data_like, is_probe_cur);
                        if let Some(inf) = st.in_flight.as_mut() {
                            if inf.is_probe && inf.attempts == probe_limit.saturating_sub(1) {
                                inf.gear_id = min_g;
                                inf.rv = 0;
                            }
                            inf.attempts += 1;
                            inf.last_tx_time = Some(now);
                            inf.retry_timeout_sec = retry_t;
                            let is_id = matches!(
                                inf.frame.ftype,
                                FrameType::Connect | FrameType::Disconnect | FrameType::IdFrame
                            );
                            out = Some(ScheduledTx {
                                wire_bytes: inf.wire_bytes.clone(),
                                gear_id: inf.gear_id,
                                seq: inf.seq,
                                rv: inf.rv,
                                is_id,
                                label: ftype_name(inf.frame.ftype),
                                carrier_hz: carrier,
                            });
                        }
                    }
                }
            }
            }
            out
        };

        if let Some((peer_s, cycles, last_g, old_p)) = watchdog_drop {
            if let Some(old_cs) = old_p {
                self.phy.lock().unwrap().clear_peer_entries(&old_cs);
            }
            self.trace(&format!(
                "[WATCHDOG] Peer {peer_s} unresponsive after {cycles} cycles (tried {}) — auto-disconnecting to IDLE",
                last_g.as_str()
            ));
            if let Some(logger) = &self.logger {
                let mut m = JsonMap::new();
                m.insert("peer".to_owned(), json!(peer_s));
                m.insert("cycles".to_owned(), json!(cycles));
                m.insert("last_gear".to_owned(), json!(last_g.as_str()));
                logger.log_event("dead_peer_timeout", m);
            }
            self.emit_state();
            return;
        }

        if let Some(tx) = to_tx {
            let sent = self.transmit_wire::<fn() -> bool>(
                &tx.wire_bytes,
                tx.gear_id,
                tx.seq,
                tx.rv,
                tx.is_id,
                tx.label,
                tx.carrier_hz,
                None,
                false,
                None,
            );
            let mut reg_abort_trace: Option<String> = None;
            let mut emit_s = false;
            let mut old_p = None;
            {
                let mut st = self.state.lock().unwrap();
                let stopping = self.stopping.load(Ordering::SeqCst);
                let tx_hold = st.tx_hold;
                let max_block_sec =
                    (st.max_link_timeouts as f64 * st.ack_timeout_sec * 2.0).max(15.0);
                if !sent {
                    let is_same = st.in_flight.as_ref().is_some_and(|inf| inf.seq == tx.seq);
                    if is_same {
                        let ftype = st.in_flight.as_ref().unwrap().frame.ftype;
                        if tx_hold || stopping {
                            let inf = st.in_flight.as_mut().unwrap();
                            inf.attempts = inf.attempts.saturating_sub(1);
                        } else if ftype == FrameType::Connect {
                            old_p = st.finish_disconnect_to_idle_locked();
                            emit_s = true;
                        } else {
                            let now_b = self.clock.now();
                            let elapsed_b = {
                                let inf = st.in_flight.as_mut().unwrap();
                                inf.attempts = inf.attempts.saturating_sub(1);
                                let since = *inf.blocked_since.get_or_insert(now_b);
                                inf.blocked_until = Some(now_b + Duration::from_millis(500));
                                now_b.saturating_duration_since(since).as_secs_f64()
                            };
                            if elapsed_b >= max_block_sec {
                                let peer_s = st
                                    .peer_addr
                                    .as_ref()
                                    .map(CallsignAddress::format_call)
                                    .unwrap_or_else(|| "peer".to_owned());
                                reg_abort_trace = Some(format!(
                                    "[REGULATORY] Session with {peer_s} aborted: TX remained blocked for {elapsed_b:.1}s"
                                ));
                                old_p = st.finish_disconnect_to_idle_locked();
                                st.last_disconnect_reason = "regulatory_abort".to_owned();
                                emit_s = true;
                            }
                        }
                    }
                } else if let Some(inf) = st.in_flight.as_mut() {
                    if inf.seq == tx.seq {
                        inf.blocked_until = None;
                        inf.blocked_since = None;
                        inf.last_tx_time = Some(self.clock.now());
                    }
                }
            }
            if let Some(old_cs) = old_p {
                self.phy.lock().unwrap().clear_peer_entries(&old_cs);
            }
            if let Some(m) = reg_abort_trace {
                self.trace(&m);
            }
            if emit_s {
                self.emit_state();
            }
        }
    }

    fn handle_rx_packet(&self, pkt: RxBurstPacket) {
        self.handle_rx_packet_inner(pkt);
        let cb = self.callbacks.lock().unwrap().on_rx_burst_done.clone();
        if let Some(f) = cb {
            f();
        }
    }

    fn handle_rx_packet_inner(&self, pkt: RxBurstPacket) {
        self.state.lock().unwrap().last_rx_burst_mono = Some(self.clock.now());
        let (rx_peak, rx_rms) = pkt.peak_and_rms();
        let now_sec_phy = self.clock.now().as_secs_f64();
        let mut rx = {
            let mut phy = self.phy.lock().unwrap();
            phy.set_virtual_time_sec(Some(now_sec_phy));
            if pkt.is_baseband {
                let mut r = phy.decode_harq_baseband(
                    &pkt.baseband_iq,
                    pkt.mode_hint,
                    DEFAULT_MAX_CFO_HZ,
                    None,
                    DEFAULT_TURBO_PASSES,
                    pkt.carrier_hz,
                );
                r.carrier_hz = pkt.carrier_hz;
                r
            } else {
                phy.decode_harq_usb_audio(
                    &pkt.audio,
                    pkt.fs_hz,
                    pkt.carrier_hz,
                    pkt.mode_hint,
                    DEFAULT_MAX_CFO_HZ,
                    None,
                    DEFAULT_TURBO_PASSES,
                )
            }
        };

        if !rx.detected || !rx.header_ok || rx.header.is_none() {
            if rx.detected {
                let z = rx.sync.as_ref().map_or(0.0, |s| s.metric_z);
                self.trace(&format!(
                    "[RX] Preamble Z={z:.1} | Hdr=FAIL | CFO={:+.1}Hz SNR={:+.1}dB peak={rx_peak:.3}",
                    rx.total_cfo_hz, rx.est_snr_db
                ));
                if let Some(logger) = &self.logger {
                    let wav_p = if !pkt.is_baseband {
                        logger.maybe_save_failed_wav(&pkt.audio, pkt.fs_hz as u32, false, "hdrfail", "", 0)
                    } else {
                        None
                    };
                    let mut m = JsonMap::new();
                    m.insert("detected".to_owned(), json!(true));
                    m.insert("hdr_ok".to_owned(), json!(false));
                    m.insert("pay_ok".to_owned(), json!(false));
                    m.insert("z".to_owned(), json!(round1(z)));
                    m.insert("cfo_hz".to_owned(), json!(round2(rx.total_cfo_hz)));
                    m.insert("snr_db".to_owned(), json!(round2(rx.est_snr_db)));
                    m.insert("rx_peak".to_owned(), json!(round4(rx_peak)));
                    m.insert("rx_rms".to_owned(), json!(round4(rx_rms)));
                    m.insert("saved_wav".to_owned(), json!(wav_p));
                    logger.log_event("rx", m);
                }
            }
            return;
        }
        let hdr = rx.header.clone().unwrap();

        {
            let mut st = self.state.lock().unwrap();
            st.last_rx_snr_db = Some(rx.est_snr_db);
            st.last_rx_evm_db = Some(rx.evm_db);
            st.last_rx_cfo_hz = rx.total_cfo_hz;
            st.last_delay_spread_ms = rx.delay_spread_ms;
            st.last_doppler_coherence = rx.doppler_coherence;
            st.rx_channel_seq = st.rx_channel_seq.wrapping_add(1);
            st.last_rx_doppler_hz = rx.est_doppler_hz;
            st.last_rx_blanked_frac = rx.blanked_fraction;
            if !rx.ch_h_profile_db.is_empty() {
                st.last_rx_h_profile_db = rx
                    .ch_h_profile_db
                    .iter()
                    .map(|&v| (((v as f64) * 10.0).round() / 10.0) as f32)
                    .collect();
                st.last_rx_h_profile_wide = hdr.gear_id.is_wide();
            }
            if rx.hum_freq_hz > 0.0 {
                st.last_hum_freq_hz = rx.hum_freq_hz;
            }
            if rx.harq_combined && rx.payload_ok {
                st.harq_repairs_rx += 1;
            }
        }

        // Case 0: L1 Header-Only Micro-Beacon
        if hdr.is_beacon {
            if let Some(binfo) = hdr.beacon.clone() {
                self.state.lock().unwrap().frames_rx += 1;
                let caps_names = beacon_caps_names(binfo.caps);
                let grid_s = if binfo.grid.is_empty() { "-" } else { &binfo.grid };
                self.trace(&format!(
                    "[RX] BEACON {} ({} @{:.0}Hz seq={}) | grid={grid_s} pwr={}dBm caps={caps_names:?} | SNR={:+.1}dB tau={:.2}ms coh={:.2}",
                    hdr.callsign,
                    hdr.gear_id.as_str(),
                    pkt.carrier_hz,
                    binfo.beacon_seq,
                    binfo.pwr_dbm,
                    rx.est_snr_db,
                    rx.delay_spread_ms,
                    rx.doppler_coherence
                ));
                let spot = self.record_heard_and_spot(
                    &hdr.callsign,
                    &rx,
                    &pkt,
                    "BEACON",
                    "BEACON",
                    &binfo.grid,
                    Some(binfo.pwr_dbm),
                    binfo.caps,
                    Some(StreamId::Telemetry as u8),
                    true,
                );
                if let Some(logger) = &self.logger {
                    let mut m = JsonMap::new();
                    m.insert("detected".to_owned(), json!(true));
                    m.insert("hdr_ok".to_owned(), json!(true));
                    m.insert("pay_ok".to_owned(), json!(true));
                    m.insert("ftype".to_owned(), json!("BEACON"));
                    m.insert("src".to_owned(), json!(hdr.callsign));
                    m.insert("gear".to_owned(), json!(hdr.gear_id.as_str()));
                    m.insert("seq".to_owned(), json!(binfo.beacon_seq));
                    m.insert("grid".to_owned(), json!(binfo.grid));
                    m.insert("pwr_dbm".to_owned(), json!(binfo.pwr_dbm));
                    m.insert("caps".to_owned(), json!(binfo.caps));
                    m.insert("snr_db".to_owned(), json!(round2(rx.est_snr_db)));
                    m.insert("evm_db".to_owned(), json!(round2(rx.evm_db)));
                    m.insert("delay_spread_ms".to_owned(), json!(round3(rx.delay_spread_ms)));
                    m.insert("coherence".to_owned(), json!(round3(rx.doppler_coherence)));
                    insert_rx_channel_fields(&mut m, &rx);
                    m.insert("cfo_hz".to_owned(), json!(round2(rx.total_cfo_hz)));
                    m.insert("carrier_hz".to_owned(), json!(round1(pkt.carrier_hz)));
                    logger.log_event("rx", m);
                }
                let cb = self.callbacks.lock().unwrap().on_beacon_rx.clone();
                if let Some(f) = cb {
                    f(BeaconRxInfo {
                        spot,
                        beacon_seq: binfo.beacon_seq,
                        caps_names,
                    });
                }
                self.emit_status();
                return;
            }
        }

        // Case A: Header OK, outer Payload CRC-32 FAILED
        if !rx.payload_ok {
            if !rx.raw_decoded_bytes.is_empty() {
                if let Some(partial) = unpack_partial_data_burst(&rx.raw_decoded_bytes) {
                    let p_hdr = partial.header_frame;
                    let p_bm = partial.ack_bitmap;
                    let p_sc = partial.sub_count;
                    let p_valid = partial.valid_subframes;
                    if p_bm != 0 && p_sc > 0 && p_hdr.seq == hdr.seq_num {
                        let mut delivered_p = Vec::new();
                        let mut salvaged_ok = false;
                        let mut reply_slot_p = USB_CARRIER_HZ as f64;
                        let mut sess_id_p = 0u16;
                        {
                            let mut st = self.state.lock().unwrap();
                            let p_to_us = st.is_addressed_to_us(&p_hdr.dst);
                            let sess_ok_p = st.session_id == 0 || p_hdr.session_id == st.session_id;
                            if p_to_us
                                && st.link_state == LinkState::Connected
                                && st.peer_addr.as_ref() == Some(&p_hdr.src)
                                && sess_ok_p
                            {
                                salvaged_ok = true;
                                st.frames_rx += 1;
                                st.consecutive_link_timeouts = 0;
                                st.last_peer_rx_mono = Some(self.clock.now());
                                st.busy_tx_wait_since = None;
                                reply_slot_p = st.session_carrier_hz;
                                sess_id_p = st.session_id;
                                for (sub_i, sf) in &p_valid {
                                    delivered_p.extend(st.deliver_stream_subframe_locked(
                                        p_hdr.seq,
                                        *sub_i as i16,
                                        sf.stream_id,
                                        sf.stream_offset as u64,
                                        &sf.payload,
                                        sf.comp_alg(),
                                        sf.is_fin(),
                                        sf.is_urgent(),
                                        sf.tx_epoch(),
                                    ));
                                }
                            }
                        }
                        self.flush_deferred_traces();
                        if salvaged_ok {
                            self.backend.notify_peer_frame_decoded();
                            self.phy
                                .lock()
                                .unwrap()
                                .clear_harq_entry(&hdr.callsign, hdr.seq_num);
                            let all_ok = p_valid.len() == p_sc;
                            self.record_heard_and_spot(
                                &p_hdr.src.format_call(),
                                &rx,
                                &pkt,
                                "DATA_BURST",
                                &p_hdr.dst.format_call(),
                                "",
                                None,
                                0,
                                Some(p_hdr.stream_id),
                                true,
                            );
                            self.trace(&format!(
                                "[RX] DATA_BURST PARTIAL {}->{} ({} seq={}) salvaged {}/{} (bitmap=0x{:04x}) -> selective SACK",
                                p_hdr.src.format_call(),
                                p_hdr.dst.format_call(),
                                hdr.gear_id.as_str(),
                                p_hdr.seq,
                                p_valid.len(),
                                p_sc,
                                p_bm
                            ));
                            if let Some(logger) = &self.logger {
                                let mut m = JsonMap::new();
                                m.insert("detected".to_owned(), json!(true));
                                m.insert("hdr_ok".to_owned(), json!(true));
                                m.insert("pay_ok".to_owned(), json!(all_ok));
                                m.insert("ftype".to_owned(), json!("DATA_BURST_PARTIAL"));
                                m.insert("src".to_owned(), json!(p_hdr.src.format_call()));
                                m.insert("dst".to_owned(), json!(p_hdr.dst.format_call()));
                                m.insert("gear".to_owned(), json!(hdr.gear_id.as_str()));
                                m.insert("seq".to_owned(), json!(p_hdr.seq));
                                m.insert("salvaged".to_owned(), json!(p_valid.len()));
                                m.insert("sub_count".to_owned(), json!(p_sc));
                                m.insert("ack_bitmap".to_owned(), json!(p_bm));
                                m.insert("snr_db".to_owned(), json!(round2(rx.est_snr_db)));
                                m.insert("evm_db".to_owned(), json!(round2(rx.evm_db)));
                                insert_rx_channel_fields(&mut m, &rx);
                                logger.log_event("rx", m);
                            }
                            self.send_sack(
                                p_hdr.src,
                                p_hdr.seq,
                                all_ok,
                                0,
                                &rx,
                                None,
                                reply_slot_p,
                                sess_id_p,
                                Some(p_bm),
                                p_sc as u8,
                                false,
                                true,
                            );
                            let cb = self.callbacks.lock().unwrap().on_stream_data.clone();
                            if let Some(f) = cb {
                                for (sid, off, chunk, fin) in delivered_p {
                                    f(sid, off, chunk, fin);
                                }
                            }
                            self.emit_status();
                            return;
                        }
                    }
                }
            }

            self.record_heard_and_spot(&hdr.callsign, &rx, &pkt, "HDR_ONLY", "", "", None, 0, None, false);
            {
                let now_nav = self.clock.now();
                let mut st = self.state.lock().unwrap();
                let from_our_peer = st
                    .peer_addr
                    .as_ref()
                    .is_some_and(|p| p.format_call().eq_ignore_ascii_case(&hdr.callsign));
                if let Some((dur, src_lbl)) =
                    nav_reservation_for_overheard(None, &hdr, false, false, from_our_peer)
                {
                    st.mac.set_nav(now_nav, dur, src_lbl);
                }
            }
            self.trace(&format!(
                "[RX] Hdr=OK ({} {} seq={} rv={}) | Pay=CRC_FAIL -> NACK next_rv={} | SNR={:+.1}dB EVM={:.1}dB CFO={:+.1}Hz peak={rx_peak:.3}",
                hdr.callsign,
                hdr.gear_id.as_str(),
                hdr.seq_num,
                rx.rv,
                rx.next_rv_needed,
                rx.est_snr_db,
                rx.evm_db,
                rx.total_cfo_hz
            ));
            if let Some(logger) = &self.logger {
                let wav_p = if !pkt.is_baseband {
                    logger.maybe_save_failed_wav(
                        &pkt.audio,
                        pkt.fs_hz as u32,
                        false,
                        &format!("crcfail_rv{}", rx.rv),
                        hdr.gear_id.as_str(),
                        hdr.seq_num,
                    )
                } else {
                    None
                };
                let mut m = JsonMap::new();
                m.insert("detected".to_owned(), json!(true));
                m.insert("hdr_ok".to_owned(), json!(true));
                m.insert("pay_ok".to_owned(), json!(false));
                m.insert("src".to_owned(), json!(hdr.callsign));
                m.insert("gear".to_owned(), json!(hdr.gear_id.as_str()));
                m.insert("seq".to_owned(), json!(hdr.seq_num));
                m.insert("rv".to_owned(), json!(rx.rv));
                m.insert("next_rv".to_owned(), json!(rx.next_rv_needed));
                m.insert("snr_db".to_owned(), json!(round2(rx.est_snr_db)));
                m.insert("evm_db".to_owned(), json!(round2(rx.evm_db)));
                m.insert("delay_spread_ms".to_owned(), json!(round3(rx.delay_spread_ms)));
                m.insert("coherence".to_owned(), json!(round3(rx.doppler_coherence)));
                insert_rx_channel_fields(&mut m, &rx);
                m.insert("cfo_hz".to_owned(), json!(round2(rx.total_cfo_hz)));
                m.insert("sro_ppm".to_owned(), json!(round1(rx.sro_ppm)));
                m.insert("hum_hz".to_owned(), json!(round2(rx.hum_freq_hz)));
                m.insert("hum_gain_db".to_owned(), json!(round2(rx.hum_gain_db)));
                m.insert("rx_peak".to_owned(), json!(round4(rx_peak)));
                m.insert("rx_rms".to_owned(), json!(round4(rx_rms)));
                m.insert("saved_wav".to_owned(), json!(wav_p));
                logger.log_event("rx", m);
            }
            let (peer_opt, reply_slot, sess_id) = {
                let st = self.state.lock().unwrap();
                let p = if st.link_state == LinkState::Connected {
                    st.peer_addr.clone()
                } else {
                    None
                };
                (p, st.session_carrier_hz, st.session_id)
            };
            if let Some(peer) = peer_opt {
                if hdr.callsign.eq_ignore_ascii_case(&peer.format_call()) {
                    self.send_sack(
                        peer,
                        hdr.seq_num,
                        false,
                        rx.next_rv_needed,
                        &rx,
                        None,
                        reply_slot,
                        sess_id,
                        Some(0),
                        0,
                        false,
                        true,
                    );
                }
            }
            return;
        }

        // Case B: Payload CRC-32 PASSED -> unpack L2Frame
        let Ok(frame) = unpack_l2_frame(&rx.payload) else {
            return;
        };
        let hum_s = if rx.hum_freq_hz > 0.0 {
            format!(" Hum={:.0}Hz", rx.hum_freq_hz)
        } else {
            String::new()
        };
        let comb_s = if rx.harq_combined {
            format!(" HARQ({}RVs)", rx.harq_rv_count)
        } else {
            String::new()
        };
        self.trace(&format!(
            "[RX] {} {}->{} ({} @{:.0}Hz seq={} rv={}{comb_s}) | SNR={:+.1}dB EVM={:.1}dB tau={:.2}ms CFO={:+.1}Hz peak={rx_peak:.3}{hum_s}",
            ftype_name(frame.ftype),
            frame.src.format_call(),
            frame.dst.format_call(),
            hdr.gear_id.as_str(),
            pkt.carrier_hz,
            frame.seq,
            rx.rv,
            rx.est_snr_db,
            rx.evm_db,
            rx.delay_spread_ms,
            rx.total_cfo_hz
        ));
        if let Some(logger) = &self.logger {
            let mut m = JsonMap::new();
            m.insert("detected".to_owned(), json!(true));
            m.insert("hdr_ok".to_owned(), json!(true));
            m.insert("pay_ok".to_owned(), json!(true));
            m.insert("ftype".to_owned(), json!(ftype_name(frame.ftype)));
            m.insert("src".to_owned(), json!(frame.src.format_call()));
            m.insert("dst".to_owned(), json!(frame.dst.format_call()));
            m.insert("stream_id".to_owned(), json!(frame.stream_id));
            m.insert("gear".to_owned(), json!(hdr.gear_id.as_str()));
            m.insert("carrier_hz".to_owned(), json!(round1(pkt.carrier_hz)));
            m.insert("seq".to_owned(), json!(frame.seq));
            m.insert("rv".to_owned(), json!(rx.rv));
            m.insert("harq_rvs".to_owned(), json!(rx.harq_rv_count));
            m.insert("payload_bytes".to_owned(), json!(rx.payload.len()));
            m.insert("snr_db".to_owned(), json!(round2(rx.est_snr_db)));
            m.insert("evm_db".to_owned(), json!(round2(rx.evm_db)));
            m.insert("delay_spread_ms".to_owned(), json!(round3(rx.delay_spread_ms)));
            m.insert("coherence".to_owned(), json!(round3(rx.doppler_coherence)));
            insert_rx_channel_fields(&mut m, &rx);
            m.insert("cfo_hz".to_owned(), json!(round2(rx.total_cfo_hz)));
            m.insert("sro_ppm".to_owned(), json!(round1(rx.sro_ppm)));
            m.insert("hum_hz".to_owned(), json!(round2(rx.hum_freq_hz)));
            m.insert("hum_gain_db".to_owned(), json!(round2(rx.hum_gain_db)));
            m.insert("rx_peak".to_owned(), json!(round4(rx_peak)));
            m.insert("rx_rms".to_owned(), json!(round4(rx_rms)));
            logger.log_event("rx", m);
        }

        // Extract optional telemetry grid/power for Heard List + unified SPOT_RX
        let mut tx_grid = String::new();
        let mut tx_pwr_dbm: Option<u8> = None;
        if frame.ftype == FrameType::Dgram
            && frame.stream_id == StreamId::Telemetry as u8
            && !frame.payload.is_empty()
        {
            if let Ok(CborValue::Map(entries)) = cbor_loads(&frame.payload) {
                for (k, v) in &entries {
                    if let Some(ks) = cbor_as_str(k) {
                        if ks == "grid" {
                            if let Some(gs) = cbor_as_str(v) {
                                tx_grid = gs.trim().to_owned();
                            }
                        } else if ks == "pwr_dbm" {
                            if let Some(p) = cbor_as_i64(v) {
                                tx_pwr_dbm = Some(p.clamp(0, 63) as u8);
                            }
                        }
                    }
                }
            }
        }

        rx.carrier_hz = pkt.carrier_hz;
        let spot = self.record_heard_and_spot(
            &frame.src.format_call(),
            &rx,
            &pkt,
            ftype_name(frame.ftype),
            &frame.dst.format_call(),
            &tx_grid,
            tx_pwr_dbm,
            0,
            Some(frame.stream_id),
            true,
        );

        let (addressed_to_us, monitor_dgrams) = {
            let now_nav = self.clock.now();
            let mut st = self.state.lock().unwrap();
            let to_us = st.is_addressed_to_us(&frame.dst);
            let from_our_peer = st
                .peer_addr
                .as_ref()
                .is_some_and(|p| p.format_call().eq_ignore_ascii_case(&frame.src.format_call()));
            if let Some((dur, src_lbl)) = nav_reservation_for_overheard(
                Some(frame.ftype),
                &hdr,
                frame.is_ack_req(),
                to_us,
                from_our_peer,
            ) {
                st.mac.set_nav(now_nav, dur, src_lbl);
            }
            (to_us, st.monitor_dgrams)
        };

        // Connectionless DGRAM
        if frame.ftype == FrameType::Dgram {
            if !addressed_to_us && !frame.dst.broadcast && !monitor_dgrams {
                return;
            }
            let now_mono = self.clock.now();
            let dedup_key = (frame.src.format_call(), frame.seq);
            let (is_dup, should_ack, force_n) = {
                let mut st = self.state.lock().unwrap();
                st.frames_rx += 1;
                if st.rx_dgram_dedup.len() > 256 {
                    let ttl = st.dgram_dedup_ttl_sec;
                    st.rx_dgram_dedup
                        .retain(|_, ts| now_mono.saturating_duration_since(*ts).as_secs_f64() <= ttl);
                }
                let prev_ts = st.rx_dgram_dedup.get(&dedup_key).copied();
                let is_dup = prev_ts
                    .is_some_and(|t| now_mono.saturating_duration_since(t).as_secs_f64() <= st.dgram_dedup_ttl_sec);
                st.rx_dgram_dedup.insert(dedup_key, now_mono);

                let want_ack = frame.is_ack_req()
                    && !st.tx_hold
                    && st.accept_inbound_connects
                    && (addressed_to_us || (frame.dst.broadcast && st.auto_ack_anycast_dgrams));
                let mut fn_flag = hdr.narrow_mode || st.narrow_only || st.narrow_locked;
                if want_ack {
                    st.last_interrogation_mono = Some(now_mono);
                    if st.unattended {
                        let dial_hz = self.backend.get_dial_freq_hz();
                        if (!self.backend.has_live_cat_freq() && st.profile.rules.unattended_requires_cat)
                            || dial_hz.is_none_or(|d| {
                                !in_profile_acds_wide(&st.profile, d, pkt.carrier_hz, GearId::G2)
                            })
                        {
                            fn_flag = true;
                        }
                    }
                }
                (is_dup, want_ack, fn_flag)
            };

            if should_ack {
                self.send_sack(
                    frame.src.clone(),
                    frame.seq,
                    true,
                    0,
                    &rx,
                    Some(force_n),
                    pkt.carrier_hz,
                    0,
                    None,
                    0,
                    false,
                    false,
                );
            }

            if !is_dup {
                let src_fmt = frame.src.format_call();
                let dst_fmt = frame.dst.format_call();
                let rf_freq_hz = spot.get("rf_freq_hz").and_then(|v| v.as_f64());

                // 1. FLAMP-style Multicast Bulletin (`StreamId::Bulletin = 13`)
                if frame.stream_id == StreamId::Bulletin as u8 {
                    if let Ok(op) = unpack_bulletin_op(&frame.payload) {
                        let is_fill_req = matches!(op, BulletinOp::FillReq { .. });
                        let b_ev = {
                            let mut st = self.state.lock().unwrap();
                            if is_fill_req
                                && !src_fmt.eq_ignore_ascii_case(&st.local_addr.format_call())
                            {
                                st.mac.set_nav(now_mono, 1.5, format!("{src_fmt} FILL_REQ"));
                            }
                            st.bulletins.on_rx_op(
                                &src_fmt,
                                &dst_fmt,
                                op,
                                Some(round2(rx.est_snr_db) as f32),
                                now_mono,
                            )
                        };
                        if let Some(ev) = b_ev {
                            if let Some(cb) = self.callbacks.lock().unwrap().on_bulletin_rx.clone() {
                                cb(ev);
                            }
                        }
                    }
                }
                // 2. Attended-Only 1-Hop Skip-Zone Relay (`StreamId::Relay = 14`)
                else if frame.stream_id == StreamId::Relay as u8 {
                    if let Ok(env) = unpack_relay_envelope(&frame.payload) {
                        let deliver_tg = {
                            let mut st = self.state.lock().unwrap();
                            // Relay suppression: another bridge station already relayed this frame!
                            st.pending_auto_relays.retain(|r| {
                                !(r.msg.orig.eq_ignore_ascii_case(&env.orig)
                                    && r.msg.seq == env.seq
                                    && r.msg.group.eq_ignore_ascii_case(&dst_fmt))
                            });
                            if st.rx_relay_dedup.len() > 256 {
                                st.rx_relay_dedup.retain(|_, ts| {
                                    now_mono.saturating_duration_since(*ts).as_secs_f64()
                                        <= RELAY_DEDUP_TTL_SEC
                                });
                            }
                            let key = (env.orig.clone(), env.seq, dst_fmt.clone());
                            let already_seen = st.rx_relay_dedup.get(&key).is_some_and(|t| {
                                now_mono.saturating_duration_since(*t).as_secs_f64()
                                    <= RELAY_DEDUP_TTL_SEC
                            });
                            st.rx_relay_dedup.insert(key, now_mono);
                            let from_us = env.orig.eq_ignore_ascii_case(&st.local_addr.format_call());
                            let want_group = dst_fmt.starts_with('#')
                                && (st.joined_talkgroups.contains(&dst_fmt) || st.monitor_dgrams);
                            if !already_seen && !from_us && want_group {
                                Some(TalkgroupRxEvent {
                                    group: dst_fmt.clone(),
                                    orig: env.orig.clone(),
                                    via: Some(src_fmt.clone()),
                                    hop: env.hop,
                                    seq: env.seq,
                                    gear: hdr.gear_id,
                                    snr_db: round2(rx.est_snr_db),
                                    carrier_hz: round1(pkt.carrier_hz),
                                    rf_freq_hz,
                                    text: String::from_utf8_lossy(&env.payload).into_owned(),
                                })
                            } else {
                                None
                            }
                        };
                        if let Some(tg_ev) = deliver_tg {
                            if let Some(cb) = self.callbacks.lock().unwrap().on_talkgroup_rx.clone() {
                                cb(tg_ev);
                            }
                        }
                    }
                }
                // 3. Direct `#TALKGROUP` Roundtable Chat (`StreamId::Chat` to `#GROUP`)
                else if frame.stream_id == StreamId::Chat as u8 && dst_fmt.starts_with('#') {
                    let deliver_tg = {
                        let mut st = self.state.lock().unwrap();
                        if st.rx_relay_dedup.len() > 256 {
                            st.rx_relay_dedup.retain(|_, ts| {
                                now_mono.saturating_duration_since(*ts).as_secs_f64()
                                    <= RELAY_DEDUP_TTL_SEC
                            });
                        }
                        let key = (src_fmt.clone(), frame.seq, dst_fmt.clone());
                        let already_seen = st.rx_relay_dedup.get(&key).is_some_and(|t| {
                            now_mono.saturating_duration_since(*t).as_secs_f64()
                                <= RELAY_DEDUP_TTL_SEC
                        });
                        st.rx_relay_dedup.insert(key, now_mono);
                        let from_us = src_fmt.eq_ignore_ascii_case(&st.local_addr.format_call());
                        let is_joined = st.joined_talkgroups.contains(&dst_fmt);

                        if !from_us && !already_seen {
                            let rel_msg = LastRelayableMsg {
                                group: dst_fmt.clone(),
                                orig: src_fmt.clone(),
                                seq: frame.seq,
                                stream_id: frame.stream_id,
                                payload: frame.payload.clone(),
                                gear_id: hdr.gear_id,
                                carrier_hz: pkt.carrier_hz,
                            };
                            st.last_relayable_msg = Some(rel_msg.clone());
                            // Queue attended-only 1-hop auto-relay with randomized backoff for suppression
                            if !st.unattended
                                && st.relay_enabled
                                && !st.tx_hold
                                && st.accept_inbound_connects
                                && is_joined
                            {
                                let delay = st.rng.gen_uniform(
                                    RELAY_BACKOFF_MIN_SEC,
                                    RELAY_BACKOFF_MIN_SEC + RELAY_BACKOFF_SPAN_SEC,
                                );
                                if st.pending_auto_relays.len() >= MAX_PENDING_AUTO_RELAYS {
                                    st.pending_auto_relays.remove(0);
                                }
                                st.pending_auto_relays.push(PendingAutoRelay {
                                    msg: rel_msg,
                                    ready_at: now_mono + Duration::from_secs_f64(delay),
                                });
                            }
                        }

                        if !already_seen && (is_joined || st.monitor_dgrams) {
                            Some(TalkgroupRxEvent {
                                group: dst_fmt.clone(),
                                orig: src_fmt.clone(),
                                via: None,
                                hop: 0,
                                seq: frame.seq,
                                gear: hdr.gear_id,
                                snr_db: round2(rx.est_snr_db),
                                carrier_hz: round1(pkt.carrier_hz),
                                rf_freq_hz,
                                text: String::from_utf8_lossy(&frame.payload).into_owned(),
                            })
                        } else {
                            None
                        }
                    };
                    if let Some(tg_ev) = deliver_tg {
                        if let Some(cb) = self.callbacks.lock().unwrap().on_talkgroup_rx.clone() {
                            cb(tg_ev);
                        }
                    }
                }

                let (dgram_cb, meta_cb) = {
                    let cbs = self.callbacks.lock().unwrap();
                    (cbs.on_dgram_rx.clone(), cbs.on_dgram_rx_meta.clone())
                };
                if let Some(f) = dgram_cb {
                    f(frame.src.clone(), frame.stream_id, frame.payload.clone(), rx.est_snr_db);
                }
                if let Some(f) = meta_cb {
                    f(DgramRxMeta {
                        src: src_fmt,
                        dst: dst_fmt,
                        addressed_to_us,
                        broadcast: frame.dst.broadcast,
                        stream_id: frame.stream_id,
                        seq: frame.seq,
                        gear: hdr.gear_id,
                        rv: rx.rv,
                        harq_combined: rx.harq_combined,
                        ack_req: frame.is_ack_req(),
                        snr_db: round2(rx.est_snr_db),
                        evm_db: round2(rx.evm_db),
                        cfo_hz: round2(rx.total_cfo_hz),
                        carrier_hz: round1(pkt.carrier_hz),
                        rf_freq_hz,
                        delay_spread_ms: round3(rx.delay_spread_ms),
                        coherence: round3(rx.doppler_coherence),
                        ts_utc: spot
                            .get("ts_utc")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_owned(),
                        payload: frame.payload.clone(),
                    });
                }
            }
            self.emit_status();
            return;
        }

        if !addressed_to_us && !frame.dst.broadcast {
            return;
        }

        let is_from_peer = {
            let mut st = self.state.lock().unwrap();
            st.frames_rx += 1;
            let sess_matches = st.session_id == 0 || frame.session_id == st.session_id;
            let from_peer = st.peer_addr.as_ref() == Some(&frame.src)
                && (frame.ftype == FrameType::Connect || sess_matches);
            if from_peer {
                st.consecutive_link_timeouts = 0;
                st.last_peer_rx_mono = Some(self.clock.now());
                st.busy_tx_wait_since = None;
            }
            from_peer
        };
        if is_from_peer {
            self.backend.notify_peer_frame_decoded();
            if is_qsy_commit_evidence(frame.ftype) {
                self.maybe_commit_qsy_from_peer_frame();
            }
        }

        match frame.ftype {
            FrameType::IdFrame => {
                self.emit_status();
            }
            FrameType::Connect => {
                if !addressed_to_us {
                    return;
                }
                self.handle_connect(&frame, &hdr, &rx, &pkt);
            }
            FrameType::ConnBusy => {
                if !addressed_to_us {
                    return;
                }
                self.handle_conn_busy(&frame);
            }
            FrameType::ConnAck => {
                if !addressed_to_us {
                    return;
                }
                self.handle_conn_ack(&frame);
            }
            FrameType::Disconnect => {
                if !addressed_to_us {
                    return;
                }
                self.handle_disconnect(&frame);
            }
            FrameType::StreamResume => {
                if !addressed_to_us {
                    return;
                }
                self.handle_stream_resume(&frame, &rx);
            }
            FrameType::Sack => {
                if !addressed_to_us {
                    return;
                }
                self.handle_sack(&frame);
            }
            FrameType::Data => {
                if !addressed_to_us {
                    return;
                }
                self.handle_data(&frame, &rx, &pkt);
            }
            FrameType::DataBurst => {
                if !addressed_to_us {
                    return;
                }
                self.handle_data_burst(&frame, &rx, &pkt);
            }
            FrameType::QsyReq => {
                if !addressed_to_us {
                    return;
                }
                self.handle_qsy_req(&frame);
            }
            FrameType::QsyAck => {
                if !addressed_to_us {
                    return;
                }
                self.handle_qsy_ack(&frame);
            }
            FrameType::Dgram => {}
        }
    }

    fn rollback_qsy_to_old_freq(&self, now: MonoTime, reason: &str) {
        let info = {
            let mut st = self.state.lock().unwrap();
            match st.qsy_state.clone() {
                QsyState::Probing {
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    old_narrow,
                    target_narrow,
                    fallback_sec,
                    advisory,
                    ..
                } => {
                    st.pending_control_tx.retain(|c| {
                        !matches!(c.frame.ftype, FrameType::QsyReq | FrameType::QsyAck)
                    });
                    st.apply_qsy_narrow_locked(old_narrow);
                    st.qsy_state = QsyState::Idle;
                    // Refresh liveness timestamp so a QSY fallback never trips dead-peer timeout.
                    st.last_peer_rx_mono = Some(now);
                    st.consecutive_link_timeouts = 0;
                    Some((
                        qid,
                        peer,
                        old_freq_hz,
                        target_freq_hz,
                        target_narrow,
                        fallback_sec,
                        advisory,
                    ))
                }
                _ => None,
            }
        };
        let Some((qid, peer, old_hz, target_hz, target_narrow, fallback_sec, advisory)) = info
        else {
            return;
        };
        let (ok, detail) = self.backend.set_dial_freq_hz(old_hz);
        self.check_busy_context();
        self.trace(&format!(
            "[QSY] ROLLBACK qid={qid}: {:.4} -> {:.4} MHz ({reason}; cat_ok={ok}, {detail})",
            target_hz / 1e6,
            old_hz / 1e6
        ));
        self.emit_qsy(QsyPhaseEvent::new(
            "rolled_back",
            qid,
            peer,
            old_hz,
            target_hz,
            target_narrow,
            fallback_sec,
            false,
            advisory,
            Some(reason.to_owned()),
        ));
        self.emit_status();
    }

    /// Report (and, if the rig had already retuned, undo) a QSY that a session reset interrupted.
    fn finish_aborted_qsy(&self, prev: QsyState) {
        let (Some(qid), Some(old_hz), Some(target_hz)) =
            (prev.qid(), prev.old_freq_hz(), prev.target_freq_hz())
        else {
            return;
        };
        let (peer, narrow, fallback_sec) = match &prev {
            QsyState::Proposing { peer, target_narrow, fallback_sec, .. }
            | QsyState::AwaitingApproval { peer, target_narrow, fallback_sec, .. }
            | QsyState::TuningAfterAccept { peer, target_narrow, fallback_sec, .. }
            | QsyState::Probing { peer, target_narrow, fallback_sec, .. } => {
                (peer.clone(), *target_narrow, *fallback_sec)
            }
            QsyState::Idle => return,
        };
        let phase = if prev.is_probing() {
            // The rig is on the target: put it back where the operator left it. The session's
            // narrow/wide mode is restored by the disconnect path itself.
            let (ok, detail) = self.backend.set_dial_freq_hz(old_hz);
            self.check_busy_context();
            self.trace(&format!(
                "[QSY] ROLLBACK qid={qid}: session ended while probing — {:.4} -> {:.4} MHz (cat_ok={ok}, {detail})",
                target_hz / 1e6,
                old_hz / 1e6
            ));
            "rolled_back"
        } else {
            self.trace(&format!(
                "[QSY] Session ended during {} qid={qid} — QSY abandoned",
                prev.label()
            ));
            "cancelled"
        };
        self.emit_qsy(QsyPhaseEvent::new(
            phase,
            qid,
            peer,
            old_hz,
            target_hz,
            narrow,
            fallback_sec,
            false,
            prev.advisory(),
            Some("session_ended".into()),
        ));
        self.emit_status();
    }

    fn maybe_complete_qsy_tune_after_accept(&self, ctrl_id: u64) {
        let info = {
            let st = self.state.lock().unwrap();
            match &st.qsy_state {
                QsyState::TuningAfterAccept {
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    old_narrow,
                    target_narrow,
                    is_cross_band,
                    fallback_sec,
                    reason,
                    advisory,
                    accept_ctrl_id,
                    ..
                } if *accept_ctrl_id == ctrl_id => Some((
                    *qid,
                    peer.clone(),
                    *old_freq_hz,
                    *target_freq_hz,
                    *old_narrow,
                    *target_narrow,
                    *is_cross_band,
                    *fallback_sec,
                    reason.clone(),
                    advisory.clone(),
                )),
                _ => None,
            }
        };
        let Some((
            qid,
            peer,
            old_hz,
            target_hz,
            old_narrow,
            target_narrow,
            is_cross_band,
            fallback_sec,
            reason,
            advisory,
        )) = info
        else {
            return;
        };

        let (ok, detail) = self.backend.set_dial_freq_hz(target_hz);
        let now = self.clock.now();
        if !ok {
            {
                let mut st = self.state.lock().unwrap();
                if matches!(
                    &st.qsy_state,
                    QsyState::TuningAfterAccept { qid: q, accept_ctrl_id: cid, .. }
                        if *q == qid && *cid == ctrl_id
                ) {
                    st.qsy_state = QsyState::Idle;
                }
            }
            self.trace(&format!(
                "[QSY] CAT tune failed on responder qid={qid} ({:.4} MHz): {detail}",
                target_hz / 1e6
            ));
            self.emit_qsy(QsyPhaseEvent::new(
                "failed",
                qid,
                peer,
                old_hz,
                target_hz,
                target_narrow,
                fallback_sec,
                false,
                advisory,
                Some(format!("CAT tune failed: {detail}")),
            ));
            self.emit_status();
            return;
        }
        let still_active = {
            let mut st = self.state.lock().unwrap();
            let valid = st.link_state == LinkState::Connected
                && matches!(
                    &st.qsy_state,
                    QsyState::TuningAfterAccept { qid: q, accept_ctrl_id: cid, .. }
                        if *q == qid && *cid == ctrl_id
                );
            if valid {
                st.apply_qsy_narrow_locked(target_narrow);
                st.qsy_state = QsyState::Probing {
                    role: QsyRole::Responder,
                    qid,
                    peer: peer.clone(),
                    old_freq_hz: old_hz,
                    target_freq_hz: target_hz,
                    old_narrow,
                    target_narrow,
                    is_cross_band,
                    fallback_sec,
                    reason: reason.clone(),
                    advisory: advisory.clone(),
                    next_probe_at: None,
                    probes_sent: 0,
                    deadline: now + Duration::from_secs(fallback_sec as u64),
                };
            }
            valid
        };
        if !still_active {
            // Cancelled or disconnected while CAT was tuning: restore old_hz immediately.
            let _ = self.backend.set_dial_freq_hz(old_hz);
            self.check_busy_context();
            self.trace(&format!(
                "[QSY] Responder QSY qid={qid} was cancelled/ended during CAT tune — restored {:.4} MHz",
                old_hz / 1e6
            ));
            return;
        }
        self.check_busy_context();
        self.trace(&format!(
            "[QSY] Responder tuned to {:.4} MHz (qid={qid}), awaiting peer confirm within {}s",
            target_hz / 1e6,
            fallback_sec
        ));
        self.emit_qsy(QsyPhaseEvent::new(
            "probing",
            qid,
            peer,
            old_hz,
            target_hz,
            target_narrow,
            fallback_sec,
            false,
            advisory,
            if reason.is_empty() { None } else { Some(reason) },
        ));
        self.emit_status();
    }

    fn service_qsy_timers(&self, now: MonoTime) {
        enum TimerAction {
            None,
            Emit(QsyPhaseEvent, String),
            Rollback(&'static str),
        }
        let (aborted, guard_expired) = {
            let mut st = self.state.lock().unwrap();
            if st.link_state != LinkState::Connected && !st.qsy_state.is_idle() {
                let prev = std::mem::take(&mut st.qsy_state);
                st.qsy_aborted = Some(prev);
            }
            if st.link_state != LinkState::Connected {
                st.qsy_guard = None;
            }
            let aborted = st.qsy_aborted.take();
            let mut guard_expired = None;
            if let Some(g) = st.qsy_guard.clone() {
                if now >= g.deadline {
                    st.qsy_guard = None;
                    st.last_committed_qsy = None;
                    st.apply_qsy_narrow_locked(g.old_narrow);
                    st.last_peer_rx_mono = Some(now);
                    st.consecutive_link_timeouts = 0;
                    guard_expired = Some(g);
                } else if g.probes_sent < 2 && g.next_probe_at.is_some_and(|t| now >= t) {
                    // LBT-gated, like the initiator's probes.
                    st.queue_qsy_ack_locked(
                        g.qid,
                        QsyAckStage::Confirm,
                        true,
                        g.target_freq_hz as u64,
                        "",
                        false,
                        Some(g.target_freq_hz),
                    );
                    let sent = g.probes_sent + 1;
                    let gap = (g.fallback_sec as f64 * 0.3).max(2.0);
                    st.qsy_guard = Some(QsyCommitGuard {
                        probes_sent: sent,
                        next_probe_at: (sent < 2).then(|| now + Duration::from_secs_f64(gap)),
                        ..g
                    });
                }
            }
            (aborted, guard_expired)
        };
        if let Some(prev) = aborted {
            self.finish_aborted_qsy(prev);
        }
        if let Some(g) = guard_expired {
            let (ok, detail) = self.backend.set_dial_freq_hz(g.old_freq_hz);
            self.check_busy_context();
            self.trace(&format!(
                "[QSY] ROLLBACK qid={} after commit: peer never confirmed on {:.4} MHz -> {:.4} MHz (cat_ok={ok}, {detail})",
                g.qid,
                g.target_freq_hz / 1e6,
                g.old_freq_hz / 1e6
            ));
            self.emit_qsy(QsyPhaseEvent::new(
                "rolled_back",
                g.qid,
                g.peer,
                g.old_freq_hz,
                g.target_freq_hz,
                g.target_narrow,
                g.fallback_sec,
                false,
                g.advisory,
                Some("peer did not confirm commit on target frequency".into()),
            ));
            self.emit_status();
        }
        let action = {
            let mut st = self.state.lock().unwrap();
            if st.link_state != LinkState::Connected {
                return;
            }
            match st.qsy_state.clone() {
                QsyState::Idle => TimerAction::None,
                QsyState::TuningAfterAccept {
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    target_narrow,
                    fallback_sec,
                    advisory,
                    accept_ctrl_id,
                    deadline,
                    ..
                } => {
                    if now >= deadline {
                        st.pending_control_tx.retain(|c| c.id != accept_ctrl_id);
                        st.qsy_state = QsyState::Idle;
                        TimerAction::Emit(
                            QsyPhaseEvent::new(
                                "failed",
                                qid,
                                peer,
                                old_freq_hz,
                                target_freq_hz,
                                target_narrow,
                                fallback_sec,
                                false,
                                advisory,
                                Some("QSY_ACK accept was never transmitted".into()),
                            ),
                            format!(
                                "[QSY] Accept for qid={qid} was not transmitted within {QSY_ACCEPT_TX_TIMEOUT_SEC:.0}s — staying on {:.4} MHz",
                                old_freq_hz / 1e6
                            ),
                        )
                    } else {
                        TimerAction::None
                    }
                }
                QsyState::Proposing {
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    old_narrow,
                    target_narrow,
                    is_cross_band,
                    fallback_sec,
                    reason,
                    advisory,
                    next_retry_at,
                    retries_sent,
                    deadline,
                } => {
                    if now >= deadline {
                        st.pending_control_tx
                            .retain(|c| c.frame.ftype != FrameType::QsyReq);
                        st.qsy_state = QsyState::Idle;
                        TimerAction::Emit(
                            QsyPhaseEvent::new(
                                "failed",
                                qid,
                                peer,
                                old_freq_hz,
                                target_freq_hz,
                                target_narrow,
                                fallback_sec,
                                false,
                                advisory,
                                Some("peer did not respond to QSY_REQ".into()),
                            ),
                            format!("[QSY] Proposal qid={qid} timed out — staying on {:.4} MHz", old_freq_hz / 1e6),
                        )
                    } else if now >= next_retry_at
                        && retries_sent < 2
                        && st.qsy_req_still_queued_locked()
                    {
                        // The previous REQ hasn't gone on air yet: wait for it instead of stacking a
                        // second one behind it (its TX end re-arms the retry).
                        let retry_sec = qsy_proposal_timing(st.control_gear).0;
                        if let QsyState::Proposing { next_retry_at, .. } = &mut st.qsy_state {
                            *next_retry_at = now + Duration::from_secs_f64(retry_sec);
                        }
                        TimerAction::None
                    } else if now >= next_retry_at
                        && retries_sent < 2
                        && now + Duration::from_secs_f64(qsy_proposal_timing(st.control_gear).0)
                            <= deadline
                    {
                        if let Some(peer_addr) = st.peer_addr.clone() {
                            let seq = st.alloc_seq();
                            let mut frame =
                                L2Frame::new(FrameType::QsyReq, st.session_local_addr(), peer_addr);
                            frame.seq = seq;
                            frame.session_id = st.session_id;
                            frame.meta = pack_qsy_req_meta(&QsyReqPayload {
                                qid,
                                freq_hz: target_freq_hz as u64,
                                fallback_sec,
                                narrow: target_narrow,
                                reason: reason.clone(),
                            });
                            let ctrl_g = st.control_gear;
                            let c_hz = st.session_carrier_hz;
                            st.queue_control_tx_with_reply_locked(
                                frame,
                                ctrl_g,
                                c_hz,
                                true,
                                false,
                                Some(old_freq_hz),
                            );
                        }
                        st.qsy_state = QsyState::Proposing {
                            qid,
                            peer,
                            old_freq_hz,
                            target_freq_hz,
                            old_narrow,
                            target_narrow,
                            is_cross_band,
                            fallback_sec,
                            reason,
                            advisory,
                            next_retry_at: now
                                + Duration::from_secs_f64(qsy_proposal_timing(st.control_gear).0),
                            retries_sent: retries_sent + 1,
                            deadline,
                        };
                        TimerAction::None
                    } else {
                        TimerAction::None
                    }
                }
                QsyState::AwaitingApproval {
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    target_narrow,
                    fallback_sec,
                    advisory,
                    deadline,
                    ..
                } => {
                    if now >= deadline {
                        if let Some(peer_addr) = st.peer_addr.clone() {
                            let seq = st.alloc_seq();
                            let mut frame =
                                L2Frame::new(FrameType::QsyAck, st.session_local_addr(), peer_addr);
                            frame.seq = seq;
                            frame.session_id = st.session_id;
                            frame.meta = pack_qsy_ack_meta(&QsyAckPayload {
                                qid,
                                ok: false,
                                stage: QsyAckStage::Reject,
                                freq_hz: target_freq_hz as u64,
                                reason: "approval_timeout".into(),
                            });
                            let ctrl_g = st.control_gear;
                            let c_hz = st.session_carrier_hz;
                            st.queue_control_tx_with_reply_locked(
                                frame,
                                ctrl_g,
                                c_hz,
                                true,
                                false,
                                Some(old_freq_hz),
                            );
                        }
                        st.qsy_state = QsyState::Idle;
                        TimerAction::Emit(
                            QsyPhaseEvent::new(
                                "rejected",
                                qid,
                                peer,
                                old_freq_hz,
                                target_freq_hz,
                                target_narrow,
                                fallback_sec,
                                false,
                                advisory,
                                Some("approval_timeout".into()),
                            ),
                            format!("[QSY] Incoming request qid={qid} timed out without operator confirmation"),
                        )
                    } else {
                        TimerAction::None
                    }
                }
                QsyState::Probing {
                    role,
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    old_narrow,
                    target_narrow,
                    is_cross_band,
                    fallback_sec,
                    reason,
                    advisory,
                    next_probe_at,
                    probes_sent,
                    deadline,
                } => {
                    if now >= deadline {
                        TimerAction::Rollback("no contact on target frequency within fallback_sec")
                    } else if role == QsyRole::Initiator
                        && probes_sent < 2
                        && next_probe_at.is_some_and(|t| now >= t)
                    {
                        if let Some(peer_addr) = st.peer_addr.clone() {
                            let seq = st.alloc_seq();
                            let mut frame =
                                L2Frame::new(FrameType::QsyAck, st.session_local_addr(), peer_addr);
                            frame.seq = seq;
                            frame.session_id = st.session_id;
                            frame.meta = pack_qsy_ack_meta(&QsyAckPayload {
                                qid,
                                ok: true,
                                stage: QsyAckStage::Confirm,
                                freq_hz: target_freq_hz as u64,
                                reason: String::new(),
                            });
                            let ctrl_g = st.control_gear;
                            let c_hz = st.session_carrier_hz;
                            // LBT-gated (`session_bound = false`) so we never key on top of a busy target slot.
                            st.queue_control_tx_with_reply_locked(
                                frame,
                                ctrl_g,
                                c_hz,
                                false,
                                false,
                                Some(target_freq_hz),
                            );
                        }
                        let new_sent = probes_sent + 1;
                        let next_t = if new_sent < 2 {
                            let retry_gap = (fallback_sec as f64 * 0.45).max(2.0);
                            Some(now + Duration::from_secs_f64(retry_gap))
                        } else {
                            None
                        };
                        st.qsy_state = QsyState::Probing {
                            role,
                            qid,
                            peer,
                            old_freq_hz,
                            target_freq_hz,
                            old_narrow,
                            target_narrow,
                            is_cross_band,
                            fallback_sec,
                            reason,
                            advisory,
                            next_probe_at: next_t,
                            probes_sent: new_sent,
                            deadline,
                        };
                        TimerAction::None
                    } else {
                        TimerAction::None
                    }
                }
            }
        };

        match action {
            TimerAction::None => {}
            TimerAction::Emit(ev, msg) => {
                self.trace(&msg);
                self.emit_qsy(ev);
                self.emit_status();
            }
            TimerAction::Rollback(reason) => {
                self.rollback_qsy_to_old_freq(now, reason);
            }
        }
    }

    fn maybe_commit_qsy_from_peer_frame(&self) {
        let now = self.clock.now();
        let mut cleared_guard: Option<QsyCommitGuard> = None;
        let ev = {
            let mut st = self.state.lock().unwrap();
            match st.qsy_state.clone() {
                QsyState::Probing {
                    role,
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    target_narrow,
                    fallback_sec,
                    advisory,
                    ..
                } => {
                    st.last_committed_qsy = Some((role, qid));
                    st.last_peer_rx_mono = Some(now);
                    st.qsy_state = QsyState::Idle;
                    if role == QsyRole::Initiator {
                        // Let the responder end its post-commit guard.
                        st.queue_qsy_ack_locked(
                            qid,
                            QsyAckStage::Commit,
                            true,
                            target_freq_hz as u64,
                            "",
                            true,
                            Some(target_freq_hz),
                        );
                    }
                    Some(QsyPhaseEvent::new(
                        "committed",
                        qid,
                        peer,
                        old_freq_hz,
                        target_freq_hz,
                        target_narrow,
                        fallback_sec,
                        false,
                        advisory,
                        None,
                    ))
                }
                _ => {
                    // Session traffic from the initiator on the target ends our guard.
                    cleared_guard = st.qsy_guard.take();
                    None
                }
            }
        };
        if let Some(g) = cleared_guard {
            self.trace(&format!(
                "[QSY] Guard cleared qid={}: peer traffic heard on {:.4} MHz",
                g.qid,
                g.target_freq_hz / 1e6
            ));
        }
        if let Some(ev) = ev {
            self.trace(&format!(
                "[QSY] COMMITTED qid={} on {:.4} MHz (peer session traffic verified)",
                ev.qid,
                ev.to_hz / 1e6
            ));
            self.emit_qsy(ev);
            self.emit_status();
        }
    }

    fn handle_qsy_req(&self, frame: &L2Frame) {
        let req = match unpack_qsy_req_meta(&frame.meta) {
            Ok(r) => r,
            Err(e) => {
                self.trace(&format!("[QSY] Ignoring malformed QSY_REQ: {e}"));
                return;
            }
        };
        let has_live_cat = self.backend.has_live_cat_freq();
        let old_freq_opt = self.backend.get_dial_freq_hz();
        let now = self.clock.now();

        let (ev_opt, trace_msg) = 'decide: {
            let mut st = self.state.lock().unwrap();
            if st.link_state != LinkState::Connected
                || st.session_id == 0
                || frame.session_id != st.session_id
                || st.peer_addr.as_ref() != Some(&frame.src)
            {
                return;
            }
            let peer_str = frame.src.format_call();
            let target_hz = req.freq_hz as f64;

            // Duplicate QSY_REQ for a peer-originated transaction that is active or already
            // committed. Our own qids are a separate namespace and never match here.
            if st.qsy_state.responder_qid() == Some(req.qid) {
                return;
            }
            if st.last_committed_qsy == Some((QsyRole::Responder, req.qid)) {
                return;
            }

            let send_reject = |st: &mut EngineState, code: &str, dial_ctx: Option<f64>| {
                let seq = st.alloc_seq();
                let mut f = L2Frame::new(FrameType::QsyAck, st.session_local_addr(), frame.src.clone());
                f.seq = seq;
                f.session_id = st.session_id;
                f.meta = pack_qsy_ack_meta(&QsyAckPayload {
                    qid: req.qid,
                    ok: false,
                    stage: QsyAckStage::Reject,
                    freq_hz: req.freq_hz,
                    reason: code.to_owned(),
                });
                let ctrl_g = st.control_gear;
                let c_hz = st.session_carrier_hz;
                st.queue_control_tx_with_reply_locked(f, ctrl_g, c_hz, true, false, dial_ctx);
            };

            if !st.qsy_state.is_idle() {
                send_reject(&mut st, "qsy_busy", old_freq_opt);
                return;
            }
            // Receiving a fresh QSY_REQ from the peer proves it already committed any prior
            // QSY on this frequency, so clear an armed post-commit guard before starting anew.
            st.qsy_guard = None;
            if !has_live_cat || old_freq_opt.is_none() {
                send_reject(&mut st, "no_cat", old_freq_opt);
                let ev = QsyPhaseEvent::new(
                    "rejected",
                    req.qid,
                    peer_str.clone(),
                    old_freq_opt.unwrap_or(0.0),
                    target_hz,
                    req.narrow,
                    req.fallback_sec,
                    false,
                    None,
                    Some("no_cat".into()),
                );
                break 'decide (
                    Some(ev),
                    format!("[QSY] Rejected QSY_REQ from {peer_str} (qid={}): no live CAT", req.qid),
                );
            }
            let old_hz = old_freq_opt.unwrap();
            if st.narrow_locked && !req.narrow {
                st.regulatory_blocks += 1;
                send_reject(&mut st, "narrow_locked", Some(old_hz));
                let ev = QsyPhaseEvent::new(
                    "rejected",
                    req.qid,
                    peer_str.clone(),
                    old_hz,
                    target_hz,
                    req.narrow,
                    req.fallback_sec,
                    false,
                    None,
                    Some("narrow_locked".into()),
                );
                break 'decide (
                    Some(ev),
                    format!("[QSY] Rejected wide QSY_REQ from {peer_str}: --narrow-only locked"),
                );
            }

            let probe_gear = if req.narrow { GearId::N1 } else { GearId::G1 };
            let probe_carrier_hz = if req.narrow {
                st.session_carrier_hz
            } else {
                USB_CARRIER_HZ as f64
            };
            let dec = evaluate_tx_policy_with_profile(
                &st.profile,
                st.enforce_bandplan,
                TxPolicyInput {
                    unattended: st.unattended,
                    narrow_locked: st.narrow_locked,
                    dial_hz: Some(target_hz),
                    has_live_cat: true,
                    gear: probe_gear,
                    carrier_hz: probe_carrier_hz,
                    tx_kind: "data",
                    stream_id: Some(StreamId::Chat as u8),
                    is_interrogation_reply: st.connect_originator == "remote",
                },
            );
            if !dec.allowed {
                st.regulatory_blocks += 1;
                send_reject(&mut st, "bandplan_blocked", Some(old_hz));
                let ev = QsyPhaseEvent::new(
                    "rejected",
                    req.qid,
                    peer_str.clone(),
                    old_hz,
                    target_hz,
                    req.narrow,
                    req.fallback_sec,
                    false,
                    Some(dec.reason.clone()),
                    Some("bandplan_blocked".into()),
                );
                break 'decide (
                    Some(ev),
                    format!(
                        "[QSY] Rejected QSY_REQ from {peer_str} to {:.4} MHz: {}",
                        target_hz / 1e6,
                        dec.reason
                    ),
                );
            }

            let advisory = evaluate_bandplan_advisory(
                &st.profile,
                Some(target_hz),
                probe_carrier_hz,
                req.narrow,
            )
            .map(|a| a.message);
            let old_band = freq_to_band_name(old_hz);
            let new_band = freq_to_band_name(target_hz);
            let is_cross_band = old_band != new_band || old_band.is_none();
            let delta_hz = (target_hz - old_hz).abs();
            let same_band_auto =
                !is_cross_band && delta_hz <= QSY_SAME_BAND_AUTO_MAX_DELTA_HZ && st.qsy_config.auto_accept_same_band;
            let cross_band_auto = is_cross_band && st.qsy_config.band_is_whitelisted(new_band);

            if advisory.is_none() && (same_band_auto || cross_band_auto) {
                let seq = st.alloc_seq();
                let mut f = L2Frame::new(FrameType::QsyAck, st.session_local_addr(), frame.src.clone());
                f.seq = seq;
                f.session_id = st.session_id;
                f.meta = pack_qsy_ack_meta(&QsyAckPayload {
                    qid: req.qid,
                    ok: true,
                    stage: QsyAckStage::Accept,
                    freq_hz: req.freq_hz,
                    reason: String::new(),
                });
                let ctrl_g = st.control_gear;
                let c_hz = st.session_carrier_hz;
                let accept_ctrl_id =
                    st.queue_control_tx_with_reply_locked(f, ctrl_g, c_hz, true, false, Some(old_hz));
                let old_narrow = st.narrow_only;
                st.qsy_state = QsyState::TuningAfterAccept {
                    qid: req.qid,
                    peer: peer_str.clone(),
                    old_freq_hz: old_hz,
                    target_freq_hz: target_hz,
                    old_narrow,
                    target_narrow: req.narrow,
                    is_cross_band,
                    fallback_sec: req.fallback_sec,
                    reason: req.reason.clone(),
                    advisory: None,
                    accept_ctrl_id,
                    deadline: now + Duration::from_secs_f64(QSY_ACCEPT_TX_TIMEOUT_SEC),
                };
                let ev = QsyPhaseEvent::new(
                    "accepted",
                    req.qid,
                    peer_str.clone(),
                    old_hz,
                    target_hz,
                    req.narrow,
                    req.fallback_sec,
                    false,
                    None,
                    if req.reason.is_empty() { None } else { Some(req.reason) },
                );
                (
                    Some(ev),
                    format!(
                        "[QSY] Auto-accepted QSY_REQ from {peer_str} qid={}: {:.4} -> {:.4} MHz",
                        req.qid,
                        old_hz / 1e6,
                        target_hz / 1e6
                    ),
                )
            } else if st.unattended {
                let code = if advisory.is_some() {
                    "bandplan_advisory"
                } else if is_cross_band {
                    "cross_band_denied"
                } else {
                    "manual_confirm_required"
                };
                send_reject(&mut st, code, Some(old_hz));
                let ev = QsyPhaseEvent::new(
                    "rejected",
                    req.qid,
                    peer_str.clone(),
                    old_hz,
                    target_hz,
                    req.narrow,
                    req.fallback_sec,
                    false,
                    advisory,
                    Some(code.into()),
                );
                (
                    Some(ev),
                    format!(
                        "[QSY] Unattended rejected QSY_REQ from {peer_str} qid={} ({:.4} MHz): {code}",
                        req.qid,
                        target_hz / 1e6
                    ),
                )
            } else {
                let old_narrow = st.narrow_only;
                st.qsy_state = QsyState::AwaitingApproval {
                    qid: req.qid,
                    peer: peer_str.clone(),
                    old_freq_hz: old_hz,
                    target_freq_hz: target_hz,
                    old_narrow,
                    target_narrow: req.narrow,
                    is_cross_band,
                    fallback_sec: req.fallback_sec,
                    reason: req.reason.clone(),
                    advisory: advisory.clone(),
                    deadline: now + Duration::from_secs_f64(QSY_APPROVAL_TIMEOUT_SEC),
                };
                let ev = QsyPhaseEvent::new(
                    "incoming_request",
                    req.qid,
                    peer_str.clone(),
                    old_hz,
                    target_hz,
                    req.narrow,
                    req.fallback_sec,
                    true,
                    advisory,
                    if req.reason.is_empty() { None } else { Some(req.reason) },
                );
                (
                    Some(ev),
                    format!(
                        "[QSY] Incoming QSY_REQ from {peer_str} qid={}: {:.4} -> {:.4} MHz (awaiting operator approval)",
                        req.qid,
                        old_hz / 1e6,
                        target_hz / 1e6
                    ),
                )
            }
        };

        if !trace_msg.is_empty() {
            self.trace(&trace_msg);
        }
        if let Some(ev) = ev_opt {
            self.emit_qsy(ev);
        }
        self.emit_status();
    }

    fn handle_qsy_ack(&self, frame: &L2Frame) {
        let ack = match unpack_qsy_ack_meta(&frame.meta) {
            Ok(a) => a,
            Err(e) => {
                self.trace(&format!("[QSY] Ignoring malformed QSY_ACK: {e}"));
                return;
            }
        };
        let now = self.clock.now();

        enum AckOutcome {
            None,
            TuneInitiator {
                qid: u16,
                peer: String,
                old_hz: f64,
                target_hz: f64,
                old_narrow: bool,
                target_narrow: bool,
                is_cross_band: bool,
                fallback_sec: u16,
                reason: String,
                advisory: Option<String>,
            },
            Emit(QsyPhaseEvent, String),
            Trace(String),
            Rollback,
        }

        let outcome = {
            let mut st = self.state.lock().unwrap();
            if st.link_state != LinkState::Connected
                || st.session_id == 0
                || frame.session_id != st.session_id
                || st.peer_addr.as_ref() != Some(&frame.src)
            {
                return;
            }

            match ack.stage {
                QsyAckStage::Accept if ack.ok => match st.qsy_state.clone() {
                    QsyState::Proposing {
                        qid,
                        peer,
                        old_freq_hz,
                        target_freq_hz,
                        old_narrow,
                        target_narrow,
                        is_cross_band,
                        fallback_sec,
                        reason,
                        advisory,
                        ..
                    } if qid == ack.qid => {
                        st.pending_control_tx
                            .retain(|c| c.frame.ftype != FrameType::QsyReq);
                        AckOutcome::TuneInitiator {
                            qid,
                            peer,
                            old_hz: old_freq_hz,
                            target_hz: target_freq_hz,
                            old_narrow,
                            target_narrow,
                            is_cross_band,
                            fallback_sec,
                            reason,
                            advisory,
                        }
                    }
                    _ => AckOutcome::None,
                },
                QsyAckStage::Confirm if ack.ok => match st.qsy_state.clone() {
                    QsyState::Probing {
                        role,
                        qid,
                        peer,
                        old_freq_hz,
                        target_freq_hz,
                        old_narrow,
                        target_narrow,
                        fallback_sec,
                        advisory,
                        ..
                    } if qid == ack.qid => {
                        if role == QsyRole::Responder {
                            // Heard the initiator on the target: reply, commit, and guard
                            // until the initiator shows it committed too.
                            st.queue_qsy_ack_locked(
                                qid,
                                QsyAckStage::Confirm,
                                true,
                                target_freq_hz as u64,
                                "",
                                true,
                                Some(target_freq_hz),
                            );
                            let gap = (fallback_sec as f64 * 0.3).max(2.0);
                            st.qsy_guard = Some(QsyCommitGuard {
                                qid,
                                peer: peer.clone(),
                                old_freq_hz,
                                target_freq_hz,
                                old_narrow,
                                target_narrow,
                                fallback_sec,
                                advisory: advisory.clone(),
                                next_probe_at: Some(now + Duration::from_secs_f64(gap)),
                                probes_sent: 0,
                                deadline: now + Duration::from_secs(fallback_sec as u64),
                            });
                        } else {
                            // Heard the responder's reply: it has committed. Tell it we did too.
                            st.queue_qsy_ack_locked(
                                qid,
                                QsyAckStage::Commit,
                                true,
                                target_freq_hz as u64,
                                "",
                                true,
                                Some(target_freq_hz),
                            );
                        }
                        st.last_committed_qsy = Some((role, qid));
                        st.last_peer_rx_mono = Some(now);
                        st.qsy_state = QsyState::Idle;
                        AckOutcome::Emit(
                            QsyPhaseEvent::new(
                                "committed",
                                qid,
                                peer,
                                old_freq_hz,
                                target_freq_hz,
                                target_narrow,
                                fallback_sec,
                                false,
                                advisory,
                                None,
                            ),
                            format!(
                                "[QSY] COMMITTED qid={qid}: {:.4} -> {:.4} MHz",
                                old_freq_hz / 1e6,
                                target_freq_hz / 1e6
                            ),
                        )
                    }
                    QsyState::Idle => {
                        // A repeat probe for a transaction we already committed: the peer missed
                        // our reply. The responder answers `confirm`, the initiator `commit`.
                        let dial_ctx = self.backend.cached_dial_freq_hz();
                        match st.last_committed_qsy {
                            Some((QsyRole::Responder, q)) if q == ack.qid => {
                                st.queue_qsy_ack_locked(
                                    q,
                                    QsyAckStage::Confirm,
                                    true,
                                    ack.freq_hz,
                                    "",
                                    true,
                                    dial_ctx,
                                );
                            }
                            Some((QsyRole::Initiator, q)) if q == ack.qid => {
                                st.queue_qsy_ack_locked(
                                    q,
                                    QsyAckStage::Commit,
                                    true,
                                    ack.freq_hz,
                                    "",
                                    true,
                                    dial_ctx,
                                );
                            }
                            _ => {}
                        }
                        AckOutcome::None
                    }
                    _ => AckOutcome::None,
                },
                QsyAckStage::Commit if ack.ok => {
                    if st.qsy_guard.as_ref().is_some_and(|g| g.qid == ack.qid)
                        && st.last_committed_qsy == Some((QsyRole::Responder, ack.qid))
                    {
                        st.qsy_guard = None;
                        AckOutcome::Trace(format!(
                            "[QSY] Peer confirmed commit qid={} — guard cleared",
                            ack.qid
                        ))
                    } else {
                        AckOutcome::None
                    }
                }
                QsyAckStage::Reject if st.qsy_state.responder_qid() == Some(ack.qid) => {
                    // The initiator cancelled a transaction we are responding to.
                    match st.qsy_state.clone() {
                        QsyState::Probing { .. } => AckOutcome::Rollback,
                        QsyState::AwaitingApproval {
                            qid,
                            peer,
                            old_freq_hz,
                            target_freq_hz,
                            target_narrow,
                            fallback_sec,
                            advisory,
                            ..
                        }
                        | QsyState::TuningAfterAccept {
                            qid,
                            peer,
                            old_freq_hz,
                            target_freq_hz,
                            target_narrow,
                            fallback_sec,
                            advisory,
                            ..
                        } => {
                            st.pending_control_tx
                                .retain(|c| c.frame.ftype != FrameType::QsyAck);
                            st.qsy_state = QsyState::Idle;
                            AckOutcome::Emit(
                                QsyPhaseEvent::new(
                                    "cancelled",
                                    qid,
                                    peer.clone(),
                                    old_freq_hz,
                                    target_freq_hz,
                                    target_narrow,
                                    fallback_sec,
                                    false,
                                    advisory,
                                    Some("peer_cancelled".into()),
                                ),
                                format!("[QSY] Peer {peer} cancelled QSY qid={qid}"),
                            )
                        }
                        _ => AckOutcome::None,
                    }
                }
                QsyAckStage::Reject
                | QsyAckStage::Accept
                | QsyAckStage::Confirm
                | QsyAckStage::Commit => {
                    match st.qsy_state.clone() {
                        QsyState::Proposing {
                            qid,
                            peer,
                            old_freq_hz,
                            target_freq_hz,
                            target_narrow,
                            fallback_sec,
                            advisory,
                            ..
                        } if qid == ack.qid => {
                            st.pending_control_tx
                                .retain(|c| c.frame.ftype != FrameType::QsyReq);
                            st.qsy_state = QsyState::Idle;
                            let why = if ack.reason.is_empty() {
                                "peer_rejected".to_owned()
                            } else {
                                ack.reason.clone()
                            };
                            AckOutcome::Emit(
                                QsyPhaseEvent::new(
                                    "rejected",
                                    qid,
                                    peer.clone(),
                                    old_freq_hz,
                                    target_freq_hz,
                                    target_narrow,
                                    fallback_sec,
                                    false,
                                    advisory,
                                    Some(why.clone()),
                                ),
                                format!("[QSY] Peer {peer} rejected QSY qid={qid}: {why}"),
                            )
                        }
                        _ => AckOutcome::None,
                    }
                }
            }
        };

        match outcome {
            AckOutcome::None => {}
            AckOutcome::Trace(msg) => self.trace(&msg),
            AckOutcome::Rollback => self.rollback_qsy_to_old_freq(now, "peer_cancelled"),
            AckOutcome::Emit(ev, msg) => {
                self.trace(&msg);
                self.emit_qsy(ev);
                self.emit_status();
            }
            AckOutcome::TuneInitiator {
                qid,
                peer,
                old_hz,
                target_hz,
                old_narrow,
                target_narrow,
                is_cross_band,
                fallback_sec,
                reason,
                advisory,
            } => {
                let (ok, detail) = self.backend.set_dial_freq_hz(target_hz);
                if !ok {
                    {
                        let mut st = self.state.lock().unwrap();
                        if matches!(&st.qsy_state, QsyState::Proposing { qid: q, .. } if *q == qid) {
                            st.qsy_state = QsyState::Idle;
                        }
                    }
                    self.trace(&format!(
                        "[QSY] Initiator CAT tune failed qid={qid} ({:.4} MHz): {detail}",
                        target_hz / 1e6
                    ));
                    self.emit_qsy(QsyPhaseEvent::new(
                        "failed",
                        qid,
                        peer,
                        old_hz,
                        target_hz,
                        target_narrow,
                        fallback_sec,
                        false,
                        advisory,
                        Some(format!("CAT tune failed: {detail}")),
                    ));
                    self.emit_status();
                    return;
                }
                let still_active = {
                    let mut st = self.state.lock().unwrap();
                    let valid = st.link_state == LinkState::Connected
                        && matches!(&st.qsy_state, QsyState::Proposing { qid: q, .. } if *q == qid);
                    if valid {
                        st.apply_qsy_narrow_locked(target_narrow);
                        st.qsy_state = QsyState::Probing {
                            role: QsyRole::Initiator,
                            qid,
                            peer: peer.clone(),
                            old_freq_hz: old_hz,
                            target_freq_hz: target_hz,
                            old_narrow,
                            target_narrow,
                            is_cross_band,
                            fallback_sec,
                            reason: reason.clone(),
                            advisory: advisory.clone(),
                            next_probe_at: Some(now + Duration::from_secs_f64(QSY_SETTLE_DELAY_SEC)),
                            probes_sent: 0,
                            deadline: now + Duration::from_secs(fallback_sec as u64),
                        };
                    }
                    valid
                };
                if !still_active {
                    let _ = self.backend.set_dial_freq_hz(old_hz);
                    self.check_busy_context();
                    self.trace(&format!(
                        "[QSY] Initiator QSY qid={qid} was cancelled/ended during CAT tune — restored {:.4} MHz",
                        old_hz / 1e6
                    ));
                    return;
                }
                self.check_busy_context();
                self.trace(&format!(
                    "[QSY] Initiator tuned to {:.4} MHz (qid={qid}), probing peer within {}s",
                    target_hz / 1e6,
                    fallback_sec
                ));
                self.emit_qsy(QsyPhaseEvent::new(
                    "probing",
                    qid,
                    peer,
                    old_hz,
                    target_hz,
                    target_narrow,
                    fallback_sec,
                    false,
                    advisory,
                    if reason.is_empty() { None } else { Some(reason) },
                ));
                self.emit_status();
            }
        }
    }

    fn handle_connect(
        &self,
        frame: &L2Frame,
        hdr: &ohf_phy::BurstHeader,
        rx: &HarqRxResult,
        pkt: &RxBurstPacket,
    ) {
        let dial_hz = self.backend.get_dial_freq_hz();
        let cached_dial = self.backend.cached_dial_freq_hz();
        let has_live_cat = self.backend.has_live_cat_freq();
        let rx_slot_hz = if hdr.narrow_mode {
            pkt.carrier_hz
        } else {
            USB_CARRIER_HZ as f64
        };

        let mut traces: Vec<String> = Vec::new();
        let mut notify_peer = false;
        let mut emit_s = false;
        let mut old_peer: Option<String> = None;

        {
            let mut st = self.state.lock().unwrap();
            if !st.accept_inbound_connects {
                return;
            }
            if st.tx_hold {
                traces.push(format!(
                    "[TX-HOLD] Ignored inbound CONNECT from {} while TX Hold is ON",
                    frame.src.format_call()
                ));
            } else if matches!(st.link_state, LinkState::Connected | LinkState::Connecting)
                && st.peer_addr.as_ref().is_some_and(|p| p != &frame.src)
            {
                let (probing, probe_msg) = st.probe_silent_peer_locked(self.clock.now());
                if let Some(m) = probe_msg {
                    traces.push(m);
                }
                if probing {
                    traces.push(format!(
                        "[L2] Deferred CONNECT from {}: probing silent peer {}",
                        frame.src.format_call(),
                        st.peer_addr.as_ref().unwrap().format_call()
                    ));
                } else {
                    let active_peer = st.peer_addr.as_ref().unwrap().format_call();
                    traces.push(format!(
                        "[L2] Busy ({} with {active_peer}) — rejecting CONNECT from {} with CONN_BUSY",
                        st.link_state.as_str(),
                        frame.src.format_call()
                    ));
                    let caller_key = frame.src.format_call();
                    let now_b = self.clock.now();
                    let cooled = st
                        .busy_reply_sent
                        .get(&caller_key)
                        .is_none_or(|t| now_b.saturating_duration_since(*t).as_secs_f64() >= CONN_BUSY_COOLDOWN_SEC);
                    if cooled {
                        st.busy_reply_sent.insert(caller_key, now_b);
                        if st.busy_reply_sent.len() > 64 {
                            st.busy_reply_sent
                                .retain(|_, ts| now_b.saturating_duration_since(*ts).as_secs_f64() <= 60.0);
                        }
                        let mut force_n_busy = hdr.narrow_mode || st.narrow_only || st.narrow_locked;
                        let mut allow_busy_tx = true;
                        if st.unattended {
                            if (!has_live_cat && st.profile.rules.unattended_requires_cat)
                                || dial_hz.is_none_or(|d| d <= 0.0)
                            {
                                allow_busy_tx = false;
                            } else if let Some(d) = dial_hz {
                                if !in_profile_acds_wide(&st.profile, d, rx_slot_hz, GearId::G1) {
                                    force_n_busy = true;
                                    if !in_profile_acds_narrow(&st.profile, d, rx_slot_hz, GearId::N1) {
                                        allow_busy_tx = false;
                                    }
                                }
                            }
                        }
                        if allow_busy_tx {
                            st.last_interrogation_mono = Some(now_b);
                            let (busy_gear, _) =
                                st.reply_and_rec_gear_locked(rx, force_n_busy, st.control_gear);
                            let seq = st.alloc_seq();
                            let mut busy_frame =
                                L2Frame::new(FrameType::ConnBusy, frame.dst.clone(), frame.src.clone());
                            busy_frame.seq = seq;
                            busy_frame.session_id = frame.session_id;
                            busy_frame.flags = FrameFlags {
                                eot_id: true,
                                narrow: force_n_busy,
                                ..Default::default()
                            }
                            .to_u8();
                            busy_frame.meta = vec![
                                cbor_kv("ack_seq", CborValue::Integer((frame.seq as i64).into())),
                                cbor_kv("reason", CborValue::Text("busy".to_owned())),
                                cbor_kv("peer", CborValue::Text(active_peer)),
                            ];
                            st.queue_control_tx_locked(busy_frame, busy_gear, rx_slot_hz, false, cached_dial);
                        }
                    }
                }
            } else {
                let is_dup_connect = st.link_state == LinkState::Connected
                    && st.peer_addr.as_ref() == Some(&frame.src)
                    && ((frame.session_id != 0 && frame.session_id == st.session_id)
                        || (frame.session_id == 0 && st.last_connect_seq == Some(frame.seq)));

                let mut reg_blocked = false;
                let mut force_session_narrow = false;
                if st.unattended {
                    if (!has_live_cat && st.profile.rules.unattended_requires_cat)
                        || dial_hz.is_none_or(|d| d <= 0.0)
                    {
                        st.regulatory_blocks += 1;
                        traces.push(
                            "[REGULATORY] Inbound CONNECT ignored in --unattended mode: live CAT dial frequency is unknown or stale.".to_owned(),
                        );
                        reg_blocked = true;
                    } else if let Some(d) = dial_hz {
                        let allow_wide = !st.narrow_locked
                            && !st.base_narrow_only
                            && !hdr.narrow_mode
                            && in_profile_acds_wide(&st.profile, d, rx_slot_hz, GearId::G1);
                        if !allow_wide {
                            if !in_profile_acds_narrow(&st.profile, d, rx_slot_hz, GearId::N1) {
                                st.regulatory_blocks += 1;
                                traces.push(format!(
                                    "[REGULATORY] Inbound CONNECT ignored at {:.4} MHz in --unattended mode under {}: outside authorized unattended data subbands.",
                                    d / 1e6,
                                    st.profile.name
                                ));
                                reg_blocked = true;
                            } else {
                                force_session_narrow = true;
                            }
                        }
                    }
                } else {
                    let effective_base_narrow = if is_dup_connect {
                        st.narrow_only
                    } else {
                        st.base_narrow_only
                    };
                    if (st.narrow_locked
                        || frame.is_narrow()
                        || (hdr.narrow_mode && (rx_slot_hz - USB_CARRIER_HZ as f64).abs() > 50.0))
                        && !effective_base_narrow
                    {
                        force_session_narrow = true;
                    }
                }

                if !reg_blocked {
                    if !is_dup_connect {
                        if let Some(cw) = &st.pending_cw_id {
                            if cw.ends_disconnect {
                                st.pending_cw_id = None;
                            }
                        }
                        st.pending_control_tx.retain(|c| !c.ends_disconnect);
                        st.restore_base_narrow_mode_locked();
                    }
                    if force_session_narrow && !st.narrow_only {
                        st.session_forced_narrow = true;
                        st.narrow_only = true;
                        st.acm = AcmController::new(GearId::N1, GearId::G0, GearId::N3, true, true, 0.35);
                        st.control_gear = GearId::N1;
                    }
                    if !is_dup_connect {
                        let crossed_id = if st.link_state == LinkState::Connecting
                            && st.peer_addr.as_ref() == Some(&frame.src)
                        {
                            st.session_id
                        } else {
                            0
                        };
                        old_peer = st.reset_session_state_locked(false);
                        let mut sid = if frame.session_id != 0 {
                            frame.session_id
                        } else {
                            st.alloc_session_id()
                        };
                        if crossed_id != 0 {
                            sid = sid.min(crossed_id);
                        }
                        st.session_id = sid;
                        st.last_disconnect_reason.clear();
                    }
                    notify_peer = true;
                    let now_i = self.clock.now();
                    st.last_interrogation_mono = Some(now_i);
                    st.last_peer_rx_mono = Some(now_i);
                    st.peer_addr = Some(frame.src.clone());
                    st.active_called_addr = Some(frame.dst.clone());
                    st.connect_originator = "remote".to_owned();
                    st.session_carrier_hz = rx_slot_hz;
                    st.last_connect_seq = Some(frame.seq);
                    st.link_state = LinkState::Connected;

                    st.peer_supports_zstd = meta_string_list(frame, "comp")
                        .iter()
                        .any(|s| s == "zstd");
                    st.peer_capabilities = peer_caps_with_flags(frame);
                    st.peer_wide_n1_bridge = frame.flags & FLAG_WIDE_N1_BRIDGE != 0;

                    let (reply_gear, rec_gear) =
                        st.reply_and_rec_gear_locked(rx, st.narrow_only, st.control_gear);
                    let peer_rec = st.rec_gear_for_peer_locked(rec_gear, st.narrow_only);
                    st.acm
                        .update_from_feedback(None, None, Some(rec_gear), true, 0);

                    let comp_vals: Vec<CborValue> = supported_comp_names()
                        .into_iter()
                        .map(|s| CborValue::Text(s.to_owned()))
                        .collect();
                    let cap_vals: Vec<CborValue> = st
                        .capabilities
                        .iter()
                        .map(|s| CborValue::Text(s.clone()))
                        .collect();
                    let seq = st.alloc_seq();
                    let mut reply =
                        L2Frame::new(FrameType::ConnAck, st.session_local_addr(), frame.src.clone());
                    reply.seq = seq;
                    reply.session_id = st.session_id;
                    reply.flags = FrameFlags {
                        eot_id: true,
                        narrow: st.narrow_only,
                        ..Default::default()
                    }
                    .to_u8();
                    reply.meta = vec![
                        cbor_kv("ack_seq", CborValue::Integer((frame.seq as i64).into())),
                        cbor_kv("snr", CborValue::Integer((rx.est_snr_db.round() as i64).into())),
                        cbor_kv("evm", CborValue::Integer((rx.evm_db.round() as i64).into())),
                        cbor_kv("rec_gear", CborValue::Text(peer_rec.as_str().to_owned())),
                        cbor_kv("comp", CborValue::Array(comp_vals)),
                        cbor_kv("caps", CborValue::Array(cap_vals)),
                    ];
                    reply.flags |= FLAG_WIDE_N1_BRIDGE | FLAG_STREAM_ABORT_CAP;
                    let sess_c = st.session_carrier_hz;
                    st.queue_control_tx_locked(reply, reply_gear, sess_c, true, cached_dial);
                    emit_s = true;
                }
            }
        }

        if let Some(old_cs) = old_peer {
            self.phy.lock().unwrap().clear_peer_entries(&old_cs);
        }
        if notify_peer {
            self.backend.notify_peer_frame_decoded();
        }
        for m in traces {
            self.trace(&m);
        }
        if emit_s {
            self.emit_state();
        }
    }

    fn handle_conn_busy(&self, frame: &L2Frame) {
        let mut trace_msg = None;
        let mut log_info = None;
        let mut old_peer = None;
        let mut emit_s = false;
        {
            let mut st = self.state.lock().unwrap();
            let sess_ok = st.session_id == 0 || frame.session_id == st.session_id;
            let ack_seq = frame.meta_get("ack_seq").and_then(cbor_as_i64);
            let seq_ok = st.in_flight.as_ref().is_none_or(|inf| {
                ack_seq == Some(inf.seq as i64)
                    || (st.session_id != 0 && frame.session_id == st.session_id)
            });
            if st.link_state == LinkState::Connecting
                && st.peer_addr.as_ref() == Some(&frame.src)
                && sess_ok
                && seq_ok
            {
                let reason = frame
                    .meta_get("reason")
                    .and_then(cbor_as_str)
                    .unwrap_or("busy")
                    .to_owned();
                let busy_peer = frame
                    .meta_get("peer")
                    .and_then(cbor_as_str)
                    .unwrap_or("")
                    .to_owned();
                let with_s = if busy_peer.is_empty() {
                    String::new()
                } else {
                    format!(" with {busy_peer}")
                };
                trace_msg = Some(format!(
                    "[L2] {} rejected CONNECT ({reason}{with_s}) — returning to IDLE",
                    frame.src.format_call()
                ));
                log_info = Some((frame.src.format_call(), reason.clone(), busy_peer));
                old_peer = st.reset_session_state_locked(false);
                st.last_disconnect_reason = reason;
                st.link_state = LinkState::Idle;
                st.peer_addr = None;
                st.connect_originator.clear();
                st.session_carrier_hz = USB_CARRIER_HZ as f64;
                st.restore_base_narrow_mode_locked();
                emit_s = true;
            }
        }
        if let Some(old_cs) = old_peer {
            self.phy.lock().unwrap().clear_peer_entries(&old_cs);
        }
        if let Some(m) = trace_msg {
            self.trace(&m);
        }
        if let Some((dst, reason, busy_peer)) = log_info {
            if let Some(logger) = &self.logger {
                let mut m = JsonMap::new();
                m.insert("dst".to_owned(), json!(dst));
                m.insert("reason".to_owned(), json!(reason));
                m.insert("busy_peer".to_owned(), json!(busy_peer));
                logger.log_event("conn_busy", m);
            }
        }
        if emit_s {
            self.emit_state();
        }
    }

    fn handle_conn_ack(&self, frame: &L2Frame) {
        let mut emit_s = false;
        {
            let mut st = self.state.lock().unwrap();
            let ack_seq = frame.meta_get("ack_seq").and_then(cbor_as_i64);
            let matched = st.link_state == LinkState::Connecting
                && st.peer_addr.as_ref() == Some(&frame.src)
                && st.in_flight.as_ref().is_some_and(|inf| {
                    ack_seq == Some(inf.seq as i64)
                        || (st.session_id != 0 && frame.session_id == st.session_id)
                });
            if matched {
                if frame.session_id != 0 {
                    st.session_id = frame.session_id;
                }
                st.in_flight = None;
                st.link_state = LinkState::Connected;
                if frame.is_narrow() && !st.narrow_only {
                    st.session_forced_narrow = true;
                    st.narrow_only = true;
                    st.acm = AcmController::new(GearId::N1, GearId::G0, GearId::N3, true, true, 0.35);
                    st.control_gear = GearId::N1;
                }
                st.peer_supports_zstd = meta_string_list(frame, "comp")
                    .iter()
                    .any(|s| s == "zstd");
                st.peer_capabilities = peer_caps_with_flags(frame);
                st.peer_wide_n1_bridge = frame.flags & FLAG_WIDE_N1_BRIDGE != 0;
                let snr = frame.meta_get("snr").and_then(cbor_as_f64);
                let evm = frame.meta_get("evm").and_then(cbor_as_f64);
                let rec = frame
                    .meta_get("rec_gear")
                    .and_then(cbor_as_str)
                    .and_then(GearId::from_str_id);
                st.acm.update_from_feedback(snr, evm, rec, true, 0);
                if let Some(r) = rec {
                    st.acm.update_from_feedback(None, None, Some(r), true, 0);
                }
                emit_s = true;
            }
        }
        if emit_s {
            self.emit_state();
        }
    }

    fn handle_disconnect(&self, frame: &L2Frame) {
        let dial_hz = self.backend.cached_dial_freq_hz();
        let mut ignored_trace = None;
        let mut old_peer = None;
        let mut emit_s = false;
        {
            let mut st = self.state.lock().unwrap();
            let sess_ok = st.session_id == 0 || frame.session_id == st.session_id;
            if st.link_state == LinkState::Idle
                || st.peer_addr.as_ref() != Some(&frame.src)
                || !sess_ok
            {
                ignored_trace = Some(format!(
                    "[L2] Ignored DISCONNECT from {} (sid=0x{:04x}, active=0x{:04x})",
                    frame.src.format_call(),
                    frame.session_id,
                    st.session_id
                ));
            } else {
                // Holds Disconnecting until the final EOT ID goes out (see end_session_after_eot_locked).
                old_peer = st.end_session_after_eot_locked(self.clock.now(), 0.15, dial_hz);
                st.last_disconnect_reason = "peer_disconnect".to_owned();
                emit_s = true;
            }
        }
        if let Some(old_cs) = old_peer {
            self.phy.lock().unwrap().clear_peer_entries(&old_cs);
        }
        if let Some(m) = ignored_trace {
            self.trace(&m);
        }
        if emit_s {
            self.emit_state();
        }
    }

    /// Re-send a STREAM_RESUME abort the peer has not SACKed within `2 x ack_timeout_sec` of it
    /// leaving the control queue, up to [`MAX_ABORT_RETRIES`] times. The peer handles repeats
    /// idempotently (see `handle_stream_resume`).
    fn service_abort_retries(&self, now: MonoTime) {
        let dial_hz = self.backend.cached_dial_freq_hz();
        let mut st = self.state.lock().unwrap();
        if st.unacked_aborts.is_empty() {
            return;
        }
        if st.link_state != LinkState::Connected {
            st.unacked_aborts.clear();
            return;
        }
        // Do not re-queue a STREAM_RESUME abort while a data/control frame is in flight:
        // retransmitting it mid-exchange collides with the peer's returning SACK in half-duplex
        // (seen in the 2026-12-19 K5PO<->NT7S 15m log, 8-13 ms behind NT7S's SACKs).
        // This cannot starve retries during continuous traffic: `run_tick` handles the SACK
        // (clearing `in_flight`) before calling this, and only arms the next data frame later in
        // the same tick. Python `_service_abort_retries` mirrors this deferral.
        if st.in_flight.is_some() {
            return;
        }
        let timeout = Duration::from_secs_f64((st.ack_timeout_sec * 2.0).max(1.0));
        let mut resend = Vec::new();
        let queued: Vec<u16> = st
            .pending_control_tx
            .iter()
            .filter(|p| p.frame.ftype == FrameType::StreamResume)
            .map(|p| p.frame.seq)
            .collect();
        st.unacked_aborts.retain_mut(|u| {
            if queued.contains(&u.seq) {
                u.sent_at = None;
                return true;
            }
            let Some(sent) = u.sent_at else {
                u.sent_at = Some(now);
                return true;
            };
            if now.saturating_duration_since(sent) < timeout {
                return true;
            }
            if u.retries >= MAX_ABORT_RETRIES {
                return false;
            }
            u.retries += 1;
            u.sent_at = None;
            resend.push(u.frame.clone());
            true
        });
        for frame in resend {
            let ctrl_g = st.control_gear;
            let c_hz = st.session_carrier_hz;
            st.queue_control_tx_locked(frame, ctrl_g, c_hz, true, dial_hz);
        }
    }

    fn handle_stream_resume(&self, frame: &L2Frame, rx: &HarqRxResult) {
        let dial_hz = self.backend.cached_dial_freq_hz();
        let rx_off = frame
            .meta_get("rx_offset")
            .and_then(cbor_as_i64)
            .unwrap_or(0)
            .max(0) as u64;
        let is_abort = frame
            .meta_get("abort")
            .and_then(cbor_as_bool)
            .unwrap_or(false);
        let peer_side = frame
            .meta_get("side")
            .and_then(cbor_as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let peer_epoch = frame
            .meta_get("epoch")
            .and_then(cbor_as_i64)
            .map(|e| (e & 1) as u8);
        let (ok, reply_slot, sess_id, abort_local_side) = {
            let mut st = self.state.lock().unwrap();
            let sess_ok = st.session_id == 0 || frame.session_id == st.session_id;
            if st.link_state != LinkState::Connected
                || st.peer_addr.as_ref() != Some(&frame.src)
                || !sess_ok
            {
                (false, USB_CARRIER_HZ as f64, 0, None)
            } else if is_abort && st.peer_abort_seqs.contains(&(frame.stream_id, frame.seq)) {
                // A re-send of an abort we already applied (our SACK was lost): SACK it again, but
                // never re-apply it to whatever transfer has started since.
                (true, st.session_carrier_hz, st.session_id, Some(DUPLICATE_ABORT))
            } else if is_abort
                && peer_side == "tx"
                && peer_epoch.is_some_and(|next| {
                    st.streams.get(&frame.stream_id).is_some_and(|s| {
                        // Already receiving the peer's next transfer on `next`: ignore completely
                        // (including suppressing `on_stream_abort`, which would otherwise tell
                        // `AutoFileReceiver` to wipe the active next file's `.part` buffer).
                        !s.rx_closed
                            && s.rx_epoch == next
                            && (s.rx_offset > 0 || !s.rx_ooo.is_empty())
                    })
                })
            {
                st.remember_peer_abort_locked(frame.stream_id, frame.seq);
                (true, st.session_carrier_hz, st.session_id, Some(DUPLICATE_ABORT))
            } else if is_abort
                && peer_side == "tx"
                && peer_epoch.is_some_and(|next| {
                    st.streams.get(&frame.stream_id).is_some_and(|s| {
                        // Nothing to reset: closed on `next ^ 1` (completed or already aborted;
                        // re-marking a completed file as aborted would answer its retransmits with
                        // aborts), or open on `next` with no bytes received yet.
                        (s.rx_closed && s.rx_epoch == next ^ 1) || (!s.rx_closed && s.rx_epoch == next)
                    })
                })
            {
                st.remember_peer_abort_locked(frame.stream_id, frame.seq);
                (true, st.session_carrier_hz, st.session_id, Some("rx"))
            } else if is_abort
                && peer_side != "tx"
                && st.unacked_aborts.iter().any(|u| {
                    u.frame.stream_id == frame.stream_id
                        && u.frame.meta_get("side").and_then(cbor_as_str) == Some("tx")
                })
            {
                // The peer has not seen our own (newer) TX abort yet, so its RX abort is based on a
                // stale epoch. Re-send our abort now instead of wiping whatever we queued since.
                let pending = st
                    .unacked_aborts
                    .iter()
                    .find(|u| {
                        u.frame.stream_id == frame.stream_id
                            && u.frame.meta_get("side").and_then(cbor_as_str) == Some("tx")
                    })
                    .map(|u| u.frame.clone());
                if let Some(abort_frame) = pending {
                    let already_queued =
                        st.pending_control_tx.iter().any(|p| p.frame.seq == abort_frame.seq);
                    if !already_queued {
                        let ctrl_g = st.control_gear;
                        let c_hz = st.session_carrier_hz;
                        st.queue_control_tx_locked(abort_frame, ctrl_g, c_hz, true, dial_hz);
                    }
                }
                st.remember_peer_abort_locked(frame.stream_id, frame.seq);
                (true, st.session_carrier_hz, st.session_id, Some(DUPLICATE_ABORT))
            } else if is_abort && peer_side == "tx" {
                st.remember_peer_abort_locked(frame.stream_id, frame.seq);
                // Peer aborted its outgoing transfer -> reset our RX stream and accept only the
                // peer's next epoch, so late bursts of the aborted file are dropped and the next
                // file is never mistaken for one (whatever our `rx_epoch` happened to be).
                let s = st.get_or_create_stream_locked(frame.stream_id);
                s.rx_offset = 0;
                s.rx_fin_offset = None;
                s.rx_ooo.clear();
                s.rx_closed = true;
                s.rx_aborted = true;
                s.rx_epoch = match peer_epoch {
                    Some(next) => next ^ 1,
                    None => s.rx_epoch,
                };
                (true, st.session_carrier_hz, st.session_id, Some("rx"))
            } else {
                if is_abort {
                    st.remember_peer_abort_locked(frame.stream_id, frame.seq);
                }
                let s = st.get_or_create_stream_locked(frame.stream_id);
                s.tx_offset = rx_off;
                s.tx_acked_offset = rx_off;
                s.tx_buf.clear();
                if is_abort {
                    // Peer aborted its incoming transfer: restart on the epoch it now accepts.
                    s.tx_closed = false;
                    s.tx_epoch = match peer_epoch {
                        Some(next) => next,
                        None => (s.tx_epoch & 1) ^ 1,
                    };
                    st.purge_stream_tx_locked(frame.stream_id);
                } else {
                    st.retry_subframes
                        .retain(|sf| sf.stream_id != frame.stream_id);
                }
                (
                    true,
                    st.session_carrier_hz,
                    st.session_id,
                    if is_abort { Some("tx") } else { None },
                )
            }
        };
        if !ok {
            return;
        }
        if abort_local_side == Some(DUPLICATE_ABORT) {
            self.trace(&format!(
                "[L2] Ignored duplicate stream #{} abort from {} (already applied)",
                frame.stream_id,
                frame.src.format_call()
            ));
        } else if let Some(local_side) = abort_local_side {
            let dir_lbl = if local_side == "tx" { "outgoing" } else { "incoming" };
            self.trace(&format!(
                "[L2] Peer {} aborted {dir_lbl} stream #{} ({})",
                frame.src.format_call(),
                frame.stream_id,
                port_name(frame.stream_id)
            ));
            let cb = self.callbacks.lock().unwrap().on_stream_abort.clone();
            if let Some(f) = cb {
                f(frame.stream_id, local_side.to_owned(), "peer".to_owned());
            }
            self.emit_status();
        } else {
            let cb = self.callbacks.lock().unwrap().on_stream_resume_req.clone();
            if let Some(f) = cb {
                f(frame.stream_id, rx_off);
            }
        }
        self.send_sack(
            frame.src.clone(),
            frame.seq,
            true,
            0,
            rx,
            None,
            reply_slot,
            sess_id,
            None,
            0,
            false,
            false,
        );
    }

    fn handle_sack(&self, frame: &L2Frame) {
        let cached_dial = self.backend.cached_dial_freq_hz();
        let ack_seq = frame.meta_get("ack_seq").and_then(cbor_as_i64).unwrap_or(-1);
        let ok = frame.meta_get("ok").and_then(cbor_as_bool).unwrap_or(false);
        let next_rv = frame
            .meta_get("next_rv")
            .and_then(cbor_as_i64)
            .unwrap_or(0)
            .clamp(0, 3) as u8;
        let ack_bitmap = frame
            .meta_get("ack_bitmap")
            .and_then(cbor_as_i64)
            .unwrap_or(0) as u16;
        let sub_count = frame
            .meta_get("sub_count")
            .and_then(cbor_as_i64)
            .unwrap_or(0) as usize;
        let peer_snr = frame.meta_get("snr").and_then(cbor_as_f64);
        let peer_evm = frame.meta_get("evm").and_then(cbor_as_f64);
        let rec_gear_str = frame.meta_get("rec_gear").and_then(cbor_as_str).map(ToOwned::to_owned);
        let rec_gear = rec_gear_str.as_deref().and_then(GearId::from_str_id);
        if let Some(raw_rg) = rec_gear_str.as_deref() {
            if !raw_rg.is_empty() && rec_gear.is_none() {
                self.trace(&format!(
                    "[L2] Ignoring unparseable SACK rec_gear={raw_rg:?} from {}",
                    frame.src.format_call()
                ));
            }
        }

        let mut dgram_ack_evt: Option<DgramAckInfo> = None;
        let mut tx_check_gear: Option<GearId> = None;
        let mut partial_trace: Option<String> = None;

        {
            let mut st = self.state.lock().unwrap();
            let sess_ok = st.session_id == 0 || frame.session_id == st.session_id;
            if sess_ok && st.peer_addr.as_ref() == Some(&frame.src) {
                st.unacked_aborts.retain(|u| i64::from(u.seq) != ack_seq);
            }
            let matches_inf = st.in_flight.as_ref().is_some_and(|inf| {
                inf.seq as i64 == ack_seq
                    && st.peer_addr.as_ref() == Some(&frame.src)
                    && sess_ok
            });
            if matches_inf {
                let inf = st.in_flight.clone().unwrap();
                // Normalize narrow 400-Hz peer SNR/EVM onto the wide 2500-Hz ACM scale when
                // operating on the wide ladder (`G0`/`N1` fallback inside a wide session).
                let (acm_snr, acm_evm) = if !st.narrow_only && inf.gear_id.is_narrow() {
                    (
                        peer_snr.map(|s| s - NARROW_SNR_OFFSET_DB),
                        peer_evm.map(|e| e + NARROW_SNR_OFFSET_DB),
                    )
                } else {
                    (peer_snr, peer_evm)
                };
                if acm_snr.is_some() {
                    st.outbound_report_at = Some(self.clock.now());
                }
                if ok {
                    let rv_used = if inf.attempts > 1 && !inf.had_harq_nack && inf.rv == 3 {
                        1
                    } else {
                        inf.rv
                    };
                    if !inf.subframes.is_empty() {
                        for sf in &inf.subframes {
                            if let Some(s) = st.streams.get_mut(&sf.stream_id) {
                                s.tx_acked_offset =
                                    s.tx_acked_offset.max(sf.stream_offset + sf.raw_data.len() as u64);
                            }
                        }
                    } else if inf.frame.ftype == FrameType::Data {
                        if let Some(s) = st.streams.get_mut(&inf.frame.stream_id) {
                            s.tx_acked_offset = s.tx_acked_offset.max(
                                inf.frame.stream_offset as u64 + inf.raw_payload_len as u64,
                            );
                        }
                    }
                    st.in_flight = None;
                    tx_check_gear = Some(inf.gear_id);
                    st.acm
                        .update_from_feedback(acm_snr, acm_evm, rec_gear, true, rv_used);
                } else if inf.frame.ftype == FrameType::DataBurst
                    && sub_count == inf.subframes.len()
                    && ack_bitmap != 0
                {
                    let mut missing = Vec::new();
                    let mut acked_n = 0usize;
                    for (idx_sf, sf) in inf.subframes.into_iter().enumerate() {
                        if (ack_bitmap & (1u16 << idx_sf)) != 0 {
                            acked_n += 1;
                            if let Some(s) = st.streams.get_mut(&sf.stream_id) {
                                s.tx_acked_offset =
                                    s.tx_acked_offset.max(sf.stream_offset + sf.raw_data.len() as u64);
                            }
                        } else {
                            missing.push(sf);
                        }
                    }
                    let n_miss = missing.len();
                    if !missing.is_empty() {
                        missing.append(&mut st.retry_subframes);
                        st.retry_subframes = missing;
                    }
                    st.in_flight = None;
                    tx_check_gear = Some(inf.gear_id);
                    partial_trace = Some(format!(
                        "[L2] Partial SACK seq={ack_seq}: {acked_n}/{sub_count} subframes ACKed, retrying {n_miss} selectively"
                    ));
                    st.acm
                        .update_from_feedback(acm_snr, acm_evm, rec_gear, true, 1);
                } else if let Some(inf_mut) = st.in_flight.as_mut() {
                    inf_mut.rv = next_rv;
                    inf_mut.peer_has_rv0 = inf_mut.rv >= 1;
                    inf_mut.had_harq_nack = true;
                    inf_mut.nack_ready = true;
                    // Intermediate HARQ NACK: update SNR/EVM EWMA and hold gear (rv_used=1) so the
                    // final ACK/failure applies the single intended downshift rather than downshifting
                    // repeatedly on every RV step of the same frame.
                    if acm_snr.is_some() {
                        st.acm
                            .update_from_feedback(acm_snr, acm_evm, None, true, 1);
                    }
                }
            } else if ack_seq >= 0 {
                let seq_u16 = ack_seq as u16;
                if let Some((_, dgram_gear)) = st.recent_ack_req_dgrams.remove(&seq_u16) {
                    if ok {
                        tx_check_gear = Some(dgram_gear);
                    }
                    dgram_ack_evt = Some(DgramAckInfo {
                        src: frame.src.format_call(),
                        ack_seq: seq_u16,
                        ok,
                        snr_db: peer_snr,
                        evm_db: peer_evm,
                        rec_gear: rec_gear_str,
                    });
                } else if st.link_state == LinkState::Connected
                    && st.peer_addr.as_ref() == Some(&frame.src)
                    && sess_ok
                    && (peer_snr.is_some() || rec_gear.is_some())
                {
                    // The report is on our last SACK burst: put a narrow (G0/N1) SACK's SNR/EVM on
                    // the wide 2500-Hz ACM scale like the in-flight path does.
                    let sack_gear = st
                        .last_sent_sack
                        .as_ref()
                        .filter(|ls| ls.sack_seq == seq_u16)
                        .map(|ls| ls.gear_id);
                    let (fb_snr, fb_evm) =
                        if !st.narrow_only && sack_gear.is_some_and(GearId::is_narrow) {
                            (
                                peer_snr.map(|s| s - NARROW_SNR_OFFSET_DB),
                                peer_evm.map(|e| e + NARROW_SNR_OFFSET_DB),
                            )
                        } else {
                            (peer_snr, peer_evm)
                        };
                    if sack_gear.is_some() && fb_snr.is_some() {
                        st.outbound_report_at = Some(self.clock.now());
                    }
                    st.acm.update_from_feedback(
                        fb_snr,
                        fb_evm,
                        rec_gear,
                        ok,
                        if ok { 0 } else { 3 },
                    );
                    // Asymmetric HF path (#39): if the peer NACKed our last SACK (e.g., we sent a
                    // G2 fast SACK over a QRP reverse path), immediately re-send that SACK at our
                    // robust control gear (G1/G0) instead of making the peer wait out ack_timeout.
                    if !ok {
                        let retry_info = st.last_sent_sack.as_mut().and_then(|ls| {
                            if ls.sack_seq == seq_u16 && !ls.retried {
                                ls.retried = true;
                                Some((ls.frame.clone(), ls.carrier_hz, ls.sess_bound))
                            } else {
                                None
                            }
                        });
                        if let Some((mut retry_frame, c_hz, s_bound)) = retry_info {
                            let fallback_gear = if rec_gear == Some(GearId::G0) {
                                GearId::G0
                            } else {
                                st.control_gear
                            };
                            retry_frame.seq = st.alloc_seq();
                            st.queue_control_tx_locked(
                                retry_frame,
                                fallback_gear,
                                c_hz,
                                s_bound,
                                cached_dial,
                            );
                        }
                    }
                }
            }
        }

        if let Some(m) = partial_trace {
            self.trace(&m);
        }
        if let Some(g) = tx_check_gear {
            if peer_snr.is_some() || peer_evm.is_some() {
                let mut st = self.state.lock().unwrap();
                st.peer_report_seq = st.peer_report_seq.wrapping_add(1);
                st.last_peer_rx_snr_db = peer_snr;
                st.last_peer_rx_evm_db = peer_evm;
                st.last_peer_tx_gear = Some(g);
            }
            self.record_tx_quality(peer_evm, g, &frame.src.format_call());
        }
        if let Some(evt) = dgram_ack_evt {
            let cb = self.callbacks.lock().unwrap().on_dgram_ack.clone();
            if let Some(f) = cb {
                f(evt);
            }
        }
        self.emit_status();
    }

    fn handle_data(&self, frame: &L2Frame, rx: &HarqRxResult, pkt: &RxBurstPacket) {
        let cached_dial = self.backend.cached_dial_freq_hz();
        let (ok, reply_slot, sess_id, stale_trace, force_robust) = {
            let mut st = self.state.lock().unwrap();
            let sess_ok = st.session_id == 0 || frame.session_id == st.session_id;
            if st.link_state != LinkState::Connected
                || st.peer_addr.as_ref() != Some(&frame.src)
                || !sess_ok
            {
                let tr = Self::maybe_reply_stale_disconnect_locked(&mut st, self.clock.now(), frame, rx, pkt, cached_dial);
                (false, USB_CARRIER_HZ as f64, 0, tr, false)
            } else {
                let is_dup = st.last_data_ack_seq == Some(frame.seq);
                if is_dup
                    && st.last_sent_sack.as_ref().is_some_and(|ls| ls.gear_id == GearId::G2)
                    && st.acm.snr_ewma_db.is_none()
                {
                    let cg = st.control_gear;
                    st.acm.set_gear(cg);
                }
                // If this DATA belongs to an aborted RX epoch (our initial abort frame was lost or
                // collided), re-emit STREAM_RESUME(abort) instead of SACKing ok=true into /dev/null.
                let aborted_next = st.streams.get(&frame.stream_id).and_then(|s| {
                    (s.rx_closed
                        && s.rx_aborted
                        && (frame.tx_epoch() & 1) == (s.rx_epoch & 1))
                        .then_some((s.rx_epoch & 1) ^ 1)
                });
                if let Some(next_ep) = aborted_next {
                    st.sack_yield_until = None;
                    st.queue_rx_abort_reply_locked(frame.stream_id, next_ep, cached_dial);
                    return;
                }
                st.last_data_ack_seq = Some(frame.seq);
                (true, st.session_carrier_hz, st.session_id, None, is_dup)
            }
        };
        if let Some(m) = stale_trace {
            self.trace(&m);
        }
        if !ok {
            return;
        }
        let expect_followup = !frame.is_urgent() && !frame.is_fin();
        self.send_sack(
            frame.src.clone(),
            frame.seq,
            true,
            0,
            rx,
            None,
            reply_slot,
            sess_id,
            None,
            0,
            force_robust,
            expect_followup,
        );
        let delivered = {
            let mut st = self.state.lock().unwrap();
            st.deliver_stream_subframe_locked(
                frame.seq,
                -1,
                frame.stream_id,
                frame.stream_offset as u64,
                &frame.payload,
                frame.comp_alg(),
                frame.is_fin(),
                frame.is_urgent(),
                frame.tx_epoch(),
            )
        };
        self.flush_deferred_traces();
        let cb = self.callbacks.lock().unwrap().on_stream_data.clone();
        if let Some(f) = cb {
            for (sid, off, chunk, fin) in delivered {
                f(sid, off, chunk, fin);
            }
        }
        self.emit_status();
    }

    fn handle_data_burst(&self, frame: &L2Frame, rx: &HarqRxResult, pkt: &RxBurstPacket) {
        let cached_dial = self.backend.cached_dial_freq_hz();
        let (ok, reply_slot, sess_id, stale_trace, force_robust, has_aborted_sub) = {
            let mut st = self.state.lock().unwrap();
            let sess_ok = st.session_id == 0 || frame.session_id == st.session_id;
            if st.link_state != LinkState::Connected
                || st.peer_addr.as_ref() != Some(&frame.src)
                || !sess_ok
            {
                let tr = Self::maybe_reply_stale_disconnect_locked(&mut st, self.clock.now(), frame, rx, pkt, cached_dial);
                (false, USB_CARRIER_HZ as f64, 0, tr, false, false)
            } else {
                let mut aborted_streams: Vec<(u8, u8)> = Vec::new();
                let mut non_aborted_count = 0usize;
                for sf in &frame.subframes {
                    let ab = st.streams.get(&sf.stream_id).and_then(|s| {
                        (s.rx_closed
                            && s.rx_aborted
                            && (sf.tx_epoch() & 1) == (s.rx_epoch & 1))
                            .then_some((s.rx_epoch & 1) ^ 1)
                    });
                    if let Some(next_ep) = ab {
                        if !aborted_streams.iter().any(|(sid, _)| *sid == sf.stream_id) {
                            aborted_streams.push((sf.stream_id, next_ep));
                        }
                    } else {
                        non_aborted_count += 1;
                    }
                }
                if !aborted_streams.is_empty() && non_aborted_count == 0 {
                    // Pure aborted-stream burst: re-emit STREAM_RESUME(abort) instead of SACKing
                    // ok=true so the sender halts within one burst even after fade/collision.
                    st.sack_yield_until = None;
                    for (sid, next_ep) in aborted_streams {
                        st.queue_rx_abort_reply_locked(sid, next_ep, cached_dial);
                    }
                    return;
                }
                let had_aborted = !aborted_streams.is_empty();
                for (sid, next_ep) in aborted_streams {
                    st.queue_rx_abort_reply_locked(sid, next_ep, cached_dial);
                }
                let is_dup = st.last_data_ack_seq == Some(frame.seq);
                if is_dup
                    && st.last_sent_sack.as_ref().is_some_and(|ls| ls.gear_id == GearId::G2)
                    && st.acm.snr_ewma_db.is_none()
                {
                    let cg = st.control_gear;
                    st.acm.set_gear(cg);
                }
                st.last_data_ack_seq = Some(frame.seq);
                (true, st.session_carrier_hz, st.session_id, None, is_dup, had_aborted)
            }
        };
        if let Some(m) = stale_trace {
            self.trace(&m);
        }
        if !ok {
            return;
        }
        let n_subs = frame.subframes.len();
        let full_bm = if n_subs > 0 {
            ((1u32 << n_subs) - 1) as u16
        } else {
            0
        };
        let any_fin = frame.subframes.iter().any(SubFrame::is_fin);
        self.send_sack(
            frame.src.clone(),
            frame.seq,
            true,
            0,
            rx,
            None,
            reply_slot,
            sess_id,
            Some(full_bm),
            n_subs as u8,
            force_robust,
            !any_fin && !has_aborted_sub,
        );
        if any_fin || has_aborted_sub {
            self.state.lock().unwrap().sack_yield_until = None;
        }
        let mut delivered_b = Vec::new();
        {
            let mut st = self.state.lock().unwrap();
            for (sub_i, sf) in frame.subframes.iter().enumerate() {
                delivered_b.extend(st.deliver_stream_subframe_locked(
                    frame.seq,
                    sub_i as i16,
                    sf.stream_id,
                    sf.stream_offset as u64,
                    &sf.payload,
                    sf.comp_alg(),
                    sf.is_fin(),
                    sf.is_urgent(),
                    sf.tx_epoch(),
                ));
            }
        }
        self.flush_deferred_traces();
        let cb = self.callbacks.lock().unwrap().on_stream_data.clone();
        if let Some(f) = cb {
            for (sid, off, chunk, fin) in delivered_b {
                f(sid, off, chunk, fin);
            }
        }
        self.emit_status();
    }
}

// ---------------------------------------------------------------------------
// Small pure helpers
// ---------------------------------------------------------------------------

fn insert_rx_channel_fields(m: &mut JsonMap<String, JsonValue>, rx: &HarqRxResult) {
    if !rx.ch_h_profile_db.is_empty() {
        // Widen through f64 rounding: serde_json stores f32 as `f as f64`, which would log
        // `-1.2000000476837158` instead of Python's `-1.2`.
        let prof: Vec<f64> = rx
            .ch_h_profile_db
            .iter()
            .map(|&v| (f64::from(v) * 10.0).round() / 10.0)
            .collect();
        m.insert("h_profile_db".to_owned(), json!(prof));
    }
    m.insert("doppler_hz".to_owned(), json!(round2(rx.est_doppler_hz)));
    m.insert("blanked_frac".to_owned(), json!(round4(rx.blanked_fraction)));
    if rx.est_noise_var.is_finite() && rx.est_noise_var > 0.0 {
        m.insert("noise_var".to_owned(), json!(rx.est_noise_var));
    }
}

#[allow(clippy::too_many_arguments)]
fn check_drop_condition(
    now: MonoTime,
    held_since: Option<MonoTime>,
    ctx_dial_hz: Option<f64>,
    dial: Option<f64>,
    ctx_narrow: bool,
    cur_narrow: bool,
    ctx_ignore_busy: bool,
    cur_ignore: bool,
    timeout: f64,
    tx_hold: bool,
    max_hold_sec: Option<f64>,
) -> Option<(&'static str, String)> {
    if let Some(since) = held_since {
        let held = now.saturating_duration_since(since).as_secs_f64();
        if timeout > 0.0 && held >= timeout {
            let reason = if !tx_hold {
                format!("channel stayed busy {timeout:.0} s")
            } else {
                format!("TX Hold / busy for {timeout:.0} s")
            };
            return Some(("expired", reason));
        }
        if let Some(cap) = max_hold_sec {
            if held >= cap {
                return Some((
                    "expired",
                    format!("DISCONNECT held {cap:.0} s; session closed locally"),
                ));
            }
        }
    }
    if let (Some(c_dial), Some(cur_dial)) = (ctx_dial_hz, dial) {
        if (cur_dial - c_dial).abs() >= 100.0 {
            return Some((
                "canceled",
                format!(
                    "frequency changed ({:.4} -> {:.4} MHz)",
                    c_dial / 1e6,
                    cur_dial / 1e6
                ),
            ));
        }
    }
    if ctx_narrow != cur_narrow {
        return Some(("canceled", "mode changed (wide/narrow)".to_owned()));
    }
    if ctx_ignore_busy && !cur_ignore {
        return Some(("canceled", "BUSY override turned off".to_owned()));
    }
    None
}

fn normalize_tx_expire(value: f64) -> f64 {
    if !value.is_finite() || value <= 0.0 {
        0.0
    } else {
        value.max(1.0)
    }
}

fn port_name(stream_id: u8) -> String {
    match StreamId::from_u8(stream_id) {
        Some(StreamId::RawCq) => "RAW_CQ".to_owned(),
        Some(StreamId::Chat) => "CHAT".to_owned(),
        Some(StreamId::File) => "FILE".to_owned(),
        Some(StreamId::Bbs) => "BBS".to_owned(),
        Some(StreamId::Image) => "IMAGE".to_owned(),
        Some(StreamId::Winlink) => "WINLINK".to_owned(),
        Some(StreamId::Voice) => "VOICE".to_owned(),
        Some(StreamId::Telemetry) => "TELEMETRY".to_owned(),
        Some(StreamId::IpGateway) => "IP_GATEWAY".to_owned(),
        Some(StreamId::Dtn) => "DTN".to_owned(),
        Some(StreamId::Qso) => "QSO".to_owned(),
        Some(StreamId::Aprs) => "APRS".to_owned(),
        Some(StreamId::Kiss) => "KISS".to_owned(),
        Some(StreamId::Bulletin) => "BULLETIN".to_owned(),
        Some(StreamId::Relay) => "RELAY".to_owned(),
        Some(StreamId::Extended) => "EXTENDED".to_owned(),
        None => format!("port {stream_id}"),
    }
}

/// Error from [`OpenHFLinkEngine::propose_qsy_detailed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QsyProposeError {
    pub message: String,
    /// Resending with `confirmed = true` would pass (cross-band or bandplan advisory).
    pub needs_confirm: bool,
}

/// Peer frames that prove the peer is on the target frequency *and* has finished its own QSY
/// handshake. QSY control frames are handled by the handshake itself; ID/connect-setup frames
/// can be sent regardless of QSY state (periodic § 97.119 ID, a peer re-dialing after a reset),
/// so they are not evidence.
fn is_qsy_commit_evidence(ft: FrameType) -> bool {
    !matches!(
        ft,
        FrameType::QsyReq
            | FrameType::QsyAck
            | FrameType::Disconnect
            | FrameType::IdFrame
            | FrameType::Connect
            | FrameType::ConnAck
            | FrameType::ConnBusy
    )
}

fn ftype_name(ft: FrameType) -> &'static str {
    match ft {
        FrameType::Connect => "CONNECT",
        FrameType::ConnAck => "CONN_ACK",
        FrameType::Data => "DATA",
        FrameType::Sack => "SACK",
        FrameType::StreamResume => "STREAM_RESUME",
        FrameType::Dgram => "DGRAM",
        FrameType::IdFrame => "ID_FRAME",
        FrameType::Disconnect => "DISCONNECT",
        FrameType::ConnBusy => "CONN_BUSY",
        FrameType::DataBurst => "DATA_BURST",
        FrameType::QsyReq => "QSY_REQ",
        FrameType::QsyAck => "QSY_ACK",
    }
}

fn control_kind(frame: &L2Frame) -> String {
    format!("CTRL/{}", ftype_name(frame.ftype))
}

/// The peer's CONNECT / CONN_ACK `caps` list, plus [`CAP_STREAM_ABORT`] when the header carries
/// [`FLAG_STREAM_ABORT_CAP`].
fn peer_caps_with_flags(frame: &L2Frame) -> Vec<String> {
    let mut caps = meta_string_list(frame, "caps");
    if frame.flags & FLAG_STREAM_ABORT_CAP != 0 && !caps.iter().any(|c| c == CAP_STREAM_ABORT) {
        caps.push(CAP_STREAM_ABORT.to_owned());
    }
    caps
}

fn meta_string_list(frame: &L2Frame, key: &str) -> Vec<String> {
    match frame.meta_get(key) {
        Some(CborValue::Array(arr)) => arr
            .iter()
            .filter_map(|v| cbor_as_str(v).map(ToOwned::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn beacon_caps_names(caps: u8) -> Vec<String> {
    use ohf_proto::beacon_caps;
    const TABLE: &[(u8, &str)] = &[
        (beacon_caps::QRP, "QRP"),
        (beacon_caps::POTA, "POTA"),
        (beacon_caps::SOTA, "SOTA"),
        (beacon_caps::IGATE, "IGATE"),
        (beacon_caps::BBS, "BBS"),
        (beacon_caps::WINLINK, "WINLINK"),
        (beacon_caps::WIDE, "WIDE"),
        (beacon_caps::SPOTTER, "SPOTTER"),
    ];
    TABLE
        .iter()
        .filter(|&&(mask, _)| (caps & mask) != 0)
        .map(|&(_, name)| name.to_owned())
        .collect()
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::SimChannelHub;
    use ohf_phy::BurstHeader;

    #[test]
    fn rx_channel_fields_log_h_profile_without_f32_noise() {
        let rx = HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: None,
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: 15.0,
            evm_db: -20.0,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.5,
            doppler_coherence: 0.99,
            est_doppler_hz: 0.3,
            ch_h_profile_db: vec![-1.2, 0.1, 0.0, 2.7],
            est_noise_var: 0.01,
            blanked_fraction: 0.0,
            carrier_hz: 1500.0,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
        };
        let mut m = JsonMap::new();
        insert_rx_channel_fields(&mut m, &rx);
        let text = serde_json::to_string(&m["h_profile_db"]).unwrap();
        assert_eq!(text, "[-1.2,0.1,0.0,2.7]");
    }

    fn make_engine(callsign: &str, unattended: bool) -> (OpenHFLinkEngine, Arc<crate::backend::SimRigBackend>) {
        let hub = SimChannelHub::new();
        let rig = hub.attach(callsign);
        rig.set_cat_freq(Some(14_105_000.0), true);
        let mut cfg = EngineConfig::new(callsign);
        cfg.unattended = unattended;
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new(cfg, rig.clone(), None, None).unwrap();
        (eng, rig)
    }

    #[test]
    fn stream_abort_gates_on_peer_cap_carries_epoch_and_strips_mixed_burst_pr81() {
        let (eng, _rig) = make_engine("NT7S", false);
        // The capability rides on a CONNECT / CONN_ACK header bit (no extra handshake bytes).
        let mut hello = L2Frame::new(
            FrameType::Connect,
            CallsignAddress::parse("K5PO").unwrap(),
            CallsignAddress::parse("NT7S").unwrap(),
        );
        assert!(!peer_caps_with_flags(&hello).iter().any(|c| c == CAP_STREAM_ABORT));
        hello.flags |= FLAG_STREAM_ABORT_CAP;
        assert!(peer_caps_with_flags(&hello).iter().any(|c| c == CAP_STREAM_ABORT));
        assert!(
            !eng.get_status().capabilities.iter().any(|c| c == CAP_STREAM_ABORT),
            "the string capability must not grow the CONNECT meta"
        );
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5PO").unwrap());
            st.session_id = 0x1234;
            st.peer_capabilities = vec!["chat".into(), "file".into(), "qso".into()];
        }
        // An older peer reads the abort as a resume request: refuse instead of desyncing it.
        let err = eng.abort_stream(2, "tx").unwrap_err();
        assert!(err.contains("older version"), "{err}");
        assert!(eng.core.state.lock().unwrap().pending_control_tx.is_empty());

        {
            let mut st = eng.core.state.lock().unwrap();
            st.peer_capabilities.push(CAP_STREAM_ABORT.to_owned());
            // A mixed chat + file DATA_BURST is in flight when the file is aborted.
            let sub = |sid: u8, off: u64| SubframeState {
                stream_id: sid,
                stream_offset: off,
                raw_data: vec![sid; 8],
                was_fin: false,
                urgent: sid == 1,
                epoch: 0,
            };
            let local = st.session_local_addr();
            let peer = st.peer_addr.clone().unwrap();
            let mut frame = L2Frame::new(FrameType::DataBurst, local, peer);
            frame.stream_id = 1;
            st.set_in_flight_locked(frame, GearId::G4, 0, Vec::new(), false, Some(vec![sub(1, 0), sub(2, 4096)]));
            st.retry_subframes = vec![sub(2, 8192), sub(1, 8)];
        }
        assert!(eng.abort_stream(2, "tx").unwrap());
        {
            let st = eng.core.state.lock().unwrap();
            assert!(st.in_flight.is_none(), "the burst carrying aborted file data must not be retransmitted");
            let left: Vec<(u8, u64)> = st.retry_subframes.iter().map(|sf| (sf.stream_id, sf.stream_offset)).collect();
            assert_eq!(left, vec![(1, 0), (1, 8)], "chat subframes survive, file subframes are gone");
            let ctl = st.pending_control_tx.last().expect("abort frame queued");
            assert_eq!(ctl.frame.ftype, FrameType::StreamResume);
            let ep = ctl.frame.meta_get("epoch").and_then(cbor_as_i64);
            assert_eq!(ep, Some(i64::from(st.streams[&2].tx_epoch)), "abort carries the next TX epoch");
        }

        // Local RX abort: close on the aborted epoch and tell the peer to restart on the other one.
        {
            let mut st = eng.core.state.lock().unwrap();
            let s = st.open_stream_locked(2, "", true, false, 0);
            s.rx_epoch = 1;
            s.rx_closed = false;
            s.rx_offset = 4096;
        }
        assert!(eng.abort_stream(2, "rx").unwrap());
        let st = eng.core.state.lock().unwrap();
        assert!(st.streams[&2].rx_closed, "late bursts of the aborted file must be dropped");
        assert_eq!(st.streams[&2].rx_epoch, 1);
        let ep = st.pending_control_tx.last().unwrap().frame.meta_get("epoch").and_then(cbor_as_i64);
        assert_eq!(ep, Some(0));
    }

    #[test]
    fn stream_abort_no_double_flip_preserves_flags_and_reemits_on_lost_rx_abort_pr81() {
        let (eng, _rig) = make_engine("NT7S", false);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5PO").unwrap());
            st.session_id = 0x5678;
            st.peer_capabilities = vec!["chat".into(), "file".into(), CAP_STREAM_ABORT.into()];

            // 1. Final-burst / 1-burst file already drained from tx_buf into in_flight:
            //    `tx_closed == true && tx_buf.is_empty()` with `tx_epoch == 0`.
            let s2 = st.open_stream_locked(2, "file", false, false, 0);
            s2.tx_offset = 512;
            s2.tx_acked_offset = 0;
            s2.tx_closed = true;
            s2.tx_epoch = 0;
            assert!(s2.tx_buf.is_empty());
            let mut f = L2Frame::new(FrameType::Data, st.session_local_addr(), st.peer_addr.clone().unwrap());
            f.stream_id = 2;
            f.flags = 0; // tx_epoch = 0
            st.set_in_flight_locked(f, GearId::G4, 512, vec![0xAA; 512], true, None);

            // Stream #1 (Chat) has urgent=true
            st.open_stream_locked(1, "chat", true, true, 0);
        }

        // Finding #1a: TX abort must flip tx_epoch ONCE (0 -> 1), NOT double-flip back to 0,
        // and preserve `compressible = false` on Stream #2.
        assert!(eng.abort_stream(2, "tx").unwrap());
        {
            let st = eng.core.state.lock().unwrap();
            let s2 = &st.streams[&2];
            assert_eq!(s2.tx_epoch, 1, "single epoch flip 0->1, never double-flipped back to 0");
            assert!(!s2.compressible, "abort must not overwrite stream compressible flag");
            let ctl = st.pending_control_tx.last().expect("TX abort queued");
            assert_eq!(ctl.frame.meta_get("epoch").and_then(cbor_as_i64), Some(1));
        }

        // Finding #1b: RX abort on Stream #2 while a new local TX burst is finishing must NOT touch
        // local TX state, and aborting Stream #1 must preserve `urgent = true`.
        {
            let mut st = eng.core.state.lock().unwrap();
            let s2 = st.streams.get_mut(&2).unwrap();
            s2.tx_offset = 256;
            s2.tx_acked_offset = 0;
            s2.tx_closed = true;
            s2.tx_epoch = 1;
            s2.rx_epoch = 0;
            s2.rx_offset = 1024;
            s2.rx_closed = false;
            st.pending_control_tx.clear();
        }
        assert!(eng.abort_stream(2, "rx").unwrap());
        {
            let st = eng.core.state.lock().unwrap();
            let s2 = &st.streams[&2];
            assert_eq!(s2.tx_offset, 256, "RX abort must not wipe local TX offset");
            assert!(s2.tx_closed, "RX abort must not clear local tx_closed");
            assert_eq!(s2.tx_epoch, 1, "RX abort must not flip local tx_epoch");
            assert!(s2.rx_closed && s2.rx_aborted && s2.rx_epoch == 0);
        }
        eng.abort_stream(1, "tx").unwrap();
        assert!(
            eng.core.state.lock().unwrap().streams[&1].urgent,
            "aborting Stream #1 must preserve urgent=true"
        );

        // Finding #2: Simulate lost initial RX abort frame; when peer keeps transmitting DATA on
        // the aborted epoch (0), engine re-emits STREAM_RESUME(abort) instead of SACKing ok=true!
        {
            let mut st = eng.core.state.lock().unwrap();
            st.pending_control_tx.clear();
        }
        let mut stale_data = L2Frame::new(
            FrameType::Data,
            CallsignAddress::parse("K5PO").unwrap(),
            CallsignAddress::parse("NT7S").unwrap(),
        );
        stale_data.seq = 42;
        stale_data.session_id = 0x5678;
        stale_data.stream_id = 2;
        stale_data.stream_offset = 1024;
        stale_data.flags = 0; // tx_epoch = 0 (aborted epoch!)
        stale_data.payload = vec![0xBB; 64];
        let tx_phy = HarqPhyModem::new(8);
        let wire = pack_l2_frame(&stale_data).unwrap();
        let tx = tx_phy
            .encode_harq_burst(&wire, GearId::G4, "K5PO", 42, 0, 1500.0, DEFAULT_PEAK_DBFS)
            .unwrap();
        let pkt = RxBurstPacket::from_baseband(tx.baseband_iq, 1500.0, ohf_phy::DecodeMode::Wide);
        eng.core.handle_rx_packet(pkt);
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.pending_control_tx.len(), 1);
            let f = &st.pending_control_tx[0].frame;
            assert_eq!(f.ftype, FrameType::StreamResume, "must re-emit STREAM_RESUME, not SACK ok=true");
            assert_eq!(f.meta_get("abort").and_then(cbor_as_bool), Some(true));
            assert_eq!(f.meta_get("side").and_then(cbor_as_str), Some("rx"));
            assert_eq!(f.meta_get("epoch").and_then(cbor_as_i64), Some(1));
        }
    }

    /// Encode `frame` as a real G4 burst from K5PO and feed it through the RX path.
    fn inject_from_k5po(eng: &OpenHFLinkEngine, frame: &L2Frame) {
        let wire = pack_l2_frame(frame).unwrap();
        let tx = HarqPhyModem::new(8)
            .encode_harq_burst(&wire, GearId::G4, "K5PO", frame.seq, 0, 1500.0, DEFAULT_PEAK_DBFS)
            .unwrap();
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx.baseband_iq,
            1500.0,
            ohf_phy::DecodeMode::Wide,
        ));
    }

    fn k5po_frame(ftype: FrameType, seq: u16, stream_id: u8) -> L2Frame {
        let mut f = L2Frame::new(
            ftype,
            CallsignAddress::parse("K5PO").unwrap(),
            CallsignAddress::parse("NT7S").unwrap(),
        );
        f.seq = seq;
        f.session_id = 0x4242;
        f.stream_id = stream_id;
        f
    }

    fn abort_frame(seq: u16, side: &str, epoch: i64) -> L2Frame {
        let mut f = k5po_frame(FrameType::StreamResume, seq, 2);
        f.meta = vec![
            cbor_kv("rx_offset", CborValue::Integer(0.into())),
            cbor_kv("abort", CborValue::Bool(true)),
            cbor_kv("side", CborValue::Text(side.to_owned())),
            cbor_kv("epoch", CborValue::Integer(epoch.into())),
        ];
        f
    }

    /// Review of 4c5287a: stale `rx_aborted`, duplicate / stale aborts wiping the next file, and
    /// lost abort frames.
    #[test]
    fn abort_flag_cleared_duplicates_ignored_and_lost_aborts_retried_pr81() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("NT7S");
        let mut cfg = EngineConfig::new("NT7S");
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig, None, None, clock.clone()).unwrap();
        let aborts = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let ab = Arc::clone(&aborts);
        eng.set_callbacks(EngineCallbacks {
            on_stream_abort: Some(Arc::new(move |_sid, side, by| ab.lock().unwrap().push((side, by)))),
            ..Default::default()
        });
        let connect = |eng: &OpenHFLinkEngine| {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5PO").unwrap());
            st.session_id = 0x4242;
            st.peer_capabilities = vec![CAP_STREAM_ABORT.into()];
        };
        connect(&eng);

        // 1. A local RX abort, then the link drops and comes back: the reset clears `rx_aborted`.
        eng.core.state.lock().unwrap().open_stream_locked(2, "", true, false, 0).rx_offset = 512;
        eng.abort_stream(2, "rx").unwrap();
        {
            let mut st = eng.core.state.lock().unwrap();
            assert!(st.streams[&2].rx_aborted);
            st.reset_session_state_locked(false);
            assert!(!st.streams[&2].rx_aborted, "session reset must clear rx_aborted");
            assert!(st.unacked_aborts.is_empty(), "session reset must drop pending abort retries");
            // Even if a stale flag survived, completing a transfer (FIN) must clear it.
            st.streams.get_mut(&2).unwrap().rx_aborted = true;
            st.pending_control_tx.clear();
        }
        connect(&eng);
        let mut fin = k5po_frame(FrameType::Data, 300, 2);
        fin.flags = FrameFlags { fin: true, ..Default::default() }.to_u8();
        fin.payload = b"whole file".to_vec();
        inject_from_k5po(&eng, &fin);
        {
            let mut st = eng.core.state.lock().unwrap();
            assert!(st.streams[&2].rx_closed && !st.streams[&2].rx_aborted, "FIN must clear rx_aborted");
            st.pending_control_tx.clear();
        }
        // Our FIN SACK was lost: the retransmitted final burst gets a SACK, never an abort.
        let mut fin_again = fin.clone();
        fin_again.seq = 301;
        inject_from_k5po(&eng, &fin_again);
        {
            let st = eng.core.state.lock().unwrap();
            assert!(
                !st.pending_control_tx.iter().any(|p| p.frame.ftype == FrameType::StreamResume),
                "a completed file must never be answered with an abort"
            );
        }

        // 2. The peer's RX abort is applied once; a re-send of it (same seq, our SACK lost) must not
        //    wipe the next file we queued in between.
        eng.core.state.lock().unwrap().streams.get_mut(&2).unwrap().tx_buf = b"aborted".to_vec();
        aborts.lock().unwrap().clear();
        inject_from_k5po(&eng, &abort_frame(310, "rx", 1));
        assert_eq!(aborts.lock().unwrap().len(), 1, "the first copy is applied");
        {
            let mut st = eng.core.state.lock().unwrap();
            assert!(st.streams[&2].tx_buf.is_empty());
            let s = st.streams.get_mut(&2).unwrap();
            s.tx_closed = true;
            s.tx_buf = b"next file".to_vec();
            st.pending_control_tx.clear();
        }
        inject_from_k5po(&eng, &abort_frame(310, "rx", 1));
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.streams[&2].tx_buf.len(), 9, "re-sent RX abort must not wipe the next file");
            assert_eq!(aborts.lock().unwrap().len(), 1, "re-sent abort must not reach the UI again");
            assert!(
                st.pending_control_tx.iter().any(|p| p.frame.ftype == FrameType::Sack),
                "the re-send is still SACKed so the peer stops retrying"
            );
        }

        // 3. A TX abort whose "next" epoch we are already receiving on resets nothing AND must not
        //    fire `on_stream_abort` (which would make `AutoFileReceiver` wipe the active next file).
        aborts.lock().unwrap().clear();
        {
            let mut st = eng.core.state.lock().unwrap();
            let s = st.streams.get_mut(&2).unwrap();
            s.rx_closed = false;
            s.rx_aborted = false;
            s.rx_epoch = 1;
            s.rx_offset = 2048;
        }
        inject_from_k5po(&eng, &abort_frame(311, "tx", 1));
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.streams[&2].rx_offset, 2048, "TX abort must not reset the peer's next file");
            assert!(!st.streams[&2].rx_closed);
            assert!(
                aborts.lock().unwrap().is_empty(),
                "stale TX abort must not fire on_stream_abort while already receiving the next file"
            );
        }

        // 3b. Re-emitting an RX abort on late data reuses the tracked `unacked_aborts` seq (so a
        //     SACK stops retries instead of leaving a different-seq retry dangling), and receiving
        //     data on the new epoch also clears the pending RX abort retry.
        eng.abort_stream(2, "rx").unwrap();
        let rx_abort_seq = {
            let mut st = eng.core.state.lock().unwrap();
            let seq = st
                .unacked_aborts
                .iter()
                .find(|u| u.frame.stream_id == 2 && u.frame.meta_get("side").and_then(cbor_as_str) == Some("rx"))
                .expect("RX abort tracked")
                .seq;
            st.pending_control_tx.clear(); // simulate lost initial abort
            seq
        };
        let mut late_data = k5po_frame(FrameType::Data, 314, 2);
        late_data.flags = FrameFlags { tx_epoch: 1, ..Default::default() }.to_u8();
        late_data.payload = b"late burst".to_vec();
        inject_from_k5po(&eng, &late_data);
        {
            let st = eng.core.state.lock().unwrap();
            let reply = st
                .pending_control_tx
                .iter()
                .find(|p| p.frame.ftype == FrameType::StreamResume)
                .expect("RX abort re-emitted on late data");
            assert_eq!(
                reply.frame.seq, rx_abort_seq,
                "re-emitted RX abort must reuse tracked seq so peer SACK clears unacked_aborts"
            );
        }
        let mut next_ep_data = k5po_frame(FrameType::Data, 315, 2);
        next_ep_data.flags = FrameFlags { tx_epoch: 0, ..Default::default() }.to_u8();
        next_ep_data.payload = b"next epoch".to_vec();
        inject_from_k5po(&eng, &next_ep_data);
        assert!(
            eng.core.state.lock().unwrap().unacked_aborts.is_empty(),
            "receiving data on the new epoch proves peer moved on and clears RX abort retries"
        );

        // 4. Our TX abort is re-sent until SACKed; a stale RX abort arriving meanwhile re-sends ours
        //    instead of wiping what we queued since.
        let seq = {
            eng.abort_stream(2, "tx").unwrap();
            let mut st = eng.core.state.lock().unwrap();
            let seq = st.unacked_aborts.last().expect("abort tracked").seq;
            st.pending_control_tx.clear(); // "transmitted"
            st.streams.get_mut(&2).unwrap().tx_buf = b"queued after abort".to_vec();
            seq
        };
        eng.core.service_abort_retries(clock.now()); // notes the send time
        clock.advance(Duration::from_secs(9));
        eng.core.service_abort_retries(clock.now());
        {
            let mut st = eng.core.state.lock().unwrap();
            assert!(st.pending_control_tx.iter().any(|p| p.frame.seq == seq), "lost abort is re-sent");
            st.pending_control_tx.clear();
        }
        let next_tx = eng.core.state.lock().unwrap().streams[&2].tx_epoch & 1;
        inject_from_k5po(&eng, &abort_frame(312, "rx", i64::from(next_tx ^ 1)));
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.streams[&2].tx_buf.len(), 18, "stale RX abort must not wipe the queued file");
            assert!(st.pending_control_tx.iter().any(|p| p.frame.seq == seq), "our abort is re-sent at once");
        }
        let mut sack = k5po_frame(FrameType::Sack, 313, 0);
        sack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(i64::from(seq).into())),
            cbor_kv("ok", CborValue::Bool(true)),
        ];
        inject_from_k5po(&eng, &sack);
        assert!(eng.core.state.lock().unwrap().unacked_aborts.is_empty(), "SACK stops the retries");

        // 5. A repeat abort with nothing sent since keeps the epoch, so it duplicates the first one
        //    (a lost first copy must not make the second look like the peer's "next" epoch).
        let epoch_before = {
            let mut st = eng.core.state.lock().unwrap();
            let s = st.streams.get_mut(&2).unwrap();
            s.tx_buf.clear();
            s.tx_closed = false;
            s.tx_epoch & 1
        };
        eng.abort_stream(2, "tx").unwrap();
        let st = eng.core.state.lock().unwrap();
        assert_eq!(st.streams[&2].tx_epoch & 1, epoch_before, "idle repeat abort must not flip the epoch");
        let sent = st.unacked_aborts.last().unwrap();
        assert_eq!(
            sent.frame.meta_get("epoch").and_then(cbor_as_i64),
            Some(i64::from(epoch_before))
        );
    }

    #[test]
    fn set_narrow_slots_refuses_to_drop_live_session_slot_issue_69() {
        let (eng, rig) = make_engine("NT7S", false);
        let slots: Vec<f64> = ohf_proto::DEFAULT_NARROW_SLOTS_HZ.iter().map(|&f| f as f64).collect();
        assert_eq!(eng.set_narrow_slots_hz(&slots).unwrap().len(), 4);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.session_carrier_hz = 600.0;
        }
        // Disabling, or a list without 600 Hz, would deafen the session: refused, slots unchanged.
        assert!(eng.set_narrow_slots_hz(&[]).is_err());
        assert!(eng.set_narrow_slots_hz(&[1150.0, 1700.0]).is_err());
        assert_eq!(rig.get_narrow_slots_hz().len(), 4);
        // Keeping the session's slot is fine.
        assert_eq!(eng.set_narrow_slots_hz(&[600.0, 1700.0]).unwrap(), vec![600.0, 1700.0]);
        // A 1500 Hz session is always covered by the single-carrier detector.
        eng.core.state.lock().unwrap().session_carrier_hz = 1500.0;
        assert!(eng.set_narrow_slots_hz(&[]).unwrap().is_empty());
        // Once idle, anything goes.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Idle;
            st.session_carrier_hz = 600.0;
        }
        assert!(eng.set_narrow_slots_hz(&[]).is_ok());
    }

    #[test]
    fn normalize_tx_expire_treats_zero_negative_nan_inf_as_never_and_clamps_subsecond() {
        assert_eq!(normalize_tx_expire(0.0), 0.0);
        assert_eq!(normalize_tx_expire(-5.0), 0.0);
        assert_eq!(normalize_tx_expire(f64::NAN), 0.0);
        assert_eq!(normalize_tx_expire(f64::INFINITY), 0.0);
        assert_eq!(normalize_tx_expire(f64::NEG_INFINITY), 0.0);
        assert_eq!(normalize_tx_expire(0.2), 1.0);
        assert_eq!(normalize_tx_expire(30.0), 30.0);
    }

    #[test]
    fn unattended_stale_disconnect_survives_busy_hold_longer_than_10s() {
        let (gw, rig) = make_engine("W7AW-10", true);
        // 14.070 MHz is outside § 97.221(b) wide ACDS; only <=500 Hz interrogation replies are legal.
        rig.set_cat_freq(Some(14_070_000.0), true);

        let mut stale_data = L2Frame::new(
            FrameType::Data,
            CallsignAddress::parse("NT7S").unwrap(),
            CallsignAddress::parse("W7AW-10").unwrap(),
        );
        stale_data.seq = 55;
        stale_data.stream_id = 1;
        stale_data.session_id = 0x3344;
        stale_data.payload = b"stale".to_vec();
        let wire = pack_l2_frame(&stale_data).unwrap();
        let rx = HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: Some(BurstHeader {
                gear_id: GearId::N1,
                narrow_mode: true,
                n_payload_blocks: 1,
                payload_len: wire.len() as u16,
                callsign: "NT7S".to_owned(),
                seq_num: 55,
                version: 2,
                rv: 0,
                is_beacon: false,
                beacon: None,
            }),
            payload: wire,
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: 15.0,
            evm_db: -20.0,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.0,
            doppler_coherence: 1.0,
            est_doppler_hz: 0.0,
            ch_h_profile_db: Vec::new(),
            est_noise_var: 0.0,
            blanked_fraction: 0.0,
            carrier_hz: 1500.0,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
        };
        let pkt = RxBurstPacket::from_baseband(Vec::new(), 1500.0, ohf_phy::DecodeMode::Auto);

        rig.set_busy(true);
        {
            let now_test = gw.core.clock.now();
            let mut st = gw.core.state.lock().unwrap();
            st.last_disconnected_session = Some(("NT7S".to_owned(), 0x3344, now_test));
            let msg = EngineCore::maybe_reply_stale_disconnect_locked(
                &mut st,
                now_test,
                &stale_data,
                &rx,
                &pkt,
                Some(14_070_000.0),
            );
            assert!(msg.is_some());
            assert_eq!(st.pending_control_tx.len(), 1);
            assert!(st.pending_control_tx[0].is_interrogation_reply);
            // Backdate both stale_disc_reply_mono and held_since by 15 s (> old 10 s timer, < 30 s max hold)
            let past = now_test - Duration::from_secs(15);
            st.stale_disc_reply_mono = Some(past);
            st.pending_control_tx[0].held_since = Some(past);
        }

        // Channel clears -> flag-based stale DISCONNECT must transmit cleanly with 0 regulatory blocks
        rig.set_busy(false);
        gw.run_tick(Duration::from_millis(5));
        assert_eq!(gw.get_status().regulatory_blocks, 0);
        assert_eq!(rig.tx_burst_count(), 1);
        assert!(gw.core.state.lock().unwrap().pending_control_tx.is_empty());
    }

    #[test]
    fn disconnect_held_by_busy_expires_at_max_hold_even_when_auto_expire_disabled() {
        let (eng, rig) = make_engine("NT7S", false);
        // 1. Connecting disconnect stays LBT-gated and expires at DISCONNECT_MAX_HOLD_SEC (5 s)
        //    even when tx_expire_sec = 0.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connecting;
            st.peer_addr = Some(CallsignAddress::parse("W7AW").unwrap());
            st.session_id = 0x1234;
            st.tx_expire_sec = 0.0; // auto-expire OFF
        }
        rig.set_busy(true);
        eng.disconnect();
        assert_eq!(eng.link_state(), LinkState::Disconnecting);

        // First service stamps held_since; backdate it past DISCONNECT_MAX_HOLD_SEC (5 s)
        let now_test = eng.core.clock.now();
        eng.core.service_tx_queue(now_test, true);
        {
            let mut st = eng.core.state.lock().unwrap();
            assert_eq!(st.pending_control_tx.len(), 1);
            assert!(!st.pending_control_tx[0].session_bound);
            st.pending_control_tx[0].held_since =
                Some(now_test - Duration::from_secs_f64(DISCONNECT_MAX_HOLD_SEC + 1.0));
        }
        eng.core.service_tx_queue(now_test, true);
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert!(eng.core.state.lock().unwrap().pending_control_tx.is_empty());

        // 2. Connected disconnect is session-bound (bypasses passive passband BUSY) but if held
        //    by an active incoming OHF burst, it still expires at DISCONNECT_MAX_HOLD_SEC.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("W7AW").unwrap());
            st.session_id = 0x5678;
            st.tx_expire_sec = 0.0;
        }
        rig.set_burst_active(true);
        eng.disconnect();
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        eng.core.service_tx_queue(now_test, true);
        {
            let mut st = eng.core.state.lock().unwrap();
            assert_eq!(st.pending_control_tx.len(), 1);
            assert!(st.pending_control_tx[0].session_bound);
            st.pending_control_tx[0].held_since =
                Some(now_test - Duration::from_secs_f64(DISCONNECT_MAX_HOLD_SEC + 1.0));
        }
        eng.core.service_tx_queue(now_test, true);
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert!(eng.core.state.lock().unwrap().pending_control_tx.is_empty());
    }

    #[test]
    fn dropped_id_frame_keeps_id_timer_armed_and_schedules_retry() {
        let (eng, rig) = make_engine("NT7S", false);
        eng.force_periodic_id_due();
        rig.set_busy(true);
        eng.send_station_id("DE NT7S");
        eng.core.service_tx_queue(eng.core.clock.now(), true);
        // Cancel the queued ID_FRAME via QSY
        rig.set_cat_freq(Some(7_102_000.0), true);
        eng.core.service_tx_queue(eng.core.clock.now(), true);

        let st = eng.core.state.lock().unwrap();
        assert!(st.pending_control_tx.is_empty());
        assert!(st.id_tracker.id_due_eot(), "dropped ID_FRAME must not clear tx_since_last_id");
        assert!(st.id_retry_after.is_some(), "dropped ID_FRAME must arm retry backoff");
    }

    #[test]
    fn solo_streams_never_share_data_burst_and_urgent_preempts_bulk() {
        let (eng, _rig) = make_engine("NT7S", false);
        let mut st = eng.core.state.lock().unwrap();
        st.link_state = LinkState::Connected;
        st.peer_addr = Some(CallsignAddress::parse("W7AW").unwrap());
        st.session_id = 0x2222;
        st.acm = AcmController::new(GearId::G4, GearId::G0, GearId::G7, true, false, 0.35);

        // Queue bulk File (Stream #2) + Voice solo stream (Stream #6) + Urgent Chat (Stream #1)
        st.open_stream_locked(StreamId::File as u8, "file", false, false, 0)
            .tx_buf
            .extend_from_slice(&[b'F'; 200]);
        st.open_stream_locked(StreamId::Voice as u8, "voice", false, false, 0)
            .tx_buf
            .extend_from_slice(&[b'V'; 200]);
        st.open_stream_locked(StreamId::Chat as u8, "chat", false, true, 0)
            .tx_buf
            .extend_from_slice(b"URGENT");

        // 1. URGENT Chat goes out first as a single DATA frame
        let (f1, _, subs1) = st.pick_next_data_frame_locked().unwrap();
        assert_eq!(f1.ftype, FrameType::Data);
        assert_eq!(f1.stream_id, StreamId::Chat as u8);
        assert_eq!(subs1.len(), 1);

        // 2. Bulk File goes out alone without mixing Voice (solo stream) into the same burst
        let (f2, _, subs2) = st.pick_next_data_frame_locked().unwrap();
        assert!(subs2.iter().all(|s| s.stream_id == StreamId::File as u8));
        assert_eq!(f2.stream_id, StreamId::File as u8);

        // 3. Voice goes out in its own burst
        let (f3, _, subs3) = st.pick_next_data_frame_locked().unwrap();
        assert_eq!(f3.stream_id, StreamId::Voice as u8);
        assert_eq!(subs3.len(), 1);
    }

    #[test]
    fn rechunk_splits_oversized_in_flight_data_for_lower_gear() {
        let (eng, _rig) = make_engine("NT7S", false);
        let mut st = eng.core.state.lock().unwrap();
        st.link_state = LinkState::Connected;
        st.peer_addr = Some(CallsignAddress::parse("W7AW").unwrap());
        st.session_id = 0x3333;
        st.acm = AcmController::new(GearId::G4, GearId::G0, GearId::G7, true, false, 0.35);

        let data: Vec<u8> = (0..300).map(|i| (i & 0xFF) as u8).collect();
        st.open_stream_locked(StreamId::File as u8, "file", false, false, 0)
            .tx_buf
            .extend_from_slice(&data);
        let (f, g, subs) = st.pick_next_data_frame_locked().unwrap();
        assert_eq!(g, GearId::G4);
        assert_eq!(subs[0].raw_data.len(), 300);
        st.set_in_flight_locked(f, g, 0, Vec::new(), false, Some(subs));

        // Step down to G0 (max_chunk_bytes = 48) and re-chunk
        st.acm.set_gear(GearId::G0);
        assert!(st.rechunk_in_flight_for_current_gear_locked());
        let inf = st.in_flight.as_ref().unwrap();
        assert_eq!(inf.gear_id, GearId::G0);
        assert_eq!(inf.subframes.len(), 1);
        assert_eq!(inf.subframes[0].raw_data.len(), 48);
        assert_eq!(inf.subframes[0].stream_offset, 0);
        // Remaining 252 bytes stay queued at exact offset 48
        assert_eq!(st.retry_subframes.len(), 1);
        assert_eq!(st.retry_subframes[0].stream_offset, 48);
        assert_eq!(st.retry_subframes[0].raw_data.len(), 252);
    }

    #[test]
    fn rx_ooo_and_heard_maps_enforce_memory_caps_and_bad_sack_rec_gear_is_logged() {
        let (eng, _rig) = make_engine("W7AW", false);
        let traces = Arc::new(Mutex::new(Vec::<String>::new()));
        let tr_c = Arc::clone(&traces);
        eng.set_callbacks(EngineCallbacks {
            on_trace: Some(Arc::new(move |s| tr_c.lock().unwrap().push(s))),
            ..Default::default()
        });

        // 1. rx_ooo per-stream cap
        let chunk = vec![0x5Au8; 8192];
        let n_chunks = (MAX_RX_OOO_BYTES_PER_STREAM / chunk.len()) + 12;
        {
            let mut st = eng.core.state.lock().unwrap();
            for i in 0..n_chunks {
                st.deliver_stream_subframe_locked(
                    (i + 1) as u16,
                    -1,
                    2,
                    1000 + (i * chunk.len()) as u64,
                    &chunk,
                    COMP_NONE,
                    false,
                    false,
                    0,
                );
            }
            let total: usize = st.streams[&2].rx_ooo.values().map(Vec::len).sum();
            assert!(total <= MAX_RX_OOO_BYTES_PER_STREAM);
        }
        // Chunks dropped by the cap were already SACKed: each drop must reach the trace callback
        eng.core.flush_deferred_traces();
        let n_dropped = traces
            .lock()
            .unwrap()
            .iter()
            .filter(|t| t.contains("Stream #2 out-of-order buffer full"))
            .count();
        assert_eq!(n_dropped, n_chunks - MAX_RX_OOO_BYTES_PER_STREAM / chunk.len());
        assert!(eng.core.state.lock().unwrap().deferred_traces.is_empty());

        // 2. heard map cap
        let rx_dummy = HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: None,
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: 12.0,
            evm_db: -18.0,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.0,
            doppler_coherence: 1.0,
            est_doppler_hz: 0.0,
            ch_h_profile_db: Vec::new(),
            est_noise_var: 0.0,
            blanked_fraction: 0.0,
            carrier_hz: 1500.0,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
        };
        let pkt_dummy = RxBurstPacket::from_baseband(Vec::new(), 1500.0, ohf_phy::DecodeMode::Auto);
        for i in 0..(MAX_HEARD_STATIONS + 25) {
            eng.core.record_heard_and_spot(
                &format!("W1A{i:03}"),
                &rx_dummy,
                &pkt_dummy,
                "BEACON",
                "",
                "",
                None,
                0,
                None,
                false,
            );
        }
        assert!(eng.core.state.lock().unwrap().heard.len() <= MAX_HEARD_STATIONS);

        // 3. Unparseable SACK rec_gear ("N7") is logged safely
        let mut bad_sack = L2Frame::new(
            FrameType::Sack,
            CallsignAddress::parse("NT7S").unwrap(),
            CallsignAddress::parse("W7AW").unwrap(),
        );
        bad_sack.seq = 12;
        bad_sack.flags = FrameFlags {
            narrow: true,
            ..Default::default()
        }
        .to_u8();
        bad_sack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(1.into())),
            cbor_kv("ok", CborValue::Bool(true)),
            cbor_kv("next_rv", CborValue::Integer(0.into())),
            cbor_kv("rec_gear", CborValue::Text("N7".to_owned())),
        ];
        eng.core.handle_sack(&bad_sack);
        assert!(traces
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.contains("unparseable SACK rec_gear=\"N7\"")));
    }

    #[test]
    fn beacon_caps_names_matches_python_bitmask() {
        assert_eq!(beacon_caps_names(0x00), Vec::<String>::new());
        assert_eq!(beacon_caps_names(ohf_proto::beacon_caps::WIDE), vec!["WIDE"]);
        assert_eq!(
            beacon_caps_names(0xFF),
            vec!["QRP", "POTA", "SOTA", "IGATE", "BBS", "WINLINK", "WIDE", "SPOTTER"]
        );
    }

    #[test]
    fn ssid_peer_receives_harq_nack_on_crc_fail_and_clears_entries() {
        let (eng, _rig) = make_engine("NT7S-2", false);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("NT7S-1").unwrap());
            st.session_id = 0x1234;
            st.session_carrier_hz = 1500.0;
        }
        // Encode a real G5 burst from NT7S-1 (with SSID) and corrupt its payload symbols so
        // the header decodes cleanly (`hdr.callsign == "NT7S-1"`) while payload CRC fails.
        let tx_phy = ohf_phy::HarqPhyModem::new(16);
        let mut frame = L2Frame::new(
            FrameType::Data,
            CallsignAddress::parse("NT7S-1").unwrap(),
            CallsignAddress::parse("NT7S-2").unwrap(),
        );
        frame.seq = 47482;
        frame.session_id = 0x1234;
        frame.payload = vec![0x5Au8; 600];
        let wire = pack_l2_frame(&frame).unwrap();
        let tx_burst = tx_phy
            .encode_harq_burst(&wire, GearId::G5, "NT7S-1", 47482, 0, 1500.0, 0.0)
            .unwrap();
        let mut tx_bb = tx_burst.baseband_iq;
        // Zero out the last 40% of the burst (payload region) while leaving preamble/header intact
        // so the header decodes cleanly while payload CRC fails.
        let cut = (tx_bb.len() * 6) / 10;
        for s in &mut tx_bb[cut..] {
            *s = num_complex::Complex64::new(0.0, 0.0);
        }
        let pkt = RxBurstPacket::from_baseband(tx_bb, 1500.0, ohf_phy::DecodeMode::Wide);
        eng.core.handle_rx_packet(pkt);

        // NT7S-2 MUST have queued a NACK SACK (ok=false, next_rv=1) to NT7S-1!
        let sack = {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(
                st.pending_control_tx.len(),
                1,
                "expected HARQ NACK SACK to be queued for SSID peer NT7S-1"
            );
            st.pending_control_tx[0].frame.clone()
        };
        assert_eq!(sack.ftype, FrameType::Sack);
        assert_eq!(sack.dst.format_call(), "NT7S-1");
        assert_eq!(sack.meta_get("ack_seq").and_then(cbor_as_i64), Some(47482));
        assert_eq!(sack.meta_get("ok").and_then(cbor_as_bool), Some(false));
        assert_eq!(sack.meta_get("next_rv").and_then(cbor_as_i64), Some(1));

        // Resetting session state must return the full SSID callsign ("NT7S-1") so PHY HARQ entries clear.
        let old_peer = eng.core.state.lock().unwrap().reset_session_state_locked(false);
        assert_eq!(old_peer.as_deref(), Some("NT7S-1"));
    }

    #[test]
    fn rx_turnaround_guard_post_sack_yield_and_data_busy_hold_clear() {
        use crate::clock::SimClock;

        struct GuardedRig {
            clock: Arc<SimClock>,
            guard: Duration,
            yield_dur: Duration,
            tx_times: Arc<Mutex<Vec<MonoTime>>>,
            busy_cleared_before_tx: Arc<Mutex<Vec<bool>>>,
            busy_core: Arc<Mutex<Option<Arc<EngineCore>>>>,
        }

        impl L2RigBackend for GuardedRig {
            fn transmit(&self, _bb: &[num_complex::Complex64], _usb: &[f64]) {
                self.tx_times.lock().unwrap().push(self.clock.now());
                if let Some(core) = self.busy_core.lock().unwrap().as_ref() {
                    let cleared = core.state.lock().unwrap().busy_hold_started.is_none();
                    self.busy_cleared_before_tx.lock().unwrap().push(cleared);
                }
            }
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                None
            }
            fn rx_turnaround_guard(&self) -> Duration {
                self.guard
            }
            fn post_sack_yield(&self) -> Duration {
                self.yield_dur
            }
        }

        let clock = Arc::new(SimClock::new());
        let tx_times = Arc::new(Mutex::new(Vec::new()));
        let busy_cleared = Arc::new(Mutex::new(Vec::new()));
        let busy_core: Arc<Mutex<Option<Arc<EngineCore>>>> = Arc::new(Mutex::new(None));
        let rig = Arc::new(GuardedRig {
            clock: Arc::clone(&clock),
            guard: Duration::from_millis(380),
            yield_dur: Duration::from_millis(1800),
            tx_times: Arc::clone(&tx_times),
            busy_cleared_before_tx: Arc::clone(&busy_cleared),
            busy_core: Arc::clone(&busy_core),
        });
        let eng = OpenHFLinkEngine::new_with_clock(
            EngineConfig::new("NT7S-1"),
            rig,
            None,
            None,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();
        *busy_core.lock().unwrap() = Some(Arc::clone(&eng.core));

        // 1. Connected session with NT7S-2 + queued outbound chat DATA
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("NT7S-2").unwrap());
            st.session_id = 0x4242;
            st.session_carrier_hz = 1500.0;
        }
        eng.send_stream_data(1, b"hello mid-file", false, Some(true), Some(false))
            .unwrap();

        // 2. Receive a non-FIN DATA_BURST from NT7S-2 at t0
        let t0 = clock.now();
        let tx_phy = ohf_phy::HarqPhyModem::new(16);
        let mut burst = L2Frame::new(
            FrameType::DataBurst,
            CallsignAddress::parse("NT7S-2").unwrap(),
            CallsignAddress::parse("NT7S-1").unwrap(),
        );
        burst.seq = 100;
        burst.session_id = 0x4242;
        burst.subframes.push(SubFrame {
            stream_id: 2,
            flags: 0, // non-FIN -> peer has more chunks coming!
            stream_offset: 0,
            payload: b"chunk1".to_vec(),
        });
        let bb = tx_phy
            .encode_harq_burst(&pack_l2_frame(&burst).unwrap(), GearId::G3, "NT7S-2", 100, 0, 1500.0, 0.0)
            .unwrap()
            .baseband_iq;
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(bb, 1500.0, ohf_phy::DecodeMode::Wide));

        // Tick 1: SACK transmits ONLY after the 380 ms RX->TX turnaround guard!
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(tx_times.lock().unwrap().len(), 1);
        let sack_tx_t = tx_times.lock().unwrap()[0];
        assert!(
            sack_tx_t.saturating_duration_since(t0) >= Duration::from_millis(380),
            "SACK transmitted too early: {:?}",
            sack_tx_t.saturating_duration_since(t0)
        );
        assert!(
            eng.core.state.lock().unwrap().sack_yield_until.is_some(),
            "non-FIN DATA_BURST SACK must arm post-SACK half-duplex yield"
        );

        // Tick 2 (during 1.8 s yield): outbound chat DATA must NOT transmit yet!
        clock.advance(Duration::from_millis(500));
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            tx_times.lock().unwrap().len(),
            1,
            "outbound DATA collided during post-SACK yield window"
        );

        // 3. Simulate an active BUSY hold right before the yield ends, then clear BUSY:
        // when DATA transmits, busy_hold_started MUST be cleared BEFORE backend.transmit() runs!
        clock.advance(Duration::from_millis(1400));
        {
            let mut st = eng.core.state.lock().unwrap();
            st.busy_hold_started = Some(clock.now() - Duration::from_millis(200));
            st.busy_hold_items = vec!["DATA (link with NT7S-2)".to_owned()];
        }
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(tx_times.lock().unwrap().len(), 2, "outbound DATA should transmit after yield");
        assert!(
            *busy_cleared.lock().unwrap().last().unwrap(),
            "busy_hold_started must be cleared before DATA transmit() blocks for air time"
        );
    }

    fn longpath_item_rec(
        eng: &OpenHFLinkEngine,
        peer: &CallsignAddress,
        rx: &HarqRxResult,
        ack_seq: u16,
    ) -> String {
        eng.core.send_sack(peer.clone(), ack_seq, true, 0, rx, None, 1500.0, 42, None, 0, false, false);
        let item = eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap();
        assert_eq!(item.gear_id, GearId::N1);
        item.frame.meta_get("rec_gear").and_then(cbor_as_str).unwrap().to_owned()
    }

    #[test]
    fn skywave_n1_bridge_asymmetric_sack_data_yield_and_retry_separation() {
        use crate::clock::SimClock;

        let clock = Arc::new(SimClock::new());
        let hub = SimChannelHub::new();
        let backend = hub.attach("K5PO");
        let mut cfg = EngineConfig::new("K5PO");
        cfg.ack_timeout_sec = 6.0;
        let eng =
            OpenHFLinkEngine::new_with_clock(cfg, backend, None, None, Arc::clone(&clock) as _)
                .unwrap();

        // 1. N1 bridge in reply_and_rec_gear_locked for narrow G0 bursts in [6..10) dB
        let make_narrow_rx = |snr: f64, evm: f64, tau: f64| -> HarqRxResult {
            HarqRxResult {
                detected: true,
                header_ok: true,
                payload_ok: true,
                header: Some(BurstHeader {
                    gear_id: GearId::G0,
                    narrow_mode: true,
                    n_payload_blocks: 3,
                    payload_len: 48,
                    callsign: "NT7S-2".into(),
                    seq_num: 1,
                    version: 2,
                    rv: 0,
                    is_beacon: false,
                    beacon: None,
                }),
                payload: Vec::new(),
                rv: 0,
                harq_combined: false,
                harq_rv_count: 1,
                next_rv_needed: 0,
                total_cfo_hz: 0.0,
                sro_ppm: 0.0,
                est_snr_db: snr,
                evm_db: evm,
                hum_freq_hz: 0.0,
                hum_gain_db: 0.0,
                delay_spread_ms: tau,
                doppler_coherence: 0.94,
                est_doppler_hz: 0.5,
                ch_h_profile_db: Vec::new(),
                est_noise_var: 0.01,
                blanked_fraction: 0.0,
                carrier_hz: 1500.0,
                sync: None,
                tracking: None,
                raw_decoded_bytes: Vec::new(),
                eq_symbols: Vec::new(),
            }
        };
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(
                st.reply_and_rec_gear_locked(&make_narrow_rx(4.5, 0.5, 0.0), false, GearId::G1),
                (GearId::G0, GearId::G0),
                "below +6 dB narrow SNR must stay at G0"
            );
            assert_eq!(
                st.reply_and_rec_gear_locked(&make_narrow_rx(7.5, -3.5, 0.0), false, GearId::G1),
                (GearId::N1, GearId::N1),
                "+7.5 dB narrow SNR must bridge to N1 instead of trapping sender at G0"
            );
            assert_eq!(
                st.reply_and_rec_gear_locked(&make_narrow_rx(12.0, -9.0, 2.5), false, GearId::G1),
                (GearId::N1, GearId::N1),
                "tau >= 2.25 ms with strong narrow SNR should use 400-Bd N1 instead of wide G1"
            );
            let (_, rec_wide) =
                st.reply_and_rec_gear_locked(&make_narrow_rx(11.0, -7.0, 0.2), false, GearId::G1);
            assert!(rec_wide.is_wide(), "+11 dB narrow SNR with low tau should upshift to wide");
        }

        // 2. Asymmetric SACK upgrade: weak incoming G0 (+4.5 dB) + proven strong outbound (G2 @ +8 dB)
        //    must send a G1 (1.09s) SACK instead of 7.94s G0, while still recommending G0 to the peer;
        //    on a duplicate (force_robust=true), it must immediately step down below G1.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("NT7S-2").unwrap());
            st.session_id = 42;
            st.acm.set_gear(GearId::G2);
            st.acm.snr_ewma_db = Some(8.0);
            st.outbound_report_at = Some(clock.now());
        }
        let weak_rx = make_narrow_rx(4.5, 0.5, 0.0);
        let peer_addr = CallsignAddress::parse("NT7S-2").unwrap();
        eng.core.send_sack(peer_addr.clone(), 10, true, 0, &weak_rx, None, 1500.0, 42, None, 0, false, false);
        {
            let mut st = eng.core.state.lock().unwrap();
            let item = st.pending_control_tx.pop().expect("SACK queued");
            assert_eq!(item.gear_id, GearId::G1, "proven strong outbound must send G1 SACK instead of 7.94s G0");
            assert_eq!(item.frame.meta_get("rec_gear").and_then(cbor_as_str), Some("G0"));
        }
        // Severe multipath (>= 2.25 ms) must NOT upgrade narrow SACK to wide G1
        let longpath_rx = make_narrow_rx(16.0, -9.0, 2.5);
        eng.core.send_sack(peer_addr.clone(), 11, true, 0, &longpath_rx, None, 1500.0, 42, None, 0, false, false);
        {
            let mut st = eng.core.state.lock().unwrap();
            let item = st.pending_control_tx.pop().expect("longpath SACK queued");
            assert_eq!(item.gear_id, GearId::N1, "severe multipath (>= 2.25 ms) must keep SACK in N1 instead of wide G1");
        }
        // A peer that did not advertise the N1 bridge gets rec_gear G0 instead of N1; one that did gets N1.
        assert_eq!(longpath_item_rec(&eng, &peer_addr, &longpath_rx, 20), "G0");
        eng.core.state.lock().unwrap().peer_wide_n1_bridge = true;
        assert_eq!(longpath_item_rec(&eng, &peer_addr, &longpath_rx, 21), "N1");

        // Re-establish G1 last_sent_sack, then test duplicate DATA (force_robust=true) steps down to G0
        eng.core.send_sack(peer_addr.clone(), 10, true, 0, &weak_rx, None, 1500.0, 42, None, 0, false, false);
        eng.core.state.lock().unwrap().pending_control_tx.pop();
        eng.core.send_sack(peer_addr.clone(), 10, true, 0, &weak_rx, None, 1500.0, 42, None, 0, true, false);
        {
            let mut st = eng.core.state.lock().unwrap();
            let item = st.pending_control_tx.pop().expect("fallback SACK queued");
            assert_eq!(item.gear_id, GearId::G0, "duplicate-DATA force_robust must fall back to G0 SACK");
        }
        // The lost G1 SACK blocks further upgrades until the peer reports on our path again...
        clock.advance(Duration::from_secs(10));
        eng.core.send_sack(peer_addr.clone(), 12, true, 0, &weak_rx, None, 1500.0, 42, None, 0, false, false);
        assert_eq!(
            eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().gear_id,
            GearId::G0,
            "after a lost upgraded SACK, the next frame must not retry the G1 SACK on stale data"
        );
        eng.core.state.lock().unwrap().outbound_report_at = Some(clock.now());
        eng.core.send_sack(peer_addr.clone(), 13, true, 0, &weak_rx, None, 1500.0, 42, None, 0, false, false);
        assert_eq!(
            eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().gear_id,
            GearId::G1,
            "a newer outbound report re-enables the G1 SACK"
        );
        // ...and a report older than SACK_UPGRADE_MAX_REPORT_AGE_SEC is not trusted at all.
        clock.advance(Duration::from_secs_f64(SACK_UPGRADE_MAX_REPORT_AGE_SEC + 1.0));
        eng.core.send_sack(peer_addr.clone(), 14, true, 0, &weak_rx, None, 1500.0, 42, None, 0, false, false);
        assert_eq!(
            eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().gear_id,
            GearId::G0,
            "stale outbound SNR must not upgrade the SACK"
        );
        // Peer feedback on one of our narrow (G0) SACKs goes onto the wide ACM scale (-7.8 dB).
        eng.core.send_sack(peer_addr.clone(), 15, true, 0, &weak_rx, None, 1500.0, 42, None, 0, false, false);
        let g0_sack = eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap();
        assert_eq!(g0_sack.gear_id, GearId::G0);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.acm.snr_ewma_db = None;
            st.acm.evm_ewma_db = None;
        }
        let mut fb = L2Frame::new(FrameType::Sack, peer_addr.clone(), CallsignAddress::parse("K5PO").unwrap());
        fb.seq = 900;
        fb.session_id = 42;
        fb.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(i64::from(g0_sack.frame.seq).into())),
            cbor_kv("ok", CborValue::Bool(true)),
            cbor_kv("next_rv", CborValue::Integer(0.into())),
            cbor_kv("sub_count", CborValue::Integer(0.into())),
            cbor_kv("snr", CborValue::Float(10.0)),
            cbor_kv("evm", CborValue::Float(-10.0)),
        ];
        eng.core.handle_sack(&fb);
        let ewma = eng.core.state.lock().unwrap().acm.snr_ewma_db;
        assert!(
            ewma.is_some_and(|v| (v - 2.2).abs() < 0.05),
            "narrow SACK feedback must be scaled to the wide ACM scale, got {ewma:?}"
        );

        // 3. Non-FIN bulk DATA sets expect_peer_followup=true (arms 1.8s yield), while urgent chat does not
        let mut bulk_data = L2Frame::new(FrameType::Data, peer_addr.clone(), CallsignAddress::parse("K5PO").unwrap());
        bulk_data.seq = 50;
        bulk_data.session_id = 42;
        bulk_data.stream_id = StreamId::File as u8;
        bulk_data.flags = FrameFlags { fin: false, urgent: false, ..Default::default() }.to_u8();
        bulk_data.payload = b"bulk_chunk".to_vec();
        eng.core.handle_data(&bulk_data, &weak_rx, &RxBurstPacket::from_baseband(vec![], 1500.0, ohf_phy::DecodeMode::Narrow));
        {
            let mut st = eng.core.state.lock().unwrap();
            let item = st.pending_control_tx.pop().expect("bulk DATA SACK queued");
            assert!(item.expect_peer_followup, "non-FIN bulk DATA SACK must arm post-SACK half-duplex yield");
        }
        let mut chat_data = L2Frame::new(FrameType::Data, peer_addr, CallsignAddress::parse("K5PO").unwrap());
        chat_data.seq = 51;
        chat_data.session_id = 42;
        chat_data.stream_id = StreamId::Chat as u8;
        chat_data.flags = FrameFlags { fin: false, urgent: true, ..Default::default() }.to_u8();
        chat_data.payload = b"hi".to_vec();
        eng.core.handle_data(&chat_data, &weak_rx, &RxBurstPacket::from_baseband(vec![], 1500.0, ohf_phy::DecodeMode::Narrow));
        {
            let mut st = eng.core.state.lock().unwrap();
            let item = st.pending_control_tx.pop().expect("chat DATA SACK queued");
            assert!(!item.expect_peer_followup, "urgent interactive chat DATA SACK must not delay reply");
        }

        // 4. Caller vs responder retry timeout separation breaks lockstep collisions
        {
            let mut st = eng.core.state.lock().unwrap();
            st.connect_originator = "local".into();
            let caller_max = (0..16)
                .map(|_| st.compute_retry_timeout_locked(true, false))
                .fold(0.0_f64, f64::max);
            assert!((caller_max - st.ack_timeout_sec).abs() < 1e-9);
            st.connect_originator = "remote".into();
            let resp_min = (0..16)
                .map(|_| st.compute_retry_timeout_locked(true, false))
                .fold(f64::INFINITY, f64::min);
            assert!(
                resp_min - caller_max >= 1.0,
                "responder retry timeout ({resp_min:.2}s) must separate cleanly from caller ({caller_max:.2}s)"
            );
        }
    }

    /// PR #92 review: a `QSY_REQ` still waiting to go on air (BUSY hold) must not get a second
    /// REQ stacked behind it, and the retry/deadline count from the end of the REQ's TX.
    #[test]
    fn qsy_retry_waits_for_queued_req_and_rearms_from_req_tx_end() {
        use crate::clock::SimClock;
        let hub = SimChannelHub::new();
        let rig = hub.attach("M9IAN");
        let clock = Arc::new(SimClock::new());
        let eng = OpenHFLinkEngine::new_with_clock(
            EngineConfig::new("M9IAN"),
            rig,
            None,
            None,
            clock.clone(),
        )
        .unwrap();
        let t0 = clock.now();
        let secs = |s: u64| t0 + Duration::from_secs(s);
        let req_count = |eng: &OpenHFLinkEngine| {
            eng.core
                .state
                .lock()
                .unwrap()
                .pending_control_tx
                .iter()
                .filter(|c| c.frame.ftype == FrameType::QsyReq)
                .count()
        };
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.session_id = 0x42;
            st.control_gear = GearId::N1;
            let peer = CallsignAddress::parse("GM0DYU").unwrap();
            st.peer_addr = Some(peer.clone());
            let mut frame = L2Frame::new(FrameType::QsyReq, st.local_addr.clone(), peer);
            frame.session_id = 0x42;
            st.queue_control_tx_with_reply_locked(frame, GearId::N1, 1500.0, true, false, None);
            st.qsy_state = QsyState::Proposing {
                qid: 2,
                peer: "GM0DYU".into(),
                old_freq_hz: 7_044_000.0,
                target_freq_hz: 7_057_000.0,
                old_narrow: true,
                target_narrow: true,
                is_cross_band: false,
                fallback_sec: 30,
                reason: String::new(),
                advisory: None,
                next_retry_at: secs(9),
                retries_sent: 0,
                deadline: secs(30),
            };
        }
        // Retry is due but REQ #1 is still queued: no second REQ is stacked behind it.
        eng.core.service_qsy_timers(secs(10));
        assert_eq!(req_count(&eng), 1);
        assert!(matches!(
            eng.core.state.lock().unwrap().qsy_state,
            QsyState::Proposing { retries_sent: 0, .. }
        ));
        // A stale QSY_REQ from another qid must not push back the active proposal's retry.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.pending_control_tx.clear();
            st.rearm_qsy_proposal_after_req_tx_locked(Some(99), secs(25));
            let QsyState::Proposing { next_retry_at, deadline, .. } = st.qsy_state.clone() else {
                panic!("expected Proposing");
            };
            assert_eq!(deadline, secs(30));
            assert!(next_retry_at < secs(34));
        }
        // REQ #1 finally finishes on air at 25 s: retry and deadline count from its end.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.rearm_qsy_proposal_after_req_tx_locked(Some(2), secs(25));
            let QsyState::Proposing { next_retry_at, deadline, .. } = st.qsy_state.clone() else {
                panic!("expected Proposing");
            };
            assert_eq!(next_retry_at, secs(34));
            assert_eq!(deadline, secs(34));
        }
        // Past the original 30 s deadline the peer still has its turnaround to answer.
        eng.core.service_qsy_timers(secs(31));
        assert_eq!(eng.core.state.lock().unwrap().qsy_state.label(), "proposing");
        // Retry due with less than one retry interval left before deadline is skipped (no doomed TX).
        {
            let mut st = eng.core.state.lock().unwrap();
            if let QsyState::Proposing { next_retry_at, deadline, .. } = &mut st.qsy_state {
                *next_retry_at = secs(29);
                *deadline = secs(30);
            }
        }
        eng.core.service_qsy_timers(secs(29));
        assert_eq!(req_count(&eng), 0);
    }

    #[test]
    fn qsy_commit_evidence_excludes_id_and_connect_setup_frames() {
        // Frames a peer may send regardless of its QSY state must not commit a probe.
        for ft in [
            FrameType::IdFrame,
            FrameType::Connect,
            FrameType::ConnAck,
            FrameType::ConnBusy,
            FrameType::Disconnect,
            FrameType::QsyReq,
            FrameType::QsyAck,
        ] {
            assert!(!is_qsy_commit_evidence(ft), "{ft:?} must not count as QSY evidence");
        }
        for ft in [FrameType::Data, FrameType::DataBurst, FrameType::Sack] {
            assert!(is_qsy_commit_evidence(ft), "{ft:?} is session traffic");
        }
    }

    #[test]
    fn periodic_id_does_not_fire_while_idle_or_after_abort_issue_62() {
        let hub = SimChannelHub::new();
        let rig = hub.attach("KG9NI-1");
        let mut cfg = EngineConfig::new("KG9NI-1");
        cfg.cw_id_enabled = false;
        cfg.id_interval_sec = 0.05;
        let eng = OpenHFLinkEngine::new(cfg, rig, None, None).unwrap();

        // 1. Even if id_tracker looks overdue while IDLE (e.g. after a stray TX or PING),
        // run_tick() must NEVER key the radio with an autonomous ID_FRAME.
        eng.force_periodic_id_due();
        eng.core.run_tick(Duration::ZERO);
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            eng.get_status().frames_tx,
            0,
            "periodic ID_FRAME must never fire while IDLE"
        );
        assert!(
            eng.core.state.lock().unwrap().pending_control_tx.is_empty(),
            "no ID_FRAME may be queued while IDLE"
        );

        // 2. Same with CW ID enabled while IDLE.
        eng.set_cw_id_enabled(true);
        eng.force_periodic_id_due();
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            eng.get_status().cw_id_tx_count,
            0,
            "periodic CW ID must never fire while IDLE"
        );

        // 3. During an active CONNECTED session, periodic ID DOES fire (both CW and digital ID_FRAME),
        // and calling abort() clears pending ID debt so it stays silent afterward.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x1234;
        }
        eng.set_cw_id_enabled(false);
        eng.force_periodic_id_due();
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            eng.get_status().frames_tx,
            1,
            "periodic ID_FRAME must fire while CONNECTED"
        );

        // Record un-ID'd DATA TX during session, then abort -> tx_since_last_id must be cleared!
        eng.force_periodic_id_due();
        eng.abort();
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert!(
            !eng.core.state.lock().unwrap().id_tracker.id_due_eot(),
            "abort() must clear tx_since_last_id so no delayed ID fires after abort"
        );
        assert!(
            eng.core.state.lock().unwrap().last_disconnected_session.is_none(),
            "abort() must stay strictly silent and not arm stale-DATA DISCONNECT replies"
        );
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.get_status().frames_tx, 1, "no TX allowed after abort()");
    }

    #[test]
    fn disconnect_holds_idle_until_eot_id_finishes_issue_62() {
        let hub = SimChannelHub::new();
        let rig = hub.attach("KG9NI-1");
        let mut cfg = EngineConfig::new("KG9NI-1");
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new(cfg, rig, None, None).unwrap();

        let states: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let st_log = Arc::clone(&states);
        eng.set_callbacks(EngineCallbacks {
            on_state_change: Some(Arc::new(move |s, _| {
                st_log.lock().unwrap().push(s.to_owned());
            })),
            ..Default::default()
        });

        // 1. Peer DISCONNECT with cw_id_enabled=false and un-ID'd TX:
        // must hold Disconnecting until the EOT ID_FRAME finishes, THEN emit IDLE.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x4321;
            st.session_had_tx = true;
            st.id_tracker.record_tx(eng.core.clock.now(), false);
        }
        let mut disc = L2Frame::new(
            FrameType::Disconnect,
            CallsignAddress::parse("K5DAT-7").unwrap(),
            CallsignAddress::parse("KG9NI-1").unwrap(),
        );
        disc.session_id = 0x4321;
        eng.core.handle_disconnect(&disc);
        assert_eq!(
            eng.link_state(),
            LinkState::Disconnecting,
            "peer DISCONNECT must hold Disconnecting until queued EOT ID_FRAME transmits"
        );
        assert_eq!(states.lock().unwrap().as_slice(), &["DISCONNECTING"]);
        assert_eq!(eng.get_status().frames_tx, 0);

        // Next run_tick() transmits the EOT ID_FRAME and THEN transitions to IDLE.
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.get_status().frames_tx, 1, "EOT ID_FRAME must transmit before IDLE");
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert_eq!(states.lock().unwrap().as_slice(), &["DISCONNECTING", "IDLE"]);

        // 2. Local disconnect() with cw_id_enabled=true:
        // DISCONNECT burst keeps state in Disconnecting while EOT CW ID is queued;
        // IDLE is emitted only after CW ID finishes (or is disabled via set_cw_id_enabled(false)).
        states.lock().unwrap().clear();
        eng.set_cw_id_enabled(true);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x5678;
            st.session_had_tx = true;
        }
        eng.disconnect();
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        eng.core.run_tick(Duration::ZERO); // sends DISCONNECT burst, queues EOT CW ID
        assert_eq!(
            eng.link_state(),
            LinkState::Disconnecting,
            "local disconnect() with CW ID enabled must stay Disconnecting until CW ID completes"
        );
        assert!(
            states.lock().unwrap().is_empty(),
            "IDLE must not be emitted before disconnect CW ID finishes"
        );
        eng.core.run_tick(Duration::ZERO); // sends EOT CW ID, then transitions to IDLE
        assert_eq!(eng.get_status().cw_id_tx_count, 1);
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert_eq!(states.lock().unwrap().as_slice(), &["IDLE"]);

        // 3. Disabling CW ID while waiting in Disconnecting must not wedge the engine.
        states.lock().unwrap().clear();
        eng.set_cw_id_enabled(true);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x7777;
            st.session_had_tx = true;
        }
        eng.disconnect();
        eng.core.run_tick(Duration::ZERO); // sends DISCONNECT, queues CW ID, holds Disconnecting
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        eng.set_cw_id_enabled(false);
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert_eq!(states.lock().unwrap().as_slice(), &["IDLE"]);
    }

    #[test]
    fn dead_peer_timeout_caps_retries_and_jumps_to_g0_issue_62() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("K5DAT-7");
        let mut cfg = EngineConfig::new("K5DAT-7");
        cfg.narrow_only = true;
        cfg.initial_gear = GearId::N3;
        cfg.min_gear = GearId::G0;
        cfg.max_gear = GearId::N3;
        cfg.control_gear = GearId::N1;
        cfg.ack_timeout_sec = 4.0;
        cfg.max_harq_attempts = 5;
        cfg.max_link_timeouts = 3;
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig, None, None, clock.clone()).unwrap();

        // Simulate a narrow N3 connected session whose peer has vanished (no SACK/NACK ever arrives).
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("KG9NI-1").unwrap());
            st.session_id = 0x9999;
            st.connect_originator = "local".into();
            st.acm.reset_to(GearId::N3);
        }
        eng.open_stream(StreamId::Winlink as u8, "winlink-b2f", false, false, 0);
        eng.send_stream_data(
            StreamId::Winlink as u8,
            b"*** Disconnected from BBS\r\n",
            false,
            None,
            Some(false),
        )
        .unwrap();

        let mut gears_tried = Vec::new();
        let mut session_tx: Option<u64> = None;
        let mut states_seen = Vec::new();
        for _ in 0..40 {
            let ls = eng.link_state();
            if states_seen.last() != Some(&ls) {
                states_seen.push(ls);
            }
            if ls != LinkState::Connected && session_tx.is_none() {
                session_tx = Some(eng.get_status().frames_tx);
            }
            if ls == LinkState::Idle {
                break;
            }
            if let Some(inf) = eng.core.state.lock().unwrap().in_flight.as_ref() {
                gears_tried.push(inf.gear_id);
            }
            eng.core.run_tick(Duration::ZERO);
            clock.advance(Duration::from_secs(5));
        }

        assert_eq!(eng.link_state(), LinkState::Idle, "vanished peer must time out cleanly");
        assert_eq!(
            eng.get_status().last_disconnect_reason.as_deref(),
            Some("timeout")
        );
        // Cycle 1 (N3): 5 attempts + Cycle 2 (N1, zero-response): 2 attempts (RV0+RV3) + Cycle 3 (G0): 2 attempts = 9 TX max (~80-90s narrow)
        let total_tx = session_tx.expect("session ended");
        assert!(
            total_tx <= 9,
            "vanished narrow N3 peer must stop in <=9 TX bursts (not 20!), got {total_tx}"
        );
        // § 97.119(a): the un-ID'd session DATA is followed by exactly one EOT ID_FRAME, sent while
        // still Disconnecting (so a shared-radio host never sees IDLE before PTT is done).
        assert_eq!(
            eng.get_status().frames_tx,
            total_tx + 1,
            "a timed-out session must send its end-of-communication ID"
        );
        assert_eq!(eng.get_status().id_count, 1);
        assert!(
            states_seen.contains(&LinkState::Disconnecting),
            "timeout must hold Disconnecting until the EOT ID is sent: {states_seen:?}"
        );
        assert!(
            gears_tried.contains(&GearId::G0),
            "final cycle must probe survival floor G0 before dropping, tried {gears_tried:?}"
        );
        assert!(
            !eng.core.state.lock().unwrap().id_tracker.id_due_eot(),
            "dead-peer timeout must clear pending ID debt so no delayed idle ID fires"
        );
    }

    #[test]
    fn dead_peer_with_one_link_timeout_still_tries_the_survival_floor() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("K5DAT-7");
        let mut cfg = EngineConfig::new("K5DAT-7");
        cfg.narrow_only = true;
        cfg.initial_gear = GearId::N3;
        cfg.min_gear = GearId::G0;
        cfg.max_gear = GearId::N3;
        cfg.control_gear = GearId::N1;
        cfg.ack_timeout_sec = 4.0;
        cfg.max_harq_attempts = 3;
        cfg.max_link_timeouts = 1;
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig, None, None, clock.clone()).unwrap();
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("KG9NI-1").unwrap());
            st.session_id = 0x9998;
            st.connect_originator = "local".into();
            st.acm.reset_to(GearId::N3);
        }
        eng.open_stream(StreamId::Winlink as u8, "winlink-b2f", false, false, 0);
        eng.send_stream_data(StreamId::Winlink as u8, b"*** Disconnected\r\n", false, None, Some(false))
            .unwrap();
        let mut gears_tried = Vec::new();
        for _ in 0..40 {
            if eng.link_state() != LinkState::Connected {
                break;
            }
            if let Some(inf) = eng.core.state.lock().unwrap().in_flight.as_ref() {
                gears_tried.push(inf.gear_id);
            }
            eng.core.run_tick(Duration::ZERO);
            clock.advance(Duration::from_secs(5));
        }
        assert_ne!(eng.link_state(), LinkState::Connected, "vanished peer must time out");
        assert!(
            gears_tried.contains(&GearId::G0),
            "--max-link-timeouts 1 must still try the survival floor before dropping: {gears_tried:?}"
        );
    }

    #[test]
    fn listen_off_suppresses_stale_disconnect_and_auto_beacons_issue_62() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("KG9NI-1");
        let mut cfg = EngineConfig::new("KG9NI-1");
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig, None, None, clock.clone()).unwrap();

        // Arm a recently disconnected session (from graceful disconnect) + periodic auto-beacon.
        eng.configure_beacon("EN52jw", 40, 10.0, 0, true, 1500.0);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.last_disconnected_session = Some(("K5DAT-7".to_owned(), 0x2222, clock.now()));
        }

        // LISTEN OFF -> neither stale-DATA DISCONNECT reply nor periodic auto-beacon may transmit,
        // and changing accept_inbound_connects immediately pushes a status update so HUD badges flip.
        let status_flags: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let sf = Arc::clone(&status_flags);
        eng.set_callbacks(EngineCallbacks {
            on_status_update: Some(Arc::new(move |s| {
                sf.lock().unwrap().push(s.accept_inbound_connects);
            })),
            ..Default::default()
        });
        eng.set_accept_inbound_connects(false);
        assert_eq!(status_flags.lock().unwrap().as_slice(), &[false]);
        clock.advance(Duration::from_secs(20));
        let mut stale = L2Frame::new(
            FrameType::Data,
            CallsignAddress::parse("K5DAT-7").unwrap(),
            CallsignAddress::parse("KG9NI-1").unwrap(),
        );
        stale.session_id = 0x2222;
        stale.seq = 4050;
        let rx_ok = HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: Some(BurstHeader {
                gear_id: GearId::N1,
                narrow_mode: true,
                n_payload_blocks: 1,
                payload_len: 30,
                callsign: "K5DAT-7".into(),
                seq_num: 4050,
                version: 2,
                rv: 0,
                is_beacon: false,
                beacon: None,
            }),
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: 20.0,
            evm_db: -18.0,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.0,
            doppler_coherence: 0.99,
            est_doppler_hz: 0.1,
            ch_h_profile_db: Vec::new(),
            est_noise_var: 0.001,
            blanked_fraction: 0.0,
            carrier_hz: 1500.0,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
        };
        let pkt = RxBurstPacket::from_baseband(vec![], 1500.0, ohf_phy::DecodeMode::Narrow);
        {
            let mut st = eng.core.state.lock().unwrap();
            let msg = EngineCore::maybe_reply_stale_disconnect_locked(
                &mut st,
                clock.now(),
                &stale,
                &rx_ok,
                &pkt,
                None,
            );
            assert!(msg.is_none(), "LISTEN OFF must suppress stale-DATA DISCONNECT reply");
            assert!(st.pending_control_tx.is_empty());
        }
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            eng.get_status().frames_tx,
            0,
            "LISTEN OFF must suppress periodic auto-beacons"
        );

        // LISTEN OFF must also suppress stateless PING / ACK_REQ datagram SACK replies.
        let mut ping = L2Frame::new(
            FrameType::Dgram,
            CallsignAddress::parse("K5DAT-7").unwrap(),
            CallsignAddress::parse("KG9NI-1").unwrap(),
        );
        ping.seq = 500;
        ping.stream_id = StreamId::RawCq as u8;
        ping.flags = FrameFlags {
            ack_req: true,
            ..Default::default()
        }
        .to_u8();
        ping.payload = b"PING".to_vec();
        let tx_ping = eng
            .core
            .phy
            .lock()
            .unwrap()
            .encode_harq_burst(&pack_l2_frame(&ping).unwrap(), GearId::G1, "K5DAT-7", 500, 0, 1500.0, 0.0)
            .unwrap();
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx_ping.baseband_iq,
            1500.0,
            ohf_phy::DecodeMode::Wide,
        ));
        assert!(
            eng.core.state.lock().unwrap().pending_control_tx.is_empty(),
            "LISTEN OFF must suppress ACK_REQ datagram / PING auto-replies"
        );

        // LISTEN OFF must also suppress attended 1-hop auto-relay enqueueing & clear pending relays.
        eng.join_talkgroup("#PNWNET").unwrap();
        eng.set_relay_enabled(true).unwrap();
        let mut tg_msg = L2Frame::new(
            FrameType::Dgram,
            CallsignAddress::parse("K5DAT-7").unwrap(),
            CallsignAddress::parse("#PNWNET").unwrap(),
        );
        tg_msg.seq = 501;
        tg_msg.stream_id = StreamId::Chat as u8;
        tg_msg.payload = b"hello net".to_vec();
        let tx_tg = eng
            .core
            .phy
            .lock()
            .unwrap()
            .encode_harq_burst(&pack_l2_frame(&tg_msg).unwrap(), GearId::G1, "K5DAT-7", 501, 0, 1500.0, 0.0)
            .unwrap();
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx_tg.baseband_iq.clone(),
            1500.0,
            ohf_phy::DecodeMode::Wide,
        ));
        assert!(
            eng.core.state.lock().unwrap().pending_auto_relays.is_empty(),
            "LISTEN OFF must suppress 1-hop auto-relay enqueue"
        );
        // If a relay was queued while LISTEN ON and then LISTEN OFF arrives, it is cleared immediately.
        eng.set_accept_inbound_connects(true);
        tg_msg.seq = 502;
        let tx_tg2 = eng
            .core
            .phy
            .lock()
            .unwrap()
            .encode_harq_burst(&pack_l2_frame(&tg_msg).unwrap(), GearId::G1, "K5DAT-7", 502, 0, 1500.0, 0.0)
            .unwrap();
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx_tg2.baseband_iq,
            1500.0,
            ohf_phy::DecodeMode::Wide,
        ));
        assert_eq!(eng.core.state.lock().unwrap().pending_auto_relays.len(), 1);
        eng.set_accept_inbound_connects(false);
        assert!(
            eng.core.state.lock().unwrap().pending_auto_relays.is_empty(),
            "LISTEN OFF must immediately clear queued auto-relays"
        );

        // LISTEN ON restores stale-DATA DISCONNECT reply for graceful disconnects.
        eng.set_accept_inbound_connects(true);
        {
            let mut st = eng.core.state.lock().unwrap();
            let msg = EngineCore::maybe_reply_stale_disconnect_locked(
                &mut st,
                clock.now(),
                &stale,
                &rx_ok,
                &pkt,
                None,
            );
            assert!(msg.is_some(), "LISTEN ON must allow stale-DATA DISCONNECT reply");
            assert_eq!(st.pending_control_tx.len(), 1);
            assert_eq!(st.pending_control_tx[0].frame.ftype, FrameType::Disconnect);
        }
    }

    #[test]
    fn simultaneous_and_duplicate_disconnect_never_leak_tx_or_wedge_issue_62() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("KG9NI-1");
        let mut cfg = EngineConfig::new("KG9NI-1");
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig, None, None, clock.clone()).unwrap();

        let states: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let st_log = Arc::clone(&states);
        eng.set_callbacks(EngineCallbacks {
            on_state_change: Some(Arc::new(move |s, _| {
                st_log.lock().unwrap().push(s.to_owned());
            })),
            ..Default::default()
        });

        // 1. Simultaneous disconnect + leftover session_bound SACK:
        // local disconnect() queues DISCONNECT; peer DISCONNECT arrives before it transmits ->
        // must purge local DISCONNECT and leftover SACK, send at most 1 EOT ID_FRAME, and leave
        // pending_control_tx empty upon IDLE (zero post-IDLE PTT leaks).
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x1111;
            st.session_had_tx = true;
            st.id_tracker.record_tx(clock.now(), false);
            let sack = L2Frame::new(
                FrameType::Sack,
                CallsignAddress::parse("KG9NI-1").unwrap(),
                CallsignAddress::parse("K5DAT-7").unwrap(),
            );
            st.queue_control_tx_locked(sack, GearId::G1, 1500.0, true, None);
        }
        eng.disconnect();
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        // Duplicate disconnect() while peer_addr is still Some must be a no-op (no second DISCONNECT).
        eng.disconnect();
        assert_eq!(eng.core.state.lock().unwrap().pending_control_tx.len(), 1);

        let mut peer_disc = L2Frame::new(
            FrameType::Disconnect,
            CallsignAddress::parse("K5DAT-7").unwrap(),
            CallsignAddress::parse("KG9NI-1").unwrap(),
        );
        peer_disc.session_id = 0x1111;
        eng.core.handle_disconnect(&peer_disc);
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        assert_eq!(
            eng.core.state.lock().unwrap().pending_control_tx.len(),
            1,
            "simultaneous disconnect must replace local DISCONNECT with single EOT ID_FRAME"
        );
        assert_eq!(
            eng.core.state.lock().unwrap().pending_control_tx[0].frame.ftype,
            FrameType::IdFrame
        );

        // Duplicate disconnect() while holding Disconnecting with peer_addr==None must stay Disconnecting.
        eng.disconnect();
        assert_eq!(eng.link_state(), LinkState::Disconnecting);

        // One tick transmits the single EOT ID_FRAME and transitions to IDLE with empty control queue.
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert_eq!(eng.get_status().frames_tx, 1);
        assert!(eng.core.state.lock().unwrap().pending_control_tx.is_empty());
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.get_status().frames_tx, 1, "no post-IDLE TX leak allowed");

        // 2. Manual send_cw_id_now() during Disconnecting CW hold must inherit ends_disconnect (no wedge),
        // and next_timer_deadline() must advance to cw.expires once now >= cw.not_before.
        states.lock().unwrap().clear();
        eng.set_cw_id_enabled(true);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x2222;
            st.session_had_tx = true;
        }
        eng.disconnect();
        eng.core.run_tick(Duration::ZERO); // sends DISCONNECT, queues disconnect CW ID
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        let cw_expires = eng.core.state.lock().unwrap().pending_cw_id.as_ref().unwrap().expires;
        assert_eq!(
            eng.next_timer_deadline(),
            Some(cw_expires),
            "next_timer_deadline must report cw.expires once now >= cw.not_before"
        );
        eng.send_cw_id_now("DE KG9NI-1");
        assert!(
            eng.core.state.lock().unwrap().pending_cw_id.as_ref().unwrap().ends_disconnect,
            "manual CW ID overwriting disconnect CW ID must preserve ends_disconnect"
        );
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.link_state(), LinkState::Idle, "manual CW ID during Disconnecting must not wedge");
        assert_eq!(states.lock().unwrap().as_slice(), &["IDLE"]);

        // 3. abort() after disconnect() must clear last_disconnected_session (no post-ABORT stale reply).
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x3333;
        }
        eng.disconnect();
        assert!(eng.core.state.lock().unwrap().last_disconnected_session.is_some());
        eng.abort();
        assert!(
            eng.core.state.lock().unwrap().last_disconnected_session.is_none(),
            "abort() after disconnect() must clear last_disconnected_session"
        );
    }

    #[test]
    fn unattended_rejected_connect_during_disconnecting_and_eot_reply_flag_issue_62() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("KG9NI-1");
        let mut cfg = EngineConfig::new("KG9NI-1");
        cfg.unattended = true;
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig, None, None, clock.clone()).unwrap();

        // Remote-originated session ends via peer DISCONNECT -> EOT ID_FRAME must be flagged
        // is_interrogation_reply=true so >10-min unattended sessions can still ID in § 97.221(c)(2).
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x4444;
            st.connect_originator = "remote".to_owned();
            st.session_had_tx = true;
            st.id_tracker.record_tx(clock.now(), false);
        }
        let mut disc = L2Frame::new(
            FrameType::Disconnect,
            CallsignAddress::parse("K5DAT-7").unwrap(),
            CallsignAddress::parse("KG9NI-1").unwrap(),
        );
        disc.session_id = 0x4444;
        eng.core.handle_disconnect(&disc);
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.pending_control_tx.len(), 1);
            assert!(
                st.pending_control_tx[0].is_interrogation_reply,
                "EOT ID_FRAME for remote-originated session must keep is_interrogation_reply=true"
            );
        }

        // Now an inbound CONNECT arrives while Disconnecting, with CAT offline (unattended rejects it).
        // The rejected CONNECT must NOT wipe the queued EOT ID_FRAME or wedge Disconnecting.
        let mut conn = L2Frame::new(
            FrameType::Connect,
            CallsignAddress::parse("W7AW").unwrap(),
            CallsignAddress::parse("KG9NI-1").unwrap(),
        );
        conn.seq = 77;
        conn.session_id = 0x5555;
        let tx_conn = eng
            .core
            .phy
            .lock()
            .unwrap()
            .encode_harq_burst(&pack_l2_frame(&conn).unwrap(), GearId::G1, "W7AW", 77, 0, 1500.0, 0.0)
            .unwrap();
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx_conn.baseband_iq,
            1500.0,
            ohf_phy::DecodeMode::Wide,
        ));
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        assert_eq!(
            eng.core.state.lock().unwrap().pending_control_tx.len(),
            1,
            "rejected unattended inbound CONNECT must not destroy queued EOT ID_FRAME"
        );
    }

    #[test]
    fn connected_session_bypasses_passive_busy_and_dead_peer_busy_skips_delayed_eot_issue_62() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("KG9NI-1");
        let mut cfg = EngineConfig::new("KG9NI-1");
        cfg.cw_id_enabled = false;
        cfg.ack_timeout_sec = 6.0;
        cfg.max_link_timeouts = 3;
        // KG9NI's #62 contacts were 500 Hz narrow sessions (N1 control gear).
        cfg.narrow_only = true;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig.clone(), None, None, clock.clone()).unwrap();

        // 1. VARA HF / PACTOR semantics: while Connected, passive passband BUSY (not an active
        //    incoming OHF burst) must NOT block outbound DATA or trigger dead_peer_busy_timeout.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.session_carrier_hz = 1_700.0;
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x1111;
            st.last_peer_rx_mono = Some(clock.now());
        }
        eng.open_stream(1, "winlink-b2f", false, false, 0);
        eng.send_stream_data(1, b"73 de KG9NI\r", false, None, Some(false)).unwrap();

        rig.set_busy(true);
        rig.set_burst_active(false);
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            rig.tx_burst_count(),
            1,
            "Connected DATA must transmit despite passive passband BUSY"
        );
        assert!(
            eng.core.state.lock().unwrap().busy_tx_wait_since.is_none(),
            "passive passband BUSY must not arm dead_peer_busy_timeout while Connected"
        );

        // 2. While Connected, an active incoming OHF burst MUST still defer outbound DATA.
        eng.send_stream_data(1, b"more", false, None, Some(false)).unwrap();
        rig.set_burst_active(true);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.in_flight = None;
        }
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            rig.tx_burst_count(),
            1,
            "Connected DATA must defer while an active incoming OHF burst is in progress"
        );

        // 3. When dead_peer_busy_timeout fires (e.g. burst_active stays jammed for busy_dead_sec),
        //    drop straight to IDLE with ZERO delayed EOT ID_FRAME or CW ID.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.session_had_tx = true;
            st.id_tracker.record_tx(clock.now(), false);
        }
        clock.advance(Duration::from_secs(37));
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            eng.link_state(),
            LinkState::Idle,
            "dead_peer_busy_timeout must drop straight to IDLE without lingering in Disconnecting"
        );
        assert!(
            eng.core.state.lock().unwrap().pending_control_tx.is_empty(),
            "dead_peer_busy_timeout must not queue a delayed EOT ID_FRAME onto a busy channel"
        );
        assert!(eng.core.state.lock().unwrap().pending_cw_id.is_none());
        assert_eq!(rig.tx_burst_count(), 1, "dead_peer_busy_timeout must not transmit");

        // 4. Outbound CONNECT (not yet Connected) and connectionless DGRAM MUST still obey full LBT BUSY.
        rig.set_burst_active(false);
        rig.set_busy(true);
        eng.connect("K5DAT-7", None, None).unwrap();
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            rig.tx_burst_count(),
            1,
            "Connecting (outbound CONNECT) must still obey full passband BUSY"
        );
        assert!(eng.core.state.lock().unwrap().busy_tx_wait_since.is_some());
        // If CONNECT stays blocked for busy_dead_sec, dead_peer_busy_timeout drops straight to IDLE.
        clock.advance(Duration::from_secs(37));
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert!(eng.core.state.lock().unwrap().pending_control_tx.is_empty());

        // 5. Clean end-of-contact teardown (local disconnect() and remote handle_disconnect())
        //    must send DISCONNECT / EOT ID_FRAME immediately even when passive passband BUSY is ON.
        let tx_before = rig.tx_burst_count();
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x2222;
            st.session_had_tx = true;
            st.id_tracker.record_tx(clock.now(), false);
        }
        eng.disconnect();
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            rig.tx_burst_count(),
            tx_before + 1,
            "Connected disconnect() must transmit DISCONNECT immediately despite passive BUSY"
        );
        assert_eq!(eng.link_state(), LinkState::Idle);

        let tx_before_eot = rig.tx_burst_count();
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x3333;
            st.session_had_tx = true;
            st.id_tracker.record_tx(clock.now(), false);
        }
        let mut peer_disc = L2Frame::new(
            FrameType::Disconnect,
            CallsignAddress::parse("K5DAT-7").unwrap(),
            CallsignAddress::parse("KG9NI-1").unwrap(),
        );
        peer_disc.session_id = 0x3333;
        eng.core.handle_disconnect(&peer_disc);
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            rig.tx_burst_count(),
            tx_before_eot + 1,
            "Remote DISCONNECT EOT ID_FRAME must transmit immediately despite passive BUSY"
        );
        assert_eq!(eng.link_state(), LinkState::Idle);
    }

    #[test]
    fn connected_session_defers_only_to_bursts_on_its_own_slot_issue_62() {
        fn connected_engine(
            narrow: bool,
        ) -> (Arc<crate::clock::SimClock>, Arc<crate::backend::SimRigBackend>, OpenHFLinkEngine) {
            let clock = Arc::new(crate::clock::SimClock::new());
            let hub = SimChannelHub::new();
            let rig = hub.attach("KG9NI-1");
            let mut cfg = EngineConfig::new("KG9NI-1");
            cfg.cw_id_enabled = false;
            cfg.ack_timeout_sec = 6.0;
            cfg.max_link_timeouts = 3;
            cfg.narrow_only = narrow;
            let eng =
                OpenHFLinkEngine::new_with_clock(cfg, rig.clone(), None, None, clock.clone()).unwrap();
            {
                let mut st = eng.core.state.lock().unwrap();
                st.link_state = LinkState::Connected;
                st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
                st.session_id = 0x4444;
                st.session_carrier_hz = if narrow { 1_700.0 } else { USB_CARRIER_HZ as f64 };
                st.last_peer_rx_mono = Some(clock.now());
            }
            eng.open_stream(1, "winlink-b2f", false, false, 0);
            (clock, rig, eng)
        }

        // Narrow session on S3 (1700 Hz) while another QSO runs on S1 (600 Hz): our DATA, and the
        // session-bound teardown DISCONNECT, must not wait for their bursts.
        let (_clock, rig, eng) = connected_engine(true);
        rig.set_burst_span(Some((600.0, true)));
        eng.send_stream_data(1, b"73 de KG9NI\r", false, None, Some(false)).unwrap();
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_burst_count(), 1, "a burst on another narrow slot must not hold our DATA");
        assert!(
            eng.core.state.lock().unwrap().busy_tx_wait_since.is_none(),
            "a burst on another slot must not arm dead_peer_busy_timeout"
        );
        eng.core.state.lock().unwrap().in_flight = None;
        eng.disconnect();
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_burst_count(), 2, "teardown DISCONNECT must not wait for another slot's burst");

        // A burst on our own slot (with a little CFO) still holds DATA.
        let (_clock, rig, eng) = connected_engine(true);
        rig.set_burst_span(Some((1_710.0, true)));
        eng.send_stream_data(1, b"more", false, None, Some(false)).unwrap();
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_burst_count(), 0, "a burst on our own slot must hold DATA");
        rig.set_burst_span(None);
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_burst_count(), 1);

        // A Wide session fills the passband: passband BUSY is in-band, so DATA keeps full LBT,
        // and a narrow burst anywhere in the passband overlaps it.
        let (_clock, rig, eng) = connected_engine(false);
        rig.set_busy(true);
        eng.send_stream_data(1, b"wide", false, None, Some(false)).unwrap();
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_burst_count(), 0, "Wide Connected DATA must still obey passband BUSY");
        rig.set_busy(false);
        rig.set_burst_span(Some((600.0, true)));
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_burst_count(), 0, "a narrow burst inside a Wide session's band must hold it");
        rig.set_burst_span(None);
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_burst_count(), 1);

        // Remote DISCONNECT on a non-1500 Hz narrow slot (S1, 600 Hz): EOT ID_FRAME must check
        // burst overlap against its own 600 Hz slot, not the default 1500 Hz carrier.
        let (clock, rig, eng) = connected_engine(true);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.session_carrier_hz = 600.0;
            st.session_had_tx = true;
            st.id_tracker.record_tx(clock.now(), false);
        }
        let mut peer_disc = L2Frame::new(
            FrameType::Disconnect,
            CallsignAddress::parse("K5DAT-7").unwrap(),
            CallsignAddress::parse("KG9NI-1").unwrap(),
        );
        peer_disc.session_id = 0x4444;
        eng.core.handle_disconnect(&peer_disc);
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        // Burst on our actual 600 Hz slot holds the EOT ID_FRAME.
        rig.set_burst_span(Some((600.0, true)));
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            rig.tx_burst_count(),
            0,
            "a burst on our 600 Hz slot must hold the 600 Hz EOT ID"
        );
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        // Burst on unrelated 1500 Hz slot must NOT hold the 600 Hz EOT ID_FRAME.
        rig.set_burst_span(Some((1_500.0, true)));
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            rig.tx_burst_count(),
            1,
            "a burst on 1500 Hz must not hold a 600 Hz EOT ID"
        );
        assert_eq!(eng.link_state(), LinkState::Idle);
    }

    #[test]
    fn dead_peer_busy_timeout_traces_skipped_eot_id_issue_62() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("KG9NI-1");
        let mut cfg = EngineConfig::new("KG9NI-1");
        cfg.cw_id_enabled = false;
        cfg.ack_timeout_sec = 6.0;
        cfg.max_link_timeouts = 3;
        cfg.narrow_only = true;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig.clone(), None, None, clock.clone()).unwrap();
        let traces = Arc::new(Mutex::new(Vec::<String>::new()));
        let t2 = Arc::clone(&traces);
        eng.set_callbacks(EngineCallbacks {
            on_trace: Some(Arc::new(move |m| t2.lock().unwrap().push(m))),
            ..Default::default()
        });
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x5555;
            st.session_carrier_hz = 1_700.0;
            st.last_peer_rx_mono = Some(clock.now());
            st.session_had_tx = true;
            st.id_tracker.record_tx(clock.now(), false);
        }
        eng.open_stream(1, "winlink-b2f", false, false, 0);
        eng.send_stream_data(1, b"x", false, None, Some(false)).unwrap();
        rig.set_burst_span(Some((1_700.0, true)));
        eng.core.run_tick(Duration::ZERO);
        clock.advance(Duration::from_secs(37));
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert!(
            traces.lock().unwrap().iter().any(|m| m.contains("EOT station ID skipped")),
            "skipping an owed EOT ID must leave a § 97.119 audit trace: {:?}",
            traces.lock().unwrap()
        );
    }

    #[test]
    fn set_narrow_only_and_qsy_preserve_configured_wide_gears_issue_89() {
        let hub = SimChannelHub::new();
        let rig = hub.attach("IW2OHX-15");
        rig.set_cat_freq(Some(14_115_000.0), true);
        let mut cfg = EngineConfig::new("IW2OHX-15");
        cfg.narrow_only = false;
        cfg.initial_gear = GearId::G4;
        cfg.min_gear = GearId::G1;
        cfg.max_gear = GearId::G6;
        cfg.control_gear = GearId::G2;
        let eng = OpenHFLinkEngine::new(cfg, rig, None, None).unwrap();

        // Simulate BPQ sending a redundant BW2750 while already wide: must preserve current ACM.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.acm.reset_to(GearId::G5);
        }
        assert!(eng.set_narrow_only(false));
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.acm.current_gear().gear_id, GearId::G5);
            assert_eq!(st.acm.ladder()[st.acm.min_idx].gear_id, GearId::G1);
            assert_eq!(st.acm.ladder()[st.acm.max_idx].gear_id, GearId::G6);
            assert_eq!(st.control_gear, GearId::G2);
        }

        // Switching narrow -> wide must rebuild from configured init_* gears, not G2/G0/G7/G1.
        assert!(eng.set_narrow_only(true));
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.acm.current_gear().gear_id, GearId::N1);
            assert_eq!(st.control_gear, GearId::N1);
        }
        // A redundant BW500 while already narrow must keep the narrow ACM position too.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.acm.reset_to(GearId::N3);
        }
        assert!(eng.set_narrow_only(true));
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.acm.current_gear().gear_id, GearId::N3);
        }
        assert!(eng.set_narrow_only(false));
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.acm.current_gear().gear_id, GearId::G4);
            assert_eq!(st.acm.ladder()[st.acm.min_idx].gear_id, GearId::G1);
            assert_eq!(st.acm.ladder()[st.acm.max_idx].gear_id, GearId::G6);
            assert_eq!(st.control_gear, GearId::G2);
        }

        // Coordinated QSY returning narrow -> wide must also restore configured wide gears.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.apply_qsy_narrow_locked(true);
            assert_eq!(st.acm.current_gear().gear_id, GearId::N1);
            st.apply_qsy_narrow_locked(false);
            assert_eq!(st.acm.current_gear().gear_id, GearId::G4);
            assert_eq!(st.acm.ladder()[st.acm.min_idx].gear_id, GearId::G1);
            assert_eq!(st.acm.ladder()[st.acm.max_idx].gear_id, GearId::G6);
            assert_eq!(st.control_gear, GearId::G2);
        }
    }

    /// PR #90 review: a configured wide control gear of G0 must survive a narrow -> wide switch
    /// (Rust startup and the Python port both keep it; only `N1..N3` fall back to G1).
    #[test]
    fn wide_reset_keeps_configured_g0_control_gear_and_maps_n_gears_to_g1() {
        for (configured, expected) in [
            (GearId::G0, GearId::G0),
            (GearId::G3, GearId::G3),
            (GearId::N2, GearId::G1),
        ] {
            let hub = SimChannelHub::new();
            let rig = hub.attach("IW2OHX-15");
            rig.set_cat_freq(Some(14_115_000.0), true);
            let mut cfg = EngineConfig::new("IW2OHX-15");
            cfg.narrow_only = false;
            cfg.control_gear = configured;
            let eng = OpenHFLinkEngine::new(cfg, rig, None, None).unwrap();
            assert!(eng.set_narrow_only(true));
            assert!(eng.set_narrow_only(false));
            let mut st = eng.core.state.lock().unwrap();
            assert_eq!(st.control_gear, expected, "set_narrow_only, configured {configured:?}");
            st.apply_qsy_narrow_locked(true);
            st.apply_qsy_narrow_locked(false);
            assert_eq!(st.control_gear, expected, "QSY, configured {configured:?}");
        }
    }

    #[test]
    fn busy_ohfd_guard_is_pushed_only_on_change_and_never_blinds_an_overlapping_slot() {
        type Pushes = Arc<Mutex<Vec<Option<(f64, f64)>>>>;
        struct ExcludeRig {
            slots: Mutex<Vec<f32>>,
            pushes: Pushes,
        }
        impl L2RigBackend for ExcludeRig {
            fn transmit(&self, _bb: &[num_complex::Complex64], _usb: &[f64]) {}
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                None
            }
            fn get_narrow_slots_hz(&self) -> Vec<f32> {
                self.slots.lock().unwrap().clone()
            }
            fn set_narrow_slots_hz(&self, slots_hz: &[f64]) -> Option<Vec<f32>> {
                let v: Vec<f32> = slots_hz.iter().map(|&f| f as f32).collect();
                *self.slots.lock().unwrap() = v.clone();
                Some(v)
            }
            fn set_busy_exclude_band_hz(&self, band_hz: Option<(f64, f64)>) {
                self.pushes.lock().unwrap().push(band_hz);
            }
        }

        let guard = Some((2480.0, 2720.0));
        // Default slots (2250 Hz occupies up to 2450 Hz) keep the guard; a 2600 Hz slot drops it.
        let defaults: Vec<f32> = ohf_proto::DEFAULT_NARROW_SLOTS_HZ.to_vec();
        assert_eq!(effective_busy_exclude_band(true, guard, &defaults), guard);
        assert_eq!(effective_busy_exclude_band(true, guard, &[600.0, 2600.0]), None);
        assert_eq!(effective_busy_exclude_band(false, guard, &defaults), None);

        let pushes: Pushes = Arc::new(Mutex::new(Vec::new()));
        let rig = Arc::new(ExcludeRig {
            slots: Mutex::new(defaults),
            pushes: Arc::clone(&pushes),
        });
        let mut cfg = EngineConfig::new("NT7S");
        cfg.narrow_only = true;
        let eng = OpenHFLinkEngine::new(cfg, rig, None, None).unwrap();
        pushes.lock().unwrap().clear();

        eng.set_ohfd_guard_band_hz(guard);
        for _ in 0..5 {
            eng.core.emit_status();
        }
        assert_eq!(
            *pushes.lock().unwrap(),
            vec![guard],
            "status emissions must not re-push an unchanged exclusion (it locks the BUSY detector)"
        );

        // A narrow slot inside the guard band must stay BUSY-monitored.
        eng.set_narrow_slots_hz(&[600.0, 2600.0]).unwrap();
        assert_eq!(pushes.lock().unwrap().last().copied(), Some(None));
        eng.stop();
    }

    #[test]
    fn ohfd_scans_should_pause_matches_link_status_predicate() {
        let hub = SimChannelHub::new();
        let rig = hub.attach("NT7S");
        let eng = OpenHFLinkEngine::new(EngineConfig::new("NT7S"), rig, None, None).unwrap();
        let from_status = |e: &OpenHFLinkEngine| {
            let st = e.get_status();
            st.state != "IDLE" || st.rx_scans_shed_recent > 0
        };
        assert!(!eng.ohfd_scans_should_pause());
        assert_eq!(eng.ohfd_scans_should_pause(), from_status(&eng));
        for ls in [LinkState::Connecting, LinkState::Connected, LinkState::Disconnecting] {
            eng.core.state.lock().unwrap().link_state = ls;
            assert!(eng.ohfd_scans_should_pause(), "{ls:?}");
            assert_eq!(eng.ohfd_scans_should_pause(), from_status(&eng), "{ls:?}");
        }
        eng.core.state.lock().unwrap().link_state = LinkState::Idle;
        eng.stop();
    }

    #[test]
    fn abort_retries_defer_while_in_flight_is_active() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("K5PO");
        let mut cfg = EngineConfig::new("K5PO");
        cfg.ack_timeout_sec = 4.0;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig, None, None, clock.clone()).unwrap();
        let seq = {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("NT7S").unwrap());
            st.peer_capabilities = vec![CAP_STREAM_ABORT.to_owned()];
            st.session_id = 7;
            st.open_stream_locked(2, "", true, false, 0).tx_buf = b"payload".to_vec();
            drop(st);
            eng.abort_stream(2, "tx").unwrap();
            let mut st = eng.core.state.lock().unwrap();
            let seq = st.unacked_aborts.last().expect("abort tracked").seq;
            st.pending_control_tx.clear(); // mark initial send transmitted
            let mut data = k5po_frame(FrameType::Data, 20975, 2);
            data.session_id = 7;
            st.set_in_flight_locked(data, GearId::N1, 57, Vec::new(), false, None);
            seq
        };

        // Even well past 2 * ack_timeout_sec, do not re-queue STREAM_RESUME while data is in flight.
        clock.advance(Duration::from_secs(20));
        eng.core.service_abort_retries(clock.now());
        {
            let st = eng.core.state.lock().unwrap();
            assert!(
                st.pending_control_tx.is_empty(),
                "must defer STREAM_RESUME abort retry while a frame is in flight"
            );
            assert_eq!(st.unacked_aborts[0].retries, 0);
        }

        // Once in_flight clears, the abort retry runs on schedule.
        eng.core.state.lock().unwrap().in_flight = None;
        eng.core.service_abort_retries(clock.now()); // arms sent_at
        clock.advance(Duration::from_secs(9));
        eng.core.service_abort_retries(clock.now());
        let st = eng.core.state.lock().unwrap();
        assert!(
            st.pending_control_tx.iter().any(|p| p.frame.seq == seq),
            "abort retry must resume once in_flight clears"
        );
        assert_eq!(st.unacked_aborts[0].retries, 1);
    }

    #[test]
    fn calibrate_tx_logs_tx_calibrate_event() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ohf_cal_log_test_{}_{}",
            std::process::id(),
            nanos
        ));
        let logger = Arc::new(FieldTrialLogger::new(&dir, "NT7S", false, 0).unwrap());
        let log_path = logger.log_path.clone();
        let hub = SimChannelHub::new();
        let rig = hub.attach("NT7S");
        rig.set_cat_freq(Some(21_165_000.0), true);
        let cfg = EngineConfig::new("NT7S");
        let eng = OpenHFLinkEngine::new(cfg, rig, None, Some(logger)).unwrap();

        eng.start_calibrate_tx("burst_g4", Some(1.0), Some(0.25))
            .unwrap();
        std::thread::sleep(Duration::from_millis(80));
        eng.stop_calibrate_tx();

        let text = std::fs::read_to_string(&log_path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let cal: JsonValue = text
            .lines()
            .filter_map(|l| serde_json::from_str::<JsonValue>(l).ok())
            .find(|v| v.get("kind").and_then(JsonValue::as_str) == Some("tx_calibrate"))
            .expect("expected tx_calibrate JSONL event");
        assert_eq!(cal.get("mode").and_then(JsonValue::as_str), Some("burst_g4"));
        assert_eq!(cal.get("gear").and_then(JsonValue::as_str), Some("G4"));
        assert_eq!(cal.get("seq").and_then(JsonValue::as_i64), Some(1));
        assert_eq!(cal.get("tx_gain").and_then(JsonValue::as_f64), Some(0.25));
        assert_eq!(cal.get("keyed").and_then(JsonValue::as_bool), Some(true));
    }
}
