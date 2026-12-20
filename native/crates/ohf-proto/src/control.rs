//! JSON-lines L2 control commands, responses, server events, and `OHF_READY` handshake (`:7350`).

use std::collections::BTreeMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bandplan::{BandplanAdvisory, BandplanProfile};

pub const READY_PREFIX: &str = "OHF_READY ";

/// Startup readiness handshake emitted on stdout by `ohf-modemd --supervised`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyHandshake {
    pub api_port: u16,
    pub telemetry_port: u16,
    pub winlink_ctrl_port: Option<u16>,
    pub winlink_data_port: Option<u16>,
    pub pid: u32,
    pub version: String,
}

impl ReadyHandshake {
    pub fn format_line(&self) -> Result<String, serde_json::Error> {
        Ok(format!("{READY_PREFIX}{}", serde_json::to_string(self)?))
    }

    pub fn parse_line(line: &str) -> Option<Result<Self, serde_json::Error>> {
        let rest = line.trim().strip_prefix(READY_PREFIX)?;
        Some(serde_json::from_str(rest))
    }
}

/// Commands sent from client -> daemon on `:7350` (JSON-lines).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ControlCmd {
    Status,
    Connect {
        peer: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        gear: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        carrier_hz: Option<f32>,
    },
    Disconnect,
    Abort,
    SetCwId {
        enabled: bool,
    },
    StreamOpen {
        stream_id: u8,
        #[serde(default)]
        name: String,
        #[serde(default = "default_true")]
        compressible: bool,
        #[serde(default)]
        urgent: bool,
        #[serde(default)]
        resume_offset: u64,
    },
    StreamData {
        stream_id: u8,
        data_b64: String,
        #[serde(default)]
        fin: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        urgent: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        compressible: Option<bool>,
    },
    StreamResume {
        stream_id: u8,
        rx_offset: u64,
    },
    /// Abort an in-progress outgoing (`side: "tx"`) or incoming (`side: "rx"`) stream transfer
    /// (default `stream_id = 2` File) without disconnecting the link.
    StreamAbort {
        #[serde(default = "default_file_stream_id")]
        stream_id: u8,
        #[serde(default = "default_stream_abort_side")]
        side: String,
    },
    DgramTx {
        dst: String,
        data_b64: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        gear: Option<String>,
        #[serde(default)]
        stream_id: u8,
        #[serde(skip_serializing_if = "Option::is_none")]
        seq: Option<u16>,
        #[serde(default)]
        rv: u8,
        #[serde(default)]
        ack_req: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        carrier_hz: Option<f32>,
        #[serde(default)]
        backoff_ms: f32,
    },
    DgramCancel,
    SetMonitor {
        enabled: bool,
    },
    SetIgnoreBusy {
        enabled: bool,
    },
    SetTxHold {
        enabled: bool,
    },
    SetNarrowOnly {
        enabled: bool,
    },
    /// Enable, disable, or reconfigure live multi-slot 500 Hz RX monitoring without restarting.
    SetNarrowSlots {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slots_hz: Option<Vec<f32>>,
    },
    SetEnforceBandplan {
        enabled: bool,
    },
    SetProfile {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<Box<BandplanProfile>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enforce_bandplan: Option<bool>,
    },
    JoinTalkgroup {
        group: String,
    },
    LeaveTalkgroup {
        group: String,
    },
    SetRelay {
        enabled: bool,
    },
    RelayLast {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<String>,
    },
    BulletinSend {
        dst: String,
        #[serde(default)]
        title: String,
        data_b64: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gear: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        carrier_hz: Option<f32>,
        #[serde(default = "default_true")]
        compress: bool,
    },
    BulletinReqFills {
        bid: u16,
        orig: String,
        dst: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gear: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        carrier_hz: Option<f32>,
    },
    BulletinSendFills {
        bid: u16,
        /// Bulletin author; omit only when a single held bulletin has `bid`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        orig: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dst: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gear: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        carrier_hz: Option<f32>,
        #[serde(default)]
        blocks: Vec<u16>,
        #[serde(default)]
        include_header: bool,
    },
    /// fix11: change BUSY sensitivity / extra offset on the running daemon (Setup applies these live).
    SetBusySettings {
        sensitivity: String,
        #[serde(default)]
        extra_offset_db: f32,
    },
    /// fix11: change the pending-TX auto-expire on the running daemon (`None` = never).
    SetTxExpire {
        #[serde(default)]
        tx_expire_sec: Option<f32>,
    },
    TxCancel {
        #[serde(skip_serializing_if = "Option::is_none")]
        seq: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
    },
    GetHeard {
        #[serde(skip_serializing_if = "Option::is_none")]
        max_age_sec: Option<f64>,
    },
    BeaconTx {
        #[serde(skip_serializing_if = "Option::is_none")]
        grid: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pwr_dbm: Option<u8>,
        #[serde(skip_serializing_if = "Option::is_none")]
        caps: Option<u8>,
        #[serde(skip_serializing_if = "Option::is_none")]
        narrow: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        carrier_hz: Option<f32>,
    },
    BeaconConfig {
        #[serde(default)]
        grid: String,
        #[serde(default = "default_pwr_dbm")]
        pwr_dbm: u8,
        #[serde(default)]
        interval_sec: f64,
        #[serde(default)]
        caps: u8,
        #[serde(default = "default_true")]
        narrow: bool,
        #[serde(default = "default_carrier_hz")]
        carrier_hz: f32,
    },
    SetFreq {
        freq_hz: Option<f64>,
    },
    /// Propose a fail-safe coordinated CAT QSY (`QSY_REQ` / `QSY_ACK`) on the active 1-to-1 session.
    QsyPropose {
        freq_hz: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fallback_sec: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        narrow: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default)]
        confirmed: bool,
    },
    /// Accept or decline an incoming coordinated CAT QSY request awaiting operator approval.
    QsyRespond {
        accept: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        qid: Option<u16>,
    },
    /// Cancel an outgoing proposal or abort an in-progress QSY probe (rolling back if probing).
    QsyCancel,
    /// Update live coordinated QSY auto-accept policy (`auto_accept_same_band` + `auto_bands` antenna whitelist).
    SetQsyConfig {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auto_accept_same_band: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auto_bands: Option<Vec<String>>,
    },
    IdNow {
        #[serde(default)]
        text: String,
        #[serde(default)]
        cw: bool,
    },
    // --- Phase 4 Native Client & Setup Commands ---
    ListAudio,
    ListSerial,
    GetConfig,
    SetConfig {
        config: DaemonConfigPatch,
        #[serde(default)]
        save: bool,
    },
    PttTest {
        duration_ms: u16,
    },
    SetTxGain {
        gain: f32,
    },
    CalibrateTx {
        mode: CalibrateMode,
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_sec: Option<f32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        gain: Option<f32>,
    },
    SetWaterfallFps {
        fps: u16,
    },
    WinlinkConfig {
        enabled: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        control_port: Option<u16>,
        #[serde(skip_serializing_if = "Option::is_none")]
        data_port: Option<u16>,
    },
    /// Configure the parallel Deep-SNR `OHFD30/60/120` receive engine live.
    SetOhfdConfig {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        center_hz: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        save_captures: Option<bool>,
    },
    /// Transmit a single Deep-SNR `OHFD30` / `OHFD60` / `OHFD120` beacon or telemetry frame.
    OhfdTx {
        #[serde(default = "default_ohfd_tier")]
        tier: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        callsign: Option<String>,
        #[serde(default)]
        ssid: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        power_dbm: Option<i8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq: Option<u8>,
        #[serde(default)]
        schema: u8,
        #[serde(default)]
        payload: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset_hz: Option<f32>,
        /// Optional OHFD-only TX audio attenuation in dB (`0.0..=30.0`; `None` / `0.0` = full `tx_gain`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tx_backoff_db: Option<f32>,
    },
    /// Immediately abort an in-progress `OHFD` transmission without latching global TX Hold.
    OhfdAbort,
    /// Dump the latest rolling 800 Hz `OHFD` IQ window to `<log_dir>/ohfd_debug/` for diagnostics.
    OhfdDumpCapture,
    Shutdown,
}

fn default_true() -> bool {
    true
}
fn default_pwr_dbm() -> u8 {
    37
}
fn default_file_stream_id() -> u8 {
    2
}
fn default_stream_abort_side() -> String {
    "tx".to_owned()
}
fn default_carrier_hz() -> f32 {
    1500.0
}
fn default_ohfd_tier() -> String {
    "OHFD30".to_owned()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalibrateMode {
    Tone,
    BurstG4,
    Stop,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "driver", rename_all = "snake_case")]
pub enum PttConfig {
    Vox,
    Flrig {
        host: String,
        port: u16,
    },
    Rigctld {
        host: String,
        port: u16,
    },
    Civ {
        port: String,
        baud: u32,
        rig_addr: u8,
    },
    Serial {
        port: String,
        line: SerialPttLine,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SerialPttLine {
    Rts,
    Dtr,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DaemonConfigPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callsign: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_in: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_out: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_gain: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ptt: Option<PttConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub narrow_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rx_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waterfall_fps: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub winlink_enabled: Option<bool>,
}

/// Transmitter EVM cleanliness monitor snapshot (`tx_check`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TxCheckStatus {
    pub state: String,
    pub reports: u64,
    pub best_evm_db: Option<f32>,
    #[serde(default)]
    pub best_peer: Option<String>,
    #[serde(default)]
    pub best_gear: Option<String>,
    #[serde(default)]
    pub best_utc: Option<String>,
    #[serde(default)]
    pub hint: Option<String>,
}

/// One queued or waiting transmission (datagram or beacon).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TxQueueItem {
    pub kind: String,
    pub seq: u16,
    pub gear: String,
    pub bytes: u64,
    /// `queued` or `waiting`.
    pub state: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub held_sec: f64,
    #[serde(default)]
    pub expires_in_sec: Option<f64>,
}

/// A per-item TX state change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TxHistoryItem {
    pub utc: String,
    /// `queued`, `waiting`, `sending`, `sent`, `expired`, `canceled`, `failed`.
    pub state: String,
    #[serde(alias = "item_kind")]
    pub kind: String,
    pub seq: u16,
    pub gear: String,
    pub bytes: u64,
    #[serde(default)]
    pub held_sec: f64,
    #[serde(default)]
    pub dur_sec: Option<f64>,
    #[serde(default)]
    pub reason: String,
}

/// Snapshot of `OpenHFLinkEngine.get_status()` (exact parity with Phase 3 Python daemon).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinkStatus {
    pub callsign: String,
    pub state: String,
    pub peer: Option<String>,
    pub session_id: u16,
    pub last_disconnect_reason: Option<String>,
    pub tx_gear: String,
    pub tx_bps: u32,
    pub narrow_only: bool,
    pub narrow_locked: bool,
    pub unattended: bool,
    pub regulatory_blocks: u64,
    pub channel_busy: bool,
    pub ignore_busy: bool,
    pub session_carrier_hz: f32,
    pub narrow_slots_hz: Vec<f32>,
    pub monitor_dgrams: bool,
    pub dial_freq_hz: Option<f64>,
    /// `Some(false)` when the PTT driver has CAT but the last reads failed (rigctld gone, etc.).
    /// `None` for drivers without CAT (VOX, RTS/DTR) and for older daemons.
    #[serde(default)]
    pub cat_live: Option<bool>,
    /// Hamlib model number reported by rigctld (`1`/`6` are Hamlib's Dummy rigs).
    #[serde(default)]
    pub cat_rig_model: Option<i64>,
    #[serde(default)]
    pub cat_rig_name: Option<String>,
    /// Listen-before-talk is holding queued transmissions because the channel is busy.
    #[serde(default)]
    pub tx_waiting_busy: bool,
    /// What is waiting, e.g. `DGRAM/CHAT seq=41529 gear=G4`.
    #[serde(default)]
    pub tx_waiting_desc: Option<String>,
    #[serde(default)]
    pub tx_waiting_sec: Option<f64>,
    /// Operator TX Hold (pause queue): while true nothing keys.
    #[serde(default)]
    pub tx_hold: bool,
    /// Auto-expire for a transmission held by BUSY / TX Hold, in seconds. `None` = never expires (the default).
    #[serde(default)]
    pub tx_expire_sec: Option<f64>,
    /// fix11: BUSY sensitivity preset the running daemon uses ("normal" / "low"). `None` = daemon older than fix11.
    #[serde(default)]
    pub busy_sensitivity: Option<String>,
    /// fix11: extra BUSY threshold offset (dB) the running daemon uses, on top of the preset.
    #[serde(default)]
    pub busy_threshold_offset_db: Option<f64>,
    /// Queued / waiting transmissions.
    #[serde(default)]
    pub tx_pending: Vec<TxQueueItem>,
    /// Recent per-item TX state changes (sent, expired, canceled, failed, ...).
    #[serde(default)]
    pub tx_history: Vec<TxHistoryItem>,
    pub rx_snr_db: Option<f32>,
    pub rx_evm_db: Option<f32>,
    pub tx_check: TxCheckStatus,
    pub rx_cfo_hz: f32,
    pub hum_freq_hz: f32,
    pub delay_spread_ms: f32,
    pub doppler_coherence: f32,
    pub tx_queue_bytes: u64,
    pub pending_dgrams: u64,
    pub pending_beacons: u64,
    pub heard_count: u64,
    pub in_flight_seq: Option<u16>,
    pub in_flight_rv: Option<u8>,
    pub frames_tx: u64,
    pub frames_rx: u64,
    pub harq_repairs_tx: u64,
    pub harq_repairs_rx: u64,
    pub bytes_tx_app: u64,
    pub bytes_rx_app: u64,
    pub bytes_tx_wire: u64,
    #[serde(default)]
    pub stream_tx_acked: BTreeMap<String, u64>,
    #[serde(default)]
    pub stream_tx_queued: BTreeMap<String, u64>,
    #[serde(default)]
    pub stream_tx_unacked: BTreeMap<String, u64>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub peer_capabilities: Vec<String>,
    #[serde(default)]
    pub beacon_enabled: bool,
    #[serde(default)]
    pub beacon_grid: String,
    #[serde(default)]
    pub beacon_interval_sec: f64,
    #[serde(default)]
    pub id_count: u64,
    #[serde(default)]
    pub id_due_in_sec: f64,
    /// True if raised-cosine audio CW ID is enabled for disconnect EOT and 10-min periodic expiry.
    #[serde(default)]
    pub cw_id_enabled: bool,
    /// Number of audio CW IDs transmitted in this daemon session.
    #[serde(default)]
    pub cw_id_tx_count: u64,
    /// True while live/momentary calibration TX (`CALIBRATE_TX`) is keyed.
    #[serde(default)]
    pub calibrating_tx: bool,
    /// Current live digital TX gain (`0.05..=5.00`) applied by the daemon.
    #[serde(default)]
    pub tx_gain: Option<f32>,
    /// Cumulative RX audio drops (PortAudio input overflows + RX queue overflows).
    #[serde(default)]
    pub rx_audio_drops: u64,
    /// Current buffered 50 ms RX audio blocks waiting in the daemon's detector queue.
    #[serde(default)]
    pub rx_queue_depth: u32,
    /// Cumulative 50 ms RX blocks where idle preamble scans were shed by backpressure.
    #[serde(default)]
    pub rx_scans_shed: u64,
    /// 50 ms RX blocks shed by backpressure in the last 30 seconds (used for non-sticky HUD warning).
    #[serde(default)]
    pub rx_scans_shed_recent: u64,
    /// Monotonic counter incremented on each decoded RX burst with channel telemetry.
    #[serde(default)]
    pub rx_channel_seq: u64,
    /// Latest UW-estimated Doppler spread (Hz), debiased at low SNR.
    #[serde(default)]
    pub rx_doppler_hz: f32,
    /// Latest impulse QRN blanker fraction (`0.0..=1.0`).
    #[serde(default)]
    pub rx_blanked_frac: f32,
    /// Latest 16-bin passband channel magnitude profile (dB, median-normalized around 0 dB).
    #[serde(default)]
    pub rx_h_profile_db: Vec<f32>,
    /// True if `rx_h_profile_db` came from a wide burst (`G1`-`G7`, 2.4 kHz passband).
    #[serde(default)]
    pub rx_h_profile_wide: bool,
    /// Monotonic counter incremented on each peer SACK carrying SNR/EVM feedback for our TX.
    #[serde(default)]
    pub peer_report_seq: u64,
    /// Latest peer-reported SNR (dB) of our transmitted bursts.
    #[serde(default)]
    pub peer_rx_snr_db: Option<f32>,
    /// Latest peer-reported EVM (dB) of our transmitted bursts.
    #[serde(default)]
    pub peer_rx_evm_db: Option<f32>,
    /// Gear of our transmitted burst measured by `peer_rx_snr_db` / `peer_rx_evm_db`.
    #[serde(default)]
    pub peer_tx_gear: Option<String>,
    /// Active regional bandplan profile ID (e.g. `us-fcc`, `uk-rsgb`).
    #[serde(default)]
    pub profile_id: String,
    /// Active regional bandplan profile display name.
    #[serde(default)]
    pub profile_name: String,
    /// True if voluntary `bandplan` segment limits are hard-enforced like legal limits.
    #[serde(default)]
    pub enforce_bandplan: bool,
    /// Active non-blocking bandplan coaching advisory for the current dial frequency & mode.
    #[serde(default)]
    pub bandplan_advisory: Option<BandplanAdvisory>,
    /// Remaining Virtual Carrier Sense (NAV) reservation in seconds (`0.0` when clear).
    #[serde(default)]
    pub nav_remaining_sec: f32,
    /// Brief description of the overheard third-party burst holding NAV (e.g. `"W7AW DATA"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nav_source: Option<String>,
    /// Remaining CSMA/CA contention backoff window in seconds (`0.0` when clear).
    #[serde(default)]
    pub csma_backoff_sec: f32,
    /// `false` while a Winlink/VARA TNC client has sent `LISTEN OFF` (e.g. a shared-radio host such
    /// as linbpq holding the radio for another modem). The modem then answers no inbound CONNECT and
    /// sends nothing on its own: no auto-beacons, datagram SACKs, auto-relays or stale-session
    /// DISCONNECT replies. Restored when the last TNC control client disconnects.
    #[serde(default = "default_true")]
    pub accept_inbound_connects: bool,
    /// Joined `#TALKGROUP` roundtable channel names (uppercase with leading `#`).
    #[serde(default)]
    pub joined_talkgroups: Vec<String>,
    /// True when attended-only 1-hop skip-zone roundtable auto-relay is enabled (always `false` when unattended).
    #[serde(default)]
    pub relay_enabled: bool,
    /// Cumulative 1-hop roundtable relays transmitted in this daemon session.
    #[serde(default)]
    pub relay_tx_count: u64,
    /// Coordinated CAT QSY handshake state (`"idle"`, `"proposing"`, `"awaiting_approval"`, `"tuning"`, `"probing"`).
    #[serde(default)]
    pub qsy_state: String,
    /// Active QSY transaction ID when `qsy_state != "idle"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qsy_qid: Option<u16>,
    /// Target USB dial frequency (Hz) for an active coordinated QSY.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qsy_target_hz: Option<f64>,
    /// Original USB dial frequency (Hz) to restore on atomic fallback rollback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qsy_old_hz: Option<f64>,
    /// Remaining seconds before QSY timeout / automatic fallback rollback (`0.0` when idle).
    #[serde(default)]
    pub qsy_remaining_sec: f32,
    /// True if the active QSY crosses amateur bands (requires confirmation unless whitelisted in `qsy_auto_bands`).
    #[serde(default)]
    pub qsy_cross_band: bool,
    /// Optional human-readable reason for the active QSY.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qsy_reason: Option<String>,
    /// Regional bandplan advisory applying at the proposed QSY frequency, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qsy_advisory: Option<String>,
    /// True when same-band small-shift coordinated QSY requests auto-accept when CAT is live and bandplan is clean.
    #[serde(default)]
    pub qsy_auto_same_band: bool,
    /// Antenna/ATU band whitelist (e.g. `["40m", "20m"]`) allowed to auto-accept cross-band QSY requests.
    #[serde(default)]
    pub qsy_auto_bands: Vec<String>,
    /// Whether the running daemon was started with PSKReporter spotting enabled (`--pskreporter`),
    /// even if reporting is paused for a missing grid / invalid callsign (`None` on older daemons).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pskreporter_active: Option<bool>,
    /// Whether the parallel Deep-SNR `OHFD30/60/120` receiver is active (`None` on older daemons).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ohfd_enabled: Option<bool>,
    /// Configured `OHFD` sub-band center frequency in Hz (default `2600.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ohfd_center_hz: Option<f32>,
    /// Total unique `OHFD` frames decoded since daemon startup.
    #[serde(default)]
    pub ohfd_rx_count: u64,
    /// Total `OHFD` frames transmitted since daemon startup.
    #[serde(default)]
    pub ohfd_tx_count: u64,
    /// Whether an `OHFD` transmission is currently keying on air (`false` on older daemons).
    #[serde(default)]
    pub ohfd_tx_active: bool,
    /// Whether this daemon applies `OHFD_TX.tx_backoff_db` (`false` on older daemons, which
    /// silently ignore the field and transmit at full drive; PR #100 review).
    #[serde(default)]
    pub ohfd_tx_backoff_supported: bool,
    /// Wall-clock duration (ms) of the most recent `OHFD` 3-tier scan pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ohfd_last_scan_ms: Option<f32>,
    /// Most recent `OHFD` error message, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ohfd_last_error: Option<String>,
    /// Active durable `OHFD` JSONL decode log path, when logging is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ohfd_log_path: Option<String>,
    /// Whether the `ohf-igate` reporting fan-out worker is active (`None` on older daemons).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub igate_active: Option<bool>,
    /// Total APRS-IS packets uploaded by `ohf-igate` since daemon startup.
    #[serde(default)]
    pub igate_aprs_sent: u64,
    /// Total SondeHub Amateur telemetry uploads since daemon startup.
    #[serde(default)]
    pub igate_sondehub_sent: u64,
    /// Total `OHFD` spots forwarded to PSKReporter since daemon startup.
    #[serde(default)]
    pub igate_psk_forwarded: u64,
    /// Most recent `ohf-igate` error message, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub igate_last_error: Option<String>,
    /// Whether the daemon itself has an APRS-IS passcode (`--aprs-passcode` / its own
    /// `OHF_APRS_PASSCODE`); `None` when APRS-IS upload is off or on older daemons. Clients must
    /// use this rather than their own environment, which may not be the daemon's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub igate_aprs_passcode_set: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    /// Value to store in `audio_in` / `audio_out`. Newer daemons send the stable
    /// `"<name>, <host API>"` form; older ones send the PortAudio index.
    pub id: String,
    pub name: String,
    pub is_default: bool,
    #[serde(default)]
    pub sample_rates: Vec<u32>,
    /// PortAudio host API (`MME`, `Windows WASAPI`, ...), when the daemon reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostapi: Option<String>,
    /// Current PortAudio index (informational only; it changes when devices change).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SerialPortInfo {
    pub port: String,
    pub description: String,
    pub vid: Option<u16>,
    pub pid: Option<u16>,
}

/// Asynchronous server events pushed over `:7350` (JSON-lines).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ServerEvent {
    LinkStatus(Box<LinkStatus>),
    State {
        state: String,
        peer: Option<String>,
    },
    StreamData {
        stream_id: u8,
        offset: u64,
        data_b64: String,
        fin: bool,
    },
    StreamResumeReq {
        stream_id: u8,
        rx_offset: u64,
    },
    StreamAbort {
        stream_id: u8,
        #[serde(default)]
        side: String,
        #[serde(default)]
        by: String,
    },
    DgramRx {
        src: String,
        dst: String,
        #[serde(default)]
        addressed_to_us: bool,
        #[serde(default)]
        stream_id: u8,
        #[serde(default)]
        seq: u16,
        #[serde(default)]
        gear: String,
        #[serde(default)]
        snr_db: Option<f32>,
        #[serde(default)]
        evm_db: Option<f32>,
        #[serde(default)]
        cfo_hz: Option<f32>,
        #[serde(default)]
        carrier_hz: Option<f32>,
        #[serde(default)]
        rf_freq_hz: Option<f64>,
        #[serde(default)]
        delay_spread_ms: Option<f32>,
        #[serde(default)]
        coherence: Option<f32>,
        data_b64: String,
    },
    DgramAck {
        src: String,
        #[serde(alias = "ack_seq", default)]
        seq: u16,
        #[serde(default)]
        snr_db: Option<f32>,
        #[serde(default)]
        evm_db: Option<f32>,
        #[serde(default)]
        rec_gear: Option<String>,
    },
    BeaconRx {
        src: String,
        #[serde(alias = "tx_grid", default)]
        grid: String,
        #[serde(alias = "tx_pwr_dbm", default)]
        pwr_dbm: Option<u8>,
        #[serde(default)]
        caps: u8,
        #[serde(default)]
        caps_names: Vec<String>,
        #[serde(default)]
        beacon_seq: u8,
        #[serde(default)]
        gear: String,
        #[serde(default)]
        snr_db: Option<f32>,
        #[serde(default)]
        evm_db: Option<f32>,
        #[serde(default)]
        carrier_hz: Option<f32>,
        #[serde(default)]
        rf_freq_hz: Option<f64>,
        #[serde(default)]
        delay_spread_ms: Option<f32>,
        #[serde(default)]
        coherence: Option<f32>,
    },
    SpotRx(Value),
    FileRx {
        phase: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(alias = "total", default)]
        size: Option<u64>,
        #[serde(default)]
        sha256: Option<String>,
        #[serde(alias = "received", default)]
        bytes_rx: Option<u64>,
        #[serde(default)]
        pct: Option<f32>,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        sha_ok: Option<bool>,
        #[serde(default)]
        snr_db: Option<f32>,
        #[serde(default)]
        peer: Option<String>,
        #[serde(default)]
        error: Option<String>,
    },
    WinlinkStatus {
        enabled: bool,
        control_port: u16,
        data_port: u16,
        client_connected: bool,
        mycall: Option<String>,
        bw_hz: u16,
        buffer_bytes: u64,
    },
    DaemonAlert {
        level: String,
        code: String,
        message: String,
    },
    /// Delivered `#TALKGROUP` roundtable broadcast message (direct or 1-hop relayed).
    TalkgroupRx {
        group: String,
        orig: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<String>,
        #[serde(default)]
        hop: u8,
        #[serde(default)]
        seq: u16,
        #[serde(default)]
        gear: String,
        #[serde(default)]
        snr_db: Option<f32>,
        #[serde(default)]
        carrier_hz: Option<f32>,
        #[serde(default)]
        rf_freq_hz: Option<f64>,
        text: String,
    },
    /// FLAMP-style multicast bulletin progress, completion, or incoming fill request (`StreamId::Bulletin`).
    BulletinRx {
        /// `progress`, `complete`, `fill_req`, `tx_started`, or `error`.
        phase: String,
        bid: u16,
        orig: String,
        dst: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        total_blocks: u16,
        #[serde(default)]
        received_blocks: u16,
        #[serde(default)]
        missing_blocks: Vec<u16>,
        #[serde(default)]
        want_header: bool,
        #[serde(default)]
        total_bytes: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha256_hex: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha_ok: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data_b64: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requester: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snr_db: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Coordinated CAT QSY (`QSY_REQ` / `QSY_ACK`) lifecycle & approval notification.
    QsyState {
        /// `proposed`, `incoming_request`, `accepted`, `probing`, `committed`, `rolled_back`, `rejected`, `cancelled`, or `failed`.
        phase: String,
        qid: u16,
        peer: String,
        from_hz: f64,
        to_hz: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_band: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_band: Option<String>,
        #[serde(default)]
        is_cross_band: bool,
        #[serde(default)]
        narrow: bool,
        #[serde(default)]
        fallback_sec: u16,
        #[serde(default)]
        requires_confirm: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        advisory: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Decoded Deep-SNR `OHFD30` / `OHFD60` / `OHFD120` beacon or telemetry frame.
    OhfdRx {
        ts_utc: String,
        /// Estimated UTC start of the transmitted frame, rounded to the second.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame_start_utc: Option<String>,
        tier: String,
        src: String,
        ssid: u8,
        full_callsign: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        power_dbm: Option<i8>,
        seq: u8,
        schema: u8,
        payload: Value,
        carrier_hz: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rf_freq_hz: Option<f64>,
        snr_2500_db: f32,
        drift_hz_per_min: f32,
        decoder_stage: String,
        raw_hex: String,
    },
    /// Slow, zoomed fine-resolution FFT row covering the `OHFD` sub-band (default `2500..2700 Hz`).
    OhfdWaterfallRow {
        center_hz: f32,
        span_hz: f32,
        row_sec: f32,
        bins_u8: Vec<u8>,
    },
}

/// Generic command response envelope (`"ok": true | false`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlResp {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cmd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}
