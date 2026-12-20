//! Shared UI-agnostic client state store & high-level operator controller (`ohf-app`).

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use chrono::{DateTime, Utc};
use ohf_proto::{
    state_flags, AudioDeviceInfo, BandplanProfile, CalibrateMode, CallingMode, ControlCmd,
    LinkStatus, ProfileEntry, ProfileRegistry, SerialPortInfo, ServerEvent, StreamId,
    TelemetryFrame,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::adif::{append_adif, QsoLogEntry};
use crate::client::OhfConnection;
use crate::coaching::CoachingMonitor;
use crate::config::{ClientConfig, DaemonMode};
use crate::profiles_sync::{
    default_profiles_dir, sync_verified_profiles_online, ProfileSyncState,
};
use crate::qsl::{render_qsl_for_state, QslRenderResult};
use crate::supervisor::{probe_local_devices, SupervisedDaemon};
use crate::updater::{
    apply_verified_update, check_latest_release, default_update_stage_root, detect_install_kind,
    download_and_verify_release_asset_for, ApplyUpdateResult, InstallKind, ReleaseInfo,
    UpdateCheckOutcome, UpdateState,
};
use crate::waterfall::{OhfdWaterfallStore, WaterfallStore};

pub const MAX_CHAT_HISTORY: usize = 500;
pub const MAX_QSO_FEED: usize = 300;
pub const MAX_TALKGROUP_HISTORY: usize = 300;
pub const MAX_BULLETIN_ITEMS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected {
        host: String,
        api_port: u16,
        telemetry_port: u16,
        managed: bool,
    },
    Error(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ChatTxStatus {
    /// Outgoing DGRAM_TX RPC is in flight; daemon has not assigned `seq` yet.
    Submitting { epoch: u64 },
    /// Outgoing DGRAM tracked on connection `epoch` by `seq`.
    Dgram {
        epoch: u64,
        seq: u16,
        state: String,
        reason: String,
        expires_in_sec: Option<f64>,
    },
    /// Outgoing reliable ARQ Stream #1 message tracked against `stream_tx_acked["1"]`.
    Stream {
        epoch: u64,
        end_offset: u64,
        state: String,
        reason: String,
    },
    /// Latched terminal state (`sent`, `expired`, `canceled`, `failed`) — immune to history eviction and restarts.
    Terminal {
        seq: Option<u16>,
        state: String,
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub id: u64,
    pub utc: DateTime<Utc>,
    pub from: String,
    pub text: String,
    pub is_local: bool,
    pub is_system: bool,
    /// Datagram sequence number of a locally sent message, if applicable.
    pub tx_seq: Option<u16>,
    /// Live / latched transmission status for local messages.
    pub tx_status: Option<ChatTxStatus>,
    /// Source callsign of an incoming CQ / datagram that the operator can click to Connect.
    pub reply_callsign: Option<String>,
    /// Audio carrier frequency (Hz) where the incoming CQ / datagram was received.
    pub reply_carrier_hz: Option<f32>,
    /// RF frequency (Hz, dial + audio carrier) on which this TX or RX message occurred (`None` if unknown or system message).
    pub rf_freq_hz: Option<f64>,
}

impl ChatMessage {
    /// Returns `(state, reason, expires_in_sec, hover_text)` for rendering a TX status badge.
    pub fn tx_badge(&self, ls: Option<&LinkStatus>) -> Option<(String, String, Option<f64>, String)> {
        if let Some(st) = &self.tx_status {
            return Some(match st {
                ChatTxStatus::Submitting { .. } => (
                    "queued".into(),
                    String::new(),
                    None,
                    "submitting to modem...".into(),
                ),
                ChatTxStatus::Dgram {
                    seq,
                    state,
                    reason,
                    expires_in_sec,
                    ..
                } => {
                    let hover = if reason.is_empty() {
                        format!("seq={seq}")
                    } else {
                        format!("seq={seq} — {reason}")
                    };
                    (state.clone(), reason.clone(), *expires_in_sec, hover)
                }
                ChatTxStatus::Stream {
                    end_offset,
                    state,
                    reason,
                    ..
                } => {
                    let hover = if reason.is_empty() {
                        format!("stream #1 byte={end_offset}")
                    } else {
                        format!("stream #1 byte={end_offset} — {reason}")
                    };
                    (state.clone(), reason.clone(), None, hover)
                }
                ChatTxStatus::Terminal { seq, state, reason } => {
                    let base = seq
                        .map(|s| format!("seq={s}"))
                        .unwrap_or_else(|| "stream #1".into());
                    let hover = if reason.is_empty() {
                        base
                    } else {
                        format!("{base} — {reason}")
                    };
                    (state.clone(), reason.clone(), None, hover)
                }
            });
        }
        let seq = self.tx_seq?;
        let (state, reason, left) = dgram_state_from_link_status(ls, seq);
        let hover = if reason.is_empty() {
            format!("seq={seq}")
        } else {
            format!("seq={seq} — {reason}")
        };
        Some((state, reason, left, hover))
    }
}

pub fn dgram_state_from_link_status(ls: Option<&LinkStatus>, seq: u16) -> (String, String, Option<f64>) {
    let Some(ls) = ls else {
        return ("queued".into(), String::new(), None);
    };
    if let Some(p) = ls.tx_pending.iter().find(|p| p.seq == seq && p.kind.starts_with("DGRAM")) {
        return (p.state.clone(), p.reason.clone(), p.expires_in_sec);
    }
    if let Some(h) = ls.tx_history.iter().rev().find(|h| h.seq == seq && h.kind.starts_with("DGRAM")) {
        return (h.state.clone(), h.reason.clone(), None);
    }
    ("queued".into(), String::new(), None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferDir {
    Outgoing,
    Incoming,
}

#[derive(Debug, Clone)]
pub struct FileTransferItem {
    pub id: u64,
    pub dir: TransferDir,
    pub name: String,
    pub peer: String,
    pub size: u64,
    pub bytes_done: u64,
    pub sha256: String,
    pub sha_ok: Option<bool>,
    pub path: Option<String>,
    pub done: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TalkgroupMessage {
    pub ts: DateTime<Utc>,
    pub group: String,
    pub orig: String,
    pub via: Option<String>,
    pub hop: u8,
    pub seq: u16,
    pub gear: String,
    pub snr_db: Option<f32>,
    pub outgoing: bool,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct BulletinItem {
    pub bid: u16,
    pub orig: String,
    pub dst: String,
    pub title: String,
    pub outgoing: bool,
    pub phase: String,
    pub total_blocks: u16,
    pub received_blocks: u16,
    pub missing_blocks: Vec<u16>,
    pub want_header: bool,
    pub total_bytes: u32,
    pub sha256_hex: Option<String>,
    pub sha_ok: Option<bool>,
    pub saved_path: Option<String>,
    pub preview_text: Option<String>,
    pub pending_fill_requesters: Vec<String>,
    pub pending_fill_blocks: Vec<u16>,
    pub snr_db: Option<f32>,
    pub error: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// An outgoing coordinated QSY that needs the operator's explicit confirmation (cross-band
/// without `auto_bands`, or a bandplan advisory). The GUI shows a confirm dialog; the TUI asks
/// for `/qsy-peer … --confirm`.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingQsyConfirm {
    pub freq_hz: f64,
    pub fallback_sec: Option<u16>,
    pub narrow: Option<bool>,
    pub reason: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct PendingQsyPrompt {
    pub qid: u16,
    pub peer: String,
    pub from_hz: f64,
    pub to_hz: f64,
    pub from_band: Option<String>,
    pub to_band: Option<String>,
    pub is_cross_band: bool,
    pub narrow: bool,
    pub fallback_sec: u16,
    pub advisory: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HeardEntry {
    pub callsign: String,
    pub last_seen: DateTime<Utc>,
    pub snr_db: f32,
    pub evm_db: f32,
    pub carrier_hz: f32,
    pub rf_freq_hz: Option<f64>,
    pub gear: String,
    pub grid: String,
    pub caps: Vec<String>,
    pub last_kind: String,
    pub rx_count: u32,
}

#[derive(Debug, Clone)]
pub struct QsoFeedItem {
    pub utc: DateTime<Utc>,
    pub src: String,
    pub dst: String,
    pub carrier_hz: f32,
    pub rf_freq_hz: Option<f64>,
    pub gear: String,
    pub snr_db: Option<f32>,
    pub text: String,
    pub addressed_to_us: bool,
}

/// Format an RF frequency in Hz as a compact MHz string (e.g. `"14.1465 MHz"`), returning `None`
/// when unknown, non-finite, or below 100 kHz.
pub fn format_rf_freq_mhz(rf_freq_hz: Option<f64>) -> Option<String> {
    let hz = rf_freq_hz?;
    if !hz.is_finite() || hz < 100_000.0 {
        return None;
    }
    Some(format!("{:.4} MHz", hz / 1e6))
}

/// Expand the editable Rapid QSO CQ template (`{CALL}`, `{GRID}`, case-insensitive) into clean
/// over-the-air text. Blank templates fall back to `DEFAULT_RAPID_QSO_CQ` (`"CQ DE {CALL} {GRID}"`).
pub fn format_rapid_qso_cq(template: &str, callsign: &str, grid: &str) -> String {
    let tmpl = if template.trim().is_empty() {
        crate::config::DEFAULT_RAPID_QSO_CQ
    } else {
        template.trim()
    };
    let call = callsign.trim().to_ascii_uppercase();
    let grid_raw = grid.trim();
    let grid_clean: String = if grid_raw.len() >= 4
        && grid_raw.as_bytes()[0].is_ascii_alphabetic()
        && grid_raw.as_bytes()[1].is_ascii_alphabetic()
        && grid_raw.as_bytes()[2].is_ascii_digit()
        && grid_raw.as_bytes()[3].is_ascii_digit()
    {
        let mut s = String::with_capacity(grid_raw.len());
        for (i, ch) in grid_raw.chars().enumerate() {
            if i < 2 {
                s.push(ch.to_ascii_uppercase());
            } else if i < 6 && ch.is_ascii_alphabetic() {
                s.push(ch.to_ascii_lowercase());
            } else {
                s.push(ch);
            }
        }
        s
    } else {
        grid_raw.to_owned()
    };
    let with_call = replace_placeholder_ci(tmpl, "{CALL}", &call);
    let expanded = replace_placeholder_ci(&with_call, "{GRID}", &grid_clean);
    expanded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Keep a frontend's editable CQ text in step with the expanded `rapid_qso_cq` template.
///
/// `expanded` is the current [`format_rapid_qso_cq`] result and `last_auto` the last value this
/// function placed in `cq_input`. When the expansion changes (new callsign / grid after the
/// First-Run Wizard, an edited template), `cq_input` follows it unless the operator typed their
/// own text into it.
pub fn sync_auto_cq_text(cq_input: &mut String, last_auto: &mut String, expanded: String) {
    if expanded != *last_auto {
        if cq_input.trim().is_empty() || *cq_input == *last_auto {
            *cq_input = expanded.clone();
        }
        *last_auto = expanded;
    }
}

/// Replace every ASCII-case-insensitive occurrence of `placeholder` (e.g. `{Call}`) in `text`.
fn replace_placeholder_ci(text: &str, placeholder: &str, value: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.char_indices().map(|(i, _)| i).find(|&i| {
        rest.as_bytes()
            .get(i..i + placeholder.len())
            .is_some_and(|b| b.eq_ignore_ascii_case(placeholder.as_bytes()))
    }) {
        out.push_str(&rest[..pos]);
        out.push_str(value);
        rest = &rest[pos + placeholder.len()..];
    }
    out.push_str(rest);
    out
}

/// Live state for periodic Auto-CQ calling with an operator safety timeout.
#[derive(Debug, Clone, Default)]
pub struct AutoCqStatus {
    pub active: bool,
    pub message: String,
    pub gear: String,
    pub carrier_hz: f32,
    pub stream_id: u8,
    pub interval_sec: u32,
    pub timeout_min: u32,
    pub stop_on_reply: bool,
    pub started_at: Option<Instant>,
    pub expires_at: Option<Instant>,
    pub next_tx_at: Option<Instant>,
    pub sent_count: u32,
    pub deferred_busy: bool,
    pub last_stop_reason: Option<String>,
}

impl AutoCqStatus {
    pub fn remaining_timeout_sec(&self) -> u64 {
        self.expires_at
            .map(|e| e.saturating_duration_since(Instant::now()).as_secs())
            .unwrap_or(0)
    }

    pub fn remaining_next_tx_sec(&self) -> u64 {
        self.next_tx_at
            .map(|t| t.saturating_duration_since(Instant::now()).as_secs())
            .unwrap_or(0)
    }

    pub fn stop(&mut self, reason: impl Into<String>) {
        self.active = false;
        self.deferred_busy = false;
        self.expires_at = None;
        self.next_tx_at = None;
        self.last_stop_reason = Some(reason.into());
    }
}

/// Notice to show instead of sending `OHFD_TX` when the operator set a non-zero OHFD drive backoff
/// but the connected daemon's status does not advertise support for it (PR #100 review).
///
/// When connected (`is_connected == true`) but `ls` has not arrived yet, fails closed for non-zero
/// backoff so a fast send right after connect/reconnect cannot bypass the check against an older
/// remote daemon. When offline (`is_connected == false`), returns `None` so `send_cmd_async`
/// reports the normal offline notice.
pub(crate) fn ohfd_backoff_unsupported_notice(
    ls: Option<&LinkStatus>,
    is_connected: bool,
    backoff_db: f32,
) -> Option<String> {
    if backoff_db <= 0.0 {
        return None;
    }
    let drive_s = ohf_proto::format_ohfd_drive_db(backoff_db);
    let Some(ls) = ls else {
        if is_connected {
            return Some(format!(
                "OHFD TX not sent yet: waiting for daemon status before applying {drive_s} OHFD Drive. Try again in a moment."
            ));
        }
        return None;
    };
    if ls.ohfd_tx_backoff_supported {
        return None;
    }
    Some(format!(
        "OHFD TX not sent: this daemon is too old to apply the {drive_s} OHFD Drive and \
         would transmit at full drive. Upgrade the daemon, or set OHFD Drive to 0 dB and lower \
         your rig's power by hand."
    ))
}

/// Complete client UI snapshot shared by `ohf-gui` and `ohf-tui`.
/// Split a station callsign such as `NT7S-7` into `("NT7S", 7)` for `OHFD_TX`, whose frame
/// carries the SSID natively. Anything that is not `BASE-<0..=15>` is returned unchanged with
/// SSID 0 (the daemon then validates it).
pub fn split_callsign_ssid(call: &str) -> (String, u8) {
    let c = call.trim().to_ascii_uppercase();
    if let Some((base, ssid)) = c.rsplit_once('-') {
        if let Ok(n) = ssid.parse::<u8>() {
            if n <= 15 && !base.is_empty() {
                return (base.to_owned(), n);
            }
        }
    }
    (c, 0)
}

/// One decoded Deep-SNR `OHFD30` / `OHFD60` / `OHFD120` frame displayed by both GUI and TUI.
#[derive(Debug, Clone, PartialEq)]
pub struct OhfdRxRecord {
    pub ts_utc: String,
    pub tier: String,
    pub full_callsign: String,
    pub grid: Option<String>,
    pub power_dbm: Option<i8>,
    pub seq: u8,
    pub schema: u8,
    pub payload: serde_json::Value,
    pub carrier_hz: f32,
    pub rf_freq_hz: Option<f64>,
    pub snr_2500_db: f32,
    pub drift_hz_per_min: f32,
    pub decoder_stage: String,
    pub raw_hex: String,
}

impl OhfdRxRecord {
    pub fn short_summary(&self) -> String {
        let grid = self.grid.as_deref().unwrap_or("NO_FIX");
        let pwr = self
            .power_dbm
            .map(|p| format!("{p:+}dBm"))
            .unwrap_or_else(|| "N/A".to_owned());
        format!(
            "{} {:<10} {} {} {:+.1}dB ({})",
            self.tier, self.full_callsign, grid, pwr, self.snr_2500_db, self.decoder_stage
        )
    }

    pub fn payload_summary(&self) -> String {
        let p = &self.payload;
        match p.get("kind").and_then(serde_json::Value::as_str) {
            Some("beacon") => {
                let tag = p.get("tag").and_then(serde_json::Value::as_str).unwrap_or("");
                if tag.is_empty() {
                    "BEACON".to_owned()
                } else {
                    format!("BEACON tag={tag}")
                }
            }
            Some("short_text") => {
                let txt = p.get("text").and_then(serde_json::Value::as_str).unwrap_or("");
                format!("TXT: {txt}")
            }
            Some("balloon") => {
                let alt = p
                    .get("altitude_m")
                    .and_then(serde_json::Value::as_u64)
                    .map(|v| format!("{v}m"))
                    .unwrap_or_else(|| "?".into());
                let tc = p
                    .get("temp_c")
                    .and_then(serde_json::Value::as_i64)
                    .map(|v| format!("{v}C"))
                    .unwrap_or_else(|| "?".into());
                let mv = p
                    .get("voltage_mv")
                    .and_then(serde_json::Value::as_u64)
                    .map(|v| format!("{:.2}V", v as f64 / 1000.0))
                    .unwrap_or_else(|| "?".into());
                format!("BLN {alt} {tc} {mv}")
            }
            Some("weather") => {
                let tc = p
                    .get("temp_c")
                    .and_then(serde_json::Value::as_i64)
                    .map(|v| format!("{v}C"))
                    .unwrap_or_else(|| "?".into());
                let hp = p
                    .get("pressure_hpa")
                    .and_then(serde_json::Value::as_u64)
                    .map(|v| format!("{v}hPa"))
                    .unwrap_or_else(|| "?".into());
                let rh = p
                    .get("humidity_pct")
                    .and_then(serde_json::Value::as_u64)
                    .map(|v| format!("{v}%"))
                    .unwrap_or_else(|| "?".into());
                format!("WX {tc} {hp} {rh}")
            }
            Some("aprs_telemetry") => format!(
                "APRS T# {}",
                p.get("ch")
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "[]".into())
            ),
            Some("extended_call") => format!(
                "EXT {}",
                p.get("call_suffix")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
            ),
            Some("precision_pos") => format!(
                "POS {}/{}",
                p.get("lat_sub7").and_then(serde_json::Value::as_u64).unwrap_or(0),
                p.get("lon_sub7").and_then(serde_json::Value::as_u64).unwrap_or(0)
            ),
            Some("raw") => format!(
                "RAW {}",
                p.get("bits38_hex")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
            ),
            _ => format!("S{}", self.schema),
        }
    }
}

pub struct AppState {
    pub profile_name: Option<String>,
    pub config: ClientConfig,
    pub conn_state: ConnectionState,
    /// True while a daemon start/connect or stop/disconnect transition is actively running.
    pub lifecycle_busy: bool,
    pub link_status: Option<LinkStatus>,
    pub waterfall: WaterfallStore,
    pub chat: VecDeque<ChatMessage>,
    pub chat_rx_utf8_buf: Vec<u8>,
    pub transfers: Vec<FileTransferItem>,
    pub heard: BTreeMap<String, HeardEntry>,
    pub qso_feed: VecDeque<QsoFeedItem>,
    pub qso_log: Vec<QsoLogEntry>,
    pub talkgroup_feed: VecDeque<TalkgroupMessage>,
    pub bulletins: Vec<BulletinItem>,
    pub pending_qsy: Option<PendingQsyPrompt>,
    pub pending_qsy_confirm: Option<PendingQsyConfirm>,
    pub active_slot_hz: f32,
    pub audio_inputs: Vec<AudioDeviceInfo>,
    pub audio_outputs: Vec<AudioDeviceInfo>,
    pub serial_ports: Vec<SerialPortInfo>,
    pub devices_probing: bool,
    pub device_probe_error: Option<String>,
    /// Latest async notice for the status bar. Write it only through [`Self::set_last_notice`]
    /// so `last_notice_seq` advances and frontends with their own banner (ohf-tui) show it.
    pub last_notice: Option<String>,
    /// Monotonic counter bumped whenever an asynchronous daemon/controller notice is recorded via
    /// [`Self::set_last_notice`], so frontends with their own local status banner (like `ohf-tui`)
    /// can let newer daemon errors supersede an older local command banner.
    pub last_notice_seq: u64,
    pub winlink_connected: bool,
    pub winlink_buffer_bytes: u64,
    pub auto_cq: AutoCqStatus,
    pub update_state: UpdateState,
    pub update_restart_requested: bool,
    pub gpu_adapter_info: Option<String>,
    pub gpu_is_software: bool,
    pub conn_epoch: u64,
    pub coaching: CoachingMonitor,
    pub bandplan_registry: ProfileRegistry,
    pub profile_sync_state: ProfileSyncState,
    pub ohfd_rx_log: VecDeque<OhfdRxRecord>,
    pub ohfd_waterfall: OhfdWaterfallStore,
    last_applied_tx_gain_band: Option<String>,
    pending_band_tx_gain: Option<(String, f32)>,
    next_transfer_id: u64,
    next_chat_id: u64,
    stream1_queued_bytes: u64,
}

/// Rugged gear for rapid-QSO macros, CQ and Auto-CQ on a 500 Hz narrow session or slot (PR #79).
pub const NARROW_QSO_GEAR: &str = "N1";

/// A TX slot this far (Hz) from the 1500 Hz center is a 500 Hz narrow slot (`S1`–`S4`).
const NARROW_SLOT_OFFSET_HZ: f32 = 40.0;

/// Gear for rapid-QSO macros, CQ and Auto-CQ, shared by `ohf-gui` and `ohf-tui` (PR #79): rugged
/// `N1` while the session is 500 Hz narrow or the TX slot is off-center, otherwise `wide_gear`
/// (each frontend's own Wide default). Python `ohf-qso` defaults to the same `N1`.
pub fn rapid_qso_gear(narrow_only: bool, active_slot_hz: f32, wide_gear: &str) -> String {
    if narrow_only || (active_slot_hz - ohf_proto::USB_CARRIER_HZ).abs() >= NARROW_SLOT_OFFSET_HZ {
        NARROW_QSO_GEAR.to_owned()
    } else {
        wide_gear.to_owned()
    }
}

impl AppState {
    /// Live session `narrow_only` while a modem is reporting status, else Setup's saved option.
    /// Shared by the GUI and TUI (Issue #70) so CQ / Auto-CQ / ADIF submode all agree.
    pub fn effective_narrow_only(&self) -> bool {
        self.link_status
            .as_ref()
            .map(|ls| ls.narrow_only)
            .unwrap_or(self.config.narrow_only)
    }

    /// Issue #70: a running Auto-CQ keeps the gear it was started with. Once the session goes
    /// 500 Hz narrow (auto-narrow preset or "Switch to 500 Hz Narrow"), a wide gear would be
    /// refused on every call, so move it to N1. Narrow gears are legal in Wide mode and stay.
    pub(crate) fn narrow_auto_cq_gear_if_needed(&mut self) {
        if !self.auto_cq.active || !self.effective_narrow_only() {
            return;
        }
        let is_wide = ohf_proto::GearId::from_str_id(&self.auto_cq.gear)
            .map(|g| g.is_wide())
            .unwrap_or(false);
        if is_wide {
            let old = std::mem::replace(&mut self.auto_cq.gear, "N1".to_owned());
            self.push_chat(
                "AUTO-CQ",
                format!("Session is 500 Hz Narrow: Auto-CQ gear {} -> N1", old.trim()),
                false,
                true,
            );
        }
    }

    pub fn new(config: ClientConfig, profile_name: Option<String>) -> Self {
        Self {
            profile_name,
            config,
            conn_state: ConnectionState::Disconnected,
            lifecycle_busy: false,
            link_status: None,
            waterfall: WaterfallStore::default(),
            chat: VecDeque::with_capacity(MAX_CHAT_HISTORY),
            chat_rx_utf8_buf: Vec::new(),
            transfers: Vec::new(),
            heard: BTreeMap::new(),
            qso_feed: VecDeque::with_capacity(MAX_QSO_FEED),
            qso_log: Vec::new(),
            talkgroup_feed: VecDeque::with_capacity(MAX_TALKGROUP_HISTORY),
            bulletins: Vec::new(),
            pending_qsy: None,
            pending_qsy_confirm: None,
            active_slot_hz: 1_500.0,
            audio_inputs: Vec::new(),
            audio_outputs: Vec::new(),
            serial_ports: Vec::new(),
            devices_probing: false,
            device_probe_error: None,
            last_notice: None,
            last_notice_seq: 0,
            winlink_connected: false,
            winlink_buffer_bytes: 0,
            auto_cq: AutoCqStatus::default(),
            update_state: UpdateState::Idle,
            update_restart_requested: false,
            gpu_adapter_info: None,
            gpu_is_software: false,
            conn_epoch: 1,
            coaching: CoachingMonitor::default(),
            bandplan_registry: ProfileRegistry::load_from_dir(&default_profiles_dir()),
            profile_sync_state: ProfileSyncState::Idle,
            ohfd_rx_log: VecDeque::with_capacity(200),
            ohfd_waterfall: OhfdWaterfallStore::default(),
            last_applied_tx_gain_band: None,
            pending_band_tx_gain: None,
            next_transfer_id: 1,
            next_chat_id: 1,
            stream1_queued_bytes: 0,
        }
    }

    /// Return the currently selected regional bandplan profile entry (falling back to `us-fcc`).
    pub fn active_bandplan(&self) -> &ProfileEntry {
        self.bandplan_registry
            .resolve_or_default(&self.config.bandplan_profile_id)
    }

    /// Record a verified-catalog sync result. On success, reloads the live registry from disk
    /// (keeping any custom profile saved while the sync ran) and, when the active profile was
    /// among those installed, returns it with the enforce flag so the caller can push it to the
    /// running daemon, which would otherwise keep enforcing the old revision until restart.
    pub fn apply_profile_sync_outcome(
        &mut self,
        outcome: Result<(Vec<String>, usize), String>,
    ) -> Option<(BandplanProfile, bool)> {
        match outcome {
            Ok((installed, unchanged)) => {
                self.bandplan_registry.reload();
                let active = self.active_bandplan().profile.clone();
                let push = installed.contains(&active.id);
                self.profile_sync_state = if installed.is_empty() {
                    ProfileSyncState::UpToDate {
                        checked_count: unchanged,
                    }
                } else {
                    ProfileSyncState::Updated {
                        installed,
                        unchanged,
                    }
                };
                self.set_last_notice(self.profile_sync_state.summary());
                push.then_some((active, self.config.enforce_bandplan))
            }
            Err(e) => {
                self.profile_sync_state = ProfileSyncState::Error(e.clone());
                self.set_last_notice(format!("Verified profile sync failed: {e}"));
                None
            }
        }
    }

    /// Return a suggested regional bandplan profile for the current callsign if it differs
    /// from the currently active profile.
    pub fn suggested_bandplan_for_callsign(&self) -> Option<&ProfileEntry> {
        let sug = self
            .bandplan_registry
            .suggest_for_callsign(&self.config.callsign)?;
        if sug.profile.id != self.active_bandplan().profile.id {
            Some(sug)
        } else {
            None
        }
    }

    /// Record an async daemon/controller notice and bump `last_notice_seq` so UI banners surface it.
    pub fn set_last_notice(&mut self, msg: impl Into<String>) {
        self.last_notice = Some(msg.into());
        self.last_notice_seq = self.last_notice_seq.wrapping_add(1);
    }

    pub fn push_chat(&mut self, from: impl Into<String>, text: impl Into<String>, is_local: bool, is_system: bool) -> u64 {
        self.push_chat_with_status(from, text, is_local, is_system, None)
    }

    pub fn push_chat_with_status(
        &mut self,
        from: impl Into<String>,
        text: impl Into<String>,
        is_local: bool,
        is_system: bool,
        tx_status: Option<ChatTxStatus>,
    ) -> u64 {
        if self.chat.len() >= MAX_CHAT_HISTORY {
            self.chat.pop_front();
        }
        let id = self.next_chat_id;
        self.next_chat_id += 1;
        self.chat.push_back(ChatMessage {
            id,
            utc: Utc::now(),
            from: from.into(),
            text: text.into(),
            is_local,
            is_system,
            tx_seq: None,
            tx_status,
            reply_callsign: None,
            reply_carrier_hz: None,
            rf_freq_hz: None,
        });
        id
    }

    pub fn chat_by_id(&self, id: u64) -> Option<&ChatMessage> {
        self.chat.iter().rev().find(|m| m.id == id)
    }

    /// A Stream #1 send failed (offline, rejected, RPC error): the daemon never queued its bytes.
    /// Take them back out of the local queued-bytes counter and shift every *later* message's
    /// offset down, otherwise they would wait for bytes that will never be acknowledged.
    ///
    /// "Later" is decided by chat id (ids only grow), not by the failed message's end offset: when
    /// two sends A and B both fail and C succeeds, A's rollback has already moved B's and C's
    /// offsets, so B's recorded offset is stale and comparing against it would skip C.
    pub fn rollback_stream1_send(&mut self, epoch: u64, chat_id: u64, len: u64) {
        if self.conn_epoch != epoch {
            return;
        }
        self.stream1_queued_bytes = self.stream1_queued_bytes.saturating_sub(len);
        for m in self.chat.iter_mut() {
            if m.id <= chat_id {
                continue;
            }
            if let Some(ChatTxStatus::Stream { epoch: e, end_offset: off, .. }) = m.tx_status.as_mut() {
                if *e == epoch {
                    *off = off.saturating_sub(len);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn set_stream1_queued_bytes_for_test(&mut self, v: u64) {
        self.stream1_queued_bytes = v;
    }

    pub fn stream1_queued_bytes(&self) -> u64 {
        self.stream1_queued_bytes
    }

    pub fn chat_mut_by_id(&mut self, id: u64) -> Option<&mut ChatMessage> {
        self.chat.iter_mut().rev().find(|m| m.id == id)
    }

    pub fn reconcile_dgram_status_for_msg(&mut self, id: u64) {
        let cur_epoch = self.conn_epoch;
        let ls = self.link_status.clone();
        let Some(m) = self.chat_mut_by_id(id) else {
            return;
        };
        if let Some(ChatTxStatus::Dgram { epoch, seq, .. }) = m.tx_status.clone() {
            if epoch != cur_epoch {
                return;
            }
            if let Some(ls_ref) = ls.as_ref() {
                if let Some(p) = ls_ref.tx_pending.iter().find(|p| p.seq == seq && p.kind.starts_with("DGRAM")) {
                    m.tx_status = Some(ChatTxStatus::Dgram {
                        epoch,
                        seq,
                        state: p.state.clone(),
                        reason: p.reason.clone(),
                        expires_in_sec: p.expires_in_sec,
                    });
                } else if let Some(h) = ls_ref.tx_history.iter().rev().find(|h| h.seq == seq && h.kind.starts_with("DGRAM")) {
                    if matches!(h.state.as_str(), "sent" | "expired" | "canceled" | "failed") {
                        m.tx_status = Some(ChatTxStatus::Terminal {
                            seq: Some(seq),
                            state: h.state.clone(),
                            reason: h.reason.clone(),
                        });
                    } else {
                        m.tx_status = Some(ChatTxStatus::Dgram {
                            epoch,
                            seq,
                            state: h.state.clone(),
                            reason: h.reason.clone(),
                            expires_in_sec: None,
                        });
                    }
                }
            }
        }
    }

    pub fn on_modem_disconnected(&mut self, reason: &str, clear_link_status: bool) {
        self.conn_epoch += 1;
        self.stream1_queued_bytes = 0;
        self.waterfall.state_flags = 0;
        self.pending_qsy = None;
        self.pending_qsy_confirm = None;
        for m in &mut self.chat {
            let next = match &m.tx_status {
                Some(ChatTxStatus::Submitting { .. }) => Some(ChatTxStatus::Terminal {
                    seq: m.tx_seq,
                    state: "canceled".into(),
                    reason: reason.to_owned(),
                }),
                Some(ChatTxStatus::Dgram { seq, .. }) => Some(ChatTxStatus::Terminal {
                    seq: Some(*seq),
                    state: "canceled".into(),
                    reason: reason.to_owned(),
                }),
                Some(ChatTxStatus::Stream { .. }) => Some(ChatTxStatus::Terminal {
                    seq: None,
                    state: "canceled".into(),
                    reason: reason.to_owned(),
                }),
                _ => None,
            };
            if let Some(term) = next {
                m.tx_status = Some(term);
            }
        }
        if clear_link_status {
            self.link_status = None;
        } else if let Some(ls) = &mut self.link_status {
            ls.tx_pending.clear();
            ls.pending_dgrams = 0;
            ls.tx_hold = false;
            ls.channel_busy = false;
            ls.tx_waiting_busy = false;
            ls.qsy_state = "idle".into();
            ls.qsy_qid = None;
            ls.qsy_target_hz = None;
            ls.qsy_old_hz = None;
            ls.qsy_remaining_sec = 0.0;
            ls.nav_remaining_sec = 0.0;
            ls.nav_source = None;
            ls.csma_backoff_sec = 0.0;
            ls.bandplan_advisory = None;
            ls.ohfd_tx_active = false;
        }
    }

    fn flush_chat_utf8(&mut self, peer: String) {
        let session_rf_hz = self.link_status.as_ref().and_then(|s| {
            s.dial_freq_hz
                .filter(|d| d.is_finite() && *d >= 100_000.0)
                .map(|d| d + s.session_carrier_hz as f64)
        });
        while !self.chat_rx_utf8_buf.is_empty() {
            match std::str::from_utf8(&self.chat_rx_utf8_buf) {
                Ok(valid) => {
                    let text = valid.to_owned();
                    self.chat_rx_utf8_buf.clear();
                    for line in text.split('\n') {
                        let clean = line.trim_end_matches('\r');
                        if !clean.is_empty() {
                            self.push_chat(peer.clone(), clean.to_owned(), false, false);
                            if let Some(last) = self.chat.back_mut() {
                                last.rf_freq_hz = session_rf_hz;
                            }
                        }
                    }
                    break;
                }
                Err(e) => {
                    let valid_up_to = e.valid_up_to();
                    if valid_up_to > 0 {
                        let valid = String::from_utf8_lossy(&self.chat_rx_utf8_buf[..valid_up_to]).into_owned();
                        self.chat_rx_utf8_buf.drain(..valid_up_to);
                        for line in valid.split('\n') {
                            let clean = line.trim_end_matches('\r');
                            if !clean.is_empty() {
                                self.push_chat(peer.clone(), clean.to_owned(), false, false);
                                if let Some(last) = self.chat.back_mut() {
                                    last.rf_freq_hz = session_rf_hz;
                                }
                            }
                        }
                    }
                    if e.error_len().is_none() {
                        // Incomplete multi-byte UTF-8 sequence split across HF stream chunks: wait!
                        break;
                    }
                    // Invalid byte: skip 1 byte to recover cleanly
                    self.chat_rx_utf8_buf.drain(..1);
                }
            }
        }
    }

    pub fn apply_event(&mut self, ev: ServerEvent) {
        match ev {
            ServerEvent::LinkStatus(st) => {
                // Update outgoing file transfer ack progress from Stream #2 counters
                if let Some(&acked) = st.stream_tx_acked.get("2") {
                    if let Some(tx) = self
                        .transfers
                        .iter_mut()
                        .rev()
                        .find(|t| t.dir == TransferDir::Outgoing && !t.done)
                    {
                        tx.bytes_done = acked.min(tx.size);
                        if tx.bytes_done >= tx.size && st.stream_tx_unacked.get("2").copied().unwrap_or(0) == 0 {
                            tx.done = true;
                        }
                    }
                }
                // Reconcile local Chat TX badges (DGRAM + reliable ARQ Stream #1) and latch terminal states.
                let cur_epoch = self.conn_epoch;
                let acked1 = st.stream_tx_acked.get("1").copied().unwrap_or(0);
                let unacked1 = st.stream_tx_unacked.get("1").copied().unwrap_or(0);
                let sess_live = matches!(st.state.as_str(), "CONNECTED" | "CONNECTING");
                if !sess_live {
                    self.stream1_queued_bytes = 0;
                } else if acked1 + unacked1 > self.stream1_queued_bytes {
                    self.stream1_queued_bytes = acked1 + unacked1;
                }
                let is_ptt = (self.waterfall.state_flags & state_flags::PTT) != 0;
                for m in &mut self.chat {
                    let next = match &m.tx_status {
                        Some(ChatTxStatus::Dgram { epoch, seq, .. }) if *epoch == cur_epoch => {
                            let s = *seq;
                            if let Some(p) = st.tx_pending.iter().find(|p| p.seq == s && p.kind.starts_with("DGRAM")) {
                                Some(ChatTxStatus::Dgram {
                                    epoch: cur_epoch,
                                    seq: s,
                                    state: p.state.clone(),
                                    reason: p.reason.clone(),
                                    expires_in_sec: p.expires_in_sec,
                                })
                            } else if let Some(h) = st.tx_history.iter().rev().find(|h| h.seq == s && h.kind.starts_with("DGRAM")) {
                                if matches!(h.state.as_str(), "sent" | "expired" | "canceled" | "failed") {
                                    Some(ChatTxStatus::Terminal {
                                        seq: Some(s),
                                        state: h.state.clone(),
                                        reason: h.reason.clone(),
                                    })
                                } else {
                                    Some(ChatTxStatus::Dgram {
                                        epoch: cur_epoch,
                                        seq: s,
                                        state: h.state.clone(),
                                        reason: h.reason.clone(),
                                        expires_in_sec: None,
                                    })
                                }
                            } else {
                                None
                            }
                        }
                        Some(ChatTxStatus::Stream { epoch, end_offset, .. }) if *epoch == cur_epoch => {
                            let end = *end_offset;
                            if acked1 >= end {
                                Some(ChatTxStatus::Terminal {
                                    seq: None,
                                    state: "sent".into(),
                                    reason: "ACKed by peer".into(),
                                })
                            } else if !sess_live {
                                Some(ChatTxStatus::Terminal {
                                    seq: None,
                                    state: "canceled".into(),
                                    reason: "session ended before ACK".into(),
                                })
                            } else {
                                let (st_s, rsn) = if st.tx_hold {
                                    ("waiting".into(), "TX Hold".into())
                                } else if st.channel_busy && !st.ignore_busy {
                                    ("waiting".into(), "channel busy".into())
                                } else if is_ptt {
                                    ("sending".into(), String::new())
                                } else {
                                    ("queued".into(), String::new())
                                };
                                Some(ChatTxStatus::Stream {
                                    epoch: cur_epoch,
                                    end_offset: end,
                                    state: st_s,
                                    reason: rsn,
                                })
                            }
                        }
                        _ => None,
                    };
                    if let Some(updated) = next {
                        m.tx_status = Some(updated);
                    }
                }
                if let Some(summary) = self.coaching.on_link_status(&st, Instant::now()) {
                    self.push_chat("SYSTEM", summary.one_line_summary(), false, true);
                }
                let prev_cat_live = self.link_status.as_ref().and_then(|p| p.cat_live);
                if st.cat_live == Some(false) && prev_cat_live != Some(false) {
                    let msg = "CAT offline — the radio control connection (CAT/TCI) is not answering. Check the daemon log and connection settings.";
                    self.set_last_notice(msg);
                    if prev_cat_live == Some(true) {
                        self.push_chat("CAT", msg, false, true);
                    }
                } else if st.cat_live == Some(true) && prev_cat_live == Some(false) {
                    self.set_last_notice("CAT reconnected.");
                    self.push_chat("CAT", "CAT reconnected.", false, true);
                }
                if let Some(freq_hz) = st.dial_freq_hz {
                    let band = crate::adif::freq_to_band(freq_hz);
                    if let Some(norm) = ClientConfig::normalize_tx_gain_band(band) {
                        if self.last_applied_tx_gain_band.as_deref() != Some(norm.as_str()) {
                            self.last_applied_tx_gain_band = Some(norm.clone());
                            if let Some(saved_gain) = self.config.saved_tx_gain_for_band(&norm) {
                                self.config.tx_gain = saved_gain;
                                let diff = st
                                    .tx_gain
                                    .map(|cur| (cur - saved_gain).abs() > 0.004)
                                    .unwrap_or(true);
                                if diff {
                                    self.pending_band_tx_gain = Some((norm, saved_gain));
                                }
                            }
                        }
                    }
                }
                self.link_status = Some(*st);
                self.narrow_auto_cq_gear_if_needed();
            }
            ServerEvent::State { state, peer } => {
                let p = peer.clone().unwrap_or_else(|| "none".into());
                self.push_chat("SYSTEM", format!("Link state -> {state} (peer: {p})"), false, true);
                if state != "CONNECTED" && state != "CONNECTING" {
                    self.stream1_queued_bytes = 0;
                    self.pending_qsy = None;
                    self.pending_qsy_confirm = None;
                    for m in &mut self.chat {
                        if matches!(m.tx_status, Some(ChatTxStatus::Stream { .. })) {
                            m.tx_status = Some(ChatTxStatus::Terminal {
                                seq: None,
                                state: "canceled".into(),
                                reason: "session ended before ACK".into(),
                            });
                        }
                    }
                } else if state == "CONNECTING" {
                    self.stream1_queued_bytes = 0;
                }
                if self.auto_cq.active && state != "IDLE" {
                    let reason = format!("Link active: {state} ({p})");
                    self.auto_cq.stop(reason.clone());
                    self.push_chat("AUTO-CQ", format!("Stopped automatically ({reason})"), false, true);
                    self.set_last_notice(format!("Auto-CQ stopped: {reason}"));
                }
                if let Some(st) = &mut self.link_status {
                    st.state = state;
                    st.peer = peer;
                }
            }
            ServerEvent::StreamData {
                stream_id,
                data_b64,
                ..
            } => {
                if stream_id == StreamId::Chat as u8 {
                    if let Ok(bytes) = B64.decode(data_b64.as_bytes()) {
                        let peer = self
                            .link_status
                            .as_ref()
                            .and_then(|s| s.peer.clone())
                            .unwrap_or_else(|| "PEER".into());
                        self.chat_rx_utf8_buf.extend_from_slice(&bytes);
                        self.flush_chat_utf8(peer);
                    }
                }
            }
            ServerEvent::DgramRx {
                src,
                dst,
                addressed_to_us,
                stream_id,
                gear,
                snr_db,
                evm_db,
                carrier_hz,
                rf_freq_hz,
                data_b64,
                ..
            } => {
                let text = B64
                    .decode(data_b64.as_bytes())
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .unwrap_or_default();
                let extracted_grid = if stream_id == StreamId::Qso as u8 || stream_id == StreamId::RawCq as u8 {
                    extract_maidenhead_grid(&text).unwrap_or_default()
                } else {
                    String::new()
                };
                self.upsert_heard(
                    &src,
                    snr_db.unwrap_or(0.0),
                    evm_db.unwrap_or(0.0),
                    carrier_hz.unwrap_or(1500.0),
                    rf_freq_hz,
                    &gear,
                    &extracted_grid,
                    &[],
                    "DGRAM",
                );
                // Bulletin blocks and relay envelopes are binary CBOR surfaced through BULLETIN_RX /
                // TALKGROUP_RX; `#TALKGROUP` chat is shown in the Roundtable feed (TALKGROUP_RX), so
                // none of these belong in the main chat or the Rapid QSO feed.
                let eff_carrier = carrier_hz.unwrap_or(1500.0);
                let eff_rf_hz = rf_freq_hz
                    .filter(|f| f.is_finite() && *f >= 100_000.0)
                    .or_else(|| {
                        self.link_status.as_ref().and_then(|s| {
                            s.dial_freq_hz
                                .filter(|d| d.is_finite() && *d >= 100_000.0)
                                .map(|d| d + eff_carrier as f64)
                        })
                    });
                let shared_channel_only = stream_id == StreamId::Bulletin as u8
                    || stream_id == StreamId::Relay as u8;
                let talkgroup_chat = stream_id == StreamId::Chat as u8 && dst.starts_with('#');
                if !shared_channel_only
                    && !talkgroup_chat
                    && (stream_id == StreamId::RawCq as u8 || stream_id == StreamId::Chat as u8)
                {
                    self.push_chat(
                        format!("{src} -> {dst} ({gear})"),
                        text.clone(),
                        false,
                        false,
                    );
                    if let Some(last) = self.chat.back_mut() {
                        last.rf_freq_hz = eff_rf_hz;
                        if !src.trim().is_empty() {
                            last.reply_callsign = Some(src.clone());
                            last.reply_carrier_hz = carrier_hz;
                        }
                    }
                }
                if self.auto_cq.active && self.auto_cq.stop_on_reply && addressed_to_us {
                    let reason = format!("Reply received from {src}");
                    self.auto_cq.stop(reason.clone());
                    self.push_chat("AUTO-CQ", format!("Stopped automatically ({reason})"), false, true);
                    self.set_last_notice(format!("Auto-CQ stopped: {reason}"));
                }
                if !shared_channel_only && !talkgroup_chat {
                    if self.qso_feed.len() >= MAX_QSO_FEED {
                        self.qso_feed.pop_front();
                    }
                    self.qso_feed.push_back(QsoFeedItem {
                        utc: Utc::now(),
                        src,
                        dst,
                        carrier_hz: eff_carrier,
                        rf_freq_hz: eff_rf_hz,
                        gear,
                        snr_db,
                        text,
                        addressed_to_us,
                    });
                }
            }
            ServerEvent::BeaconRx {
                src,
                grid,
                pwr_dbm,
                caps_names,
                gear,
                snr_db,
                evm_db,
                carrier_hz,
                rf_freq_hz,
                ..
            } => {
                self.upsert_heard(
                    &src,
                    snr_db.unwrap_or(0.0),
                    evm_db.unwrap_or(0.0),
                    carrier_hz.unwrap_or(1500.0),
                    rf_freq_hz,
                    &gear,
                    &grid,
                    &caps_names,
                    "BEACON",
                );
                if self.qso_feed.len() >= MAX_QSO_FEED {
                    self.qso_feed.pop_front();
                }
                let bw_lbl = if gear.eq_ignore_ascii_case("G0") {
                    "500 Hz"
                } else {
                    "Wide"
                };
                let grid_s = if grid.is_empty() {
                    String::new()
                } else {
                    format!(" {grid}")
                };
                let caps_s = if caps_names.is_empty() {
                    String::new()
                } else {
                    format!(" · caps: {}", caps_names.join(","))
                };
                let bcn_carrier = carrier_hz.unwrap_or(1500.0);
                let bcn_rf_hz = rf_freq_hz
                    .filter(|f| f.is_finite() && *f >= 100_000.0)
                    .or_else(|| {
                        self.link_status.as_ref().and_then(|s| {
                            s.dial_freq_hz
                                .filter(|d| d.is_finite() && *d >= 100_000.0)
                                .map(|d| d + bcn_carrier as f64)
                        })
                    });
                self.qso_feed.push_back(QsoFeedItem {
                    utc: Utc::now(),
                    src,
                    dst: "BEACON".into(),
                    carrier_hz: bcn_carrier,
                    rf_freq_hz: bcn_rf_hz,
                    gear,
                    snr_db,
                    text: format!(
                        "Beacon ({bw_lbl}){grid_s} {} dBm{caps_s}",
                        pwr_dbm.unwrap_or(0),
                    ),
                    addressed_to_us: false,
                });
            }
            ServerEvent::FileRx {
                phase,
                name,
                size,
                sha256,
                bytes_rx,
                path,
                sha_ok,
                peer,
                error,
                ..
            } => {
                let fname = name.unwrap_or_else(|| "incoming.bin".into());
                let pstr = peer.unwrap_or_else(|| "PEER".into());
                if phase == "start" {
                    // Defense-in-depth if a prior incoming transfer was replaced without an
                    // explicit abort event (e.g. older daemon after a lost peer TX-abort frame).
                    for prev in self
                        .transfers
                        .iter_mut()
                        .filter(|t| t.dir == TransferDir::Incoming && !t.done)
                    {
                        prev.done = true;
                        prev.sha_ok = None;
                        prev.error = Some("Replaced by new transfer".into());
                    }
                    let id = self.next_transfer_id;
                    self.next_transfer_id += 1;
                    self.transfers.push(FileTransferItem {
                        id,
                        dir: TransferDir::Incoming,
                        name: fname.clone(),
                        peer: pstr.clone(),
                        size: size.unwrap_or(0),
                        bytes_done: 0,
                        sha256: sha256.unwrap_or_default(),
                        sha_ok: None,
                        path: None,
                        done: false,
                        error: None,
                    });
                    self.push_chat(
                        "FILE",
                        format!("Incoming file '{fname}' ({} B) from {pstr}", size.unwrap_or(0)),
                        false,
                        true,
                    );
                } else if let Some(item) = self
                    .transfers
                    .iter_mut()
                    .rev()
                    .find(|t| t.dir == TransferDir::Incoming && !t.done)
                {
                    if let Some(b) = bytes_rx {
                        item.bytes_done = b;
                    }
                    if phase == "complete" {
                        item.bytes_done = item.size;
                        item.done = true;
                        item.sha_ok = sha_ok;
                        item.path = path.clone();
                        let tag = if sha_ok.unwrap_or(false) { "SHA-256 PASS" } else { "SHA-256 FAIL" };
                        self.push_chat(
                            "FILE",
                            format!("Received '{fname}' ({tag}) -> {}", path.unwrap_or_default()),
                            false,
                            true,
                        );
                    } else if phase == "error" {
                        item.done = true;
                        item.sha_ok = None;
                        item.error = error.clone();
                        self.push_chat(
                            "FILE",
                            format!("File RX error: {}", error.unwrap_or_default()),
                            false,
                            true,
                        );
                    } else if phase == "aborted" {
                        item.done = true;
                        item.sha_ok = None;
                        let reason = error.unwrap_or_else(|| "Aborted".into());
                        item.error = Some(reason.clone());
                        self.push_chat(
                            "FILE",
                            format!("Aborted incoming file '{fname}' ({reason})"),
                            false,
                            true,
                        );
                    }
                }
            }
            ServerEvent::WinlinkStatus {
                client_connected,
                buffer_bytes,
                ..
            } => {
                self.winlink_connected = client_connected;
                self.winlink_buffer_bytes = buffer_bytes;
            }
            ServerEvent::DaemonAlert { level, message, .. } => {
                self.set_last_notice(format!("[{level}] {message}"));
                self.push_chat("ALERT", message, false, true);
            }
            ServerEvent::StreamResumeReq { stream_id, rx_offset } => {
                self.push_chat(
                    "SYSTEM",
                    format!("Peer requested STREAM_RESUME on stream #{stream_id} at offset {rx_offset} B"),
                    false,
                    true,
                );
            }
            ServerEvent::StreamAbort {
                stream_id,
                side,
                by,
            } => {
                if stream_id == StreamId::File as u8 {
                    let target_dir = if side.eq_ignore_ascii_case("rx") {
                        TransferDir::Incoming
                    } else {
                        TransferDir::Outgoing
                    };
                    let reason = if by.eq_ignore_ascii_case("peer") {
                        "Aborted by peer"
                    } else {
                        "Aborted by operator"
                    };
                    // The daemon drops the whole Stream #2 queue in that direction, so every
                    // unfinished card is aborted, not just one. (An incoming abort normally
                    // arrives first as `FILE_RX phase="aborted"`, leaving nothing to mark here.)
                    let mut names = Vec::new();
                    for item in self
                        .transfers
                        .iter_mut()
                        .filter(|t| t.dir == target_dir && !t.done)
                    {
                        item.done = true;
                        item.sha_ok = None;
                        item.error = Some(reason.to_owned());
                        names.push(item.name.clone());
                    }
                    let dir_lbl = if target_dir == TransferDir::Outgoing {
                        "outgoing"
                    } else {
                        "incoming"
                    };
                    for name in names {
                        self.push_chat(
                            "FILE",
                            format!("Aborted {dir_lbl} file '{name}' ({reason})"),
                            target_dir == TransferDir::Outgoing,
                            true,
                        );
                    }
                }
            }
            ServerEvent::DgramAck { src, seq, snr_db, .. } => {
                self.push_chat(
                    "ACK",
                    format!("1-shot ACK from {src} (seq={seq}, SNR={:.1} dB)", snr_db.unwrap_or(0.0)),
                    false,
                    true,
                );
            }
            ServerEvent::SpotRx(_) => {}
            ServerEvent::TalkgroupRx {
                group,
                orig,
                via,
                hop,
                seq,
                gear,
                snr_db,
                carrier_hz,
                rf_freq_hz,
                text,
            } => {
                if self.talkgroup_feed.len() >= MAX_TALKGROUP_HISTORY {
                    self.talkgroup_feed.pop_front();
                }
                self.talkgroup_feed.push_back(TalkgroupMessage {
                    ts: Utc::now(),
                    group: group.clone(),
                    orig: orig.clone(),
                    via: via.clone(),
                    hop,
                    seq,
                    gear: gear.clone(),
                    snr_db,
                    outgoing: false,
                    text: text.clone(),
                });
                let heard_call = via.as_deref().unwrap_or(&orig);
                self.upsert_heard(
                    heard_call,
                    snr_db.unwrap_or(0.0),
                    0.0,
                    carrier_hz.unwrap_or(1_500.0),
                    rf_freq_hz,
                    &gear,
                    "",
                    &[],
                    if hop > 0 { "RELAY" } else { "GROUP" },
                );
            }
            ServerEvent::BulletinRx {
                phase,
                bid,
                orig,
                dst,
                title,
                total_blocks,
                received_blocks,
                missing_blocks,
                want_header,
                total_bytes,
                sha256_hex,
                sha_ok,
                data_b64,
                requester,
                snr_db,
                error,
            } => {
                self.apply_bulletin_event(
                    phase,
                    bid,
                    orig,
                    dst,
                    title,
                    total_blocks,
                    received_blocks,
                    missing_blocks,
                    want_header,
                    total_bytes,
                    sha256_hex,
                    sha_ok,
                    data_b64,
                    requester,
                    snr_db,
                    error,
                );
            }
            ServerEvent::QsyState {
                phase,
                qid,
                peer,
                from_hz,
                to_hz,
                from_band,
                to_band,
                is_cross_band,
                narrow,
                fallback_sec,
                requires_confirm,
                advisory,
                reason,
            } => {
                let mode_tag = if narrow { "500 Hz Narrow" } else { "Wide" };
                let msg = match phase.as_str() {
                    "incoming_request" => {
                        if requires_confirm {
                            self.pending_qsy = Some(PendingQsyPrompt {
                                qid,
                                peer: peer.clone(),
                                from_hz,
                                to_hz,
                                from_band: from_band.clone(),
                                to_band: to_band.clone(),
                                is_cross_band,
                                narrow,
                                fallback_sec,
                                advisory: advisory.clone(),
                                reason: reason.clone(),
                            });
                        }
                        let xb = if is_cross_band { " [CROSS-BAND]" } else { "" };
                        format!(
                            "Incoming QSY from {peer}: {:.4} -> {:.4} MHz ({mode_tag}){xb} — accept or decline.",
                            from_hz / 1e6,
                            to_hz / 1e6
                        )
                    }
                    "proposed" => format!(
                        "Proposed QSY to {peer}: {:.4} -> {:.4} MHz ({mode_tag}, fallback {fallback_sec}s)",
                        from_hz / 1e6,
                        to_hz / 1e6
                    ),
                    "accepted" => {
                        self.pending_qsy = None;
                        format!(
                            "Accepted QSY with {peer}: tuning {:.4} -> {:.4} MHz...",
                            from_hz / 1e6,
                            to_hz / 1e6
                        )
                    }
                    "probing" => {
                        self.pending_qsy = None;
                        format!(
                            "Probing {peer} on {:.4} MHz (rollback to {:.4} MHz in {fallback_sec}s if no reply)...",
                            to_hz / 1e6,
                            from_hz / 1e6
                        )
                    }
                    "committed" => {
                        self.pending_qsy = None;
                        format!(
                            "Coordinated QSY committed with {peer} on {:.4} MHz!",
                            to_hz / 1e6
                        )
                    }
                    "rolled_back" => {
                        self.pending_qsy = None;
                        format!(
                            "Coordinated QSY rolled back to {:.4} MHz ({}).",
                            from_hz / 1e6,
                            reason.as_deref().unwrap_or("fallback")
                        )
                    }
                    "rejected" => {
                        self.pending_qsy = None;
                        format!(
                            "Coordinated QSY to {:.4} MHz rejected ({}).",
                            to_hz / 1e6,
                            reason.as_deref().unwrap_or("declined")
                        )
                    }
                    "cancelled" => {
                        self.pending_qsy = None;
                        format!("Coordinated QSY to {:.4} MHz cancelled.", to_hz / 1e6)
                    }
                    _ => {
                        self.pending_qsy = None;
                        format!(
                            "Coordinated QSY failed ({}).",
                            reason.as_deref().unwrap_or("error")
                        )
                    }
                };
                self.set_last_notice(msg.clone());
                self.push_chat("QSY", msg, false, true);
            }
            ServerEvent::OhfdRx {
                ts_utc,
                tier,
                full_callsign,
                grid,
                power_dbm,
                seq,
                schema,
                payload,
                carrier_hz,
                rf_freq_hz,
                snr_2500_db,
                drift_hz_per_min,
                decoder_stage,
                raw_hex,
                ..
            } => {
                let rec = OhfdRxRecord {
                    ts_utc,
                    tier,
                    full_callsign,
                    grid,
                    power_dbm,
                    seq,
                    schema,
                    payload,
                    carrier_hz,
                    rf_freq_hz,
                    snr_2500_db,
                    drift_hz_per_min,
                    decoder_stage,
                    raw_hex,
                };
                let bw = match rec.tier.as_str() {
                    "OHFD30" => 50.0,
                    "OHFD60" => 25.0,
                    _ => 12.5,
                };
                self.ohfd_waterfall.push_tag(
                    rec.carrier_hz,
                    bw,
                    format!("{} {} {:+.0}dB", rec.tier, rec.full_callsign, rec.snr_2500_db),
                );
                let summary = format!("OHFD RX: {}", rec.short_summary());
                if self.ohfd_rx_log.len() >= 200 {
                    self.ohfd_rx_log.pop_front();
                }
                self.ohfd_rx_log.push_back(rec);
                self.set_last_notice(summary);
            }
            ServerEvent::OhfdWaterfallRow {
                center_hz,
                span_hz,
                row_sec,
                bins_u8,
            } => {
                self.ohfd_waterfall
                    .push_row(center_hz, span_hz, row_sec, &bins_u8);
            }
        }
    }

    /// Destination group of a known bulletin from `orig` (for default fill-request targets).
    pub fn bulletin_dst(&self, orig: &str, bid: u16) -> Option<String> {
        let o = orig.trim().to_ascii_uppercase();
        self.bulletins
            .iter()
            .rev()
            .find(|b| b.bid == bid && b.orig == o && !b.dst.trim().is_empty())
            .map(|b| b.dst.clone())
    }

    /// Originator of the bulletin with `bid`, if exactly one known bulletin has that bid.
    pub fn bulletin_unique_orig(&self, bid: u16) -> Option<String> {
        let mut origs: Vec<&str> = self
            .bulletins
            .iter()
            .filter(|b| b.bid == bid)
            .map(|b| b.orig.as_str())
            .collect();
        origs.sort_unstable();
        origs.dedup();
        match origs.as_slice() {
            [one] => Some((*one).to_owned()),
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_bulletin_event(
        &mut self,
        phase: String,
        bid: u16,
        orig: String,
        dst: String,
        title: String,
        total_blocks: u16,
        received_blocks: u16,
        missing_blocks: Vec<u16>,
        want_header: bool,
        total_bytes: u32,
        sha256_hex: Option<String>,
        sha_ok: Option<bool>,
        data_b64: Option<String>,
        requester: Option<String>,
        snr_db: Option<f32>,
        error: Option<String>,
    ) {
        let orig_up = orig.trim().to_ascii_uppercase();
        if phase == "fill_req" {
            let req_call = requester.clone().unwrap_or_else(|| "UNKNOWN".into());
            if let Some(item) = self
                .bulletins
                .iter_mut()
                .find(|b| b.bid == bid && (orig_up.is_empty() || b.orig == orig_up))
            {
                if !item.pending_fill_requesters.contains(&req_call) {
                    item.pending_fill_requesters.push(req_call.clone());
                }
                for m in &missing_blocks {
                    if !item.pending_fill_blocks.contains(m) {
                        item.pending_fill_blocks.push(*m);
                    }
                }
                item.pending_fill_blocks.sort_unstable();
                item.want_header |= want_header;
                item.updated_at = Utc::now();
            }
            self.set_last_notice(format!(
                "Bulletin fill request from {req_call} for bid={bid} ({} missing blk{})",
                missing_blocks.len(),
                if want_header { " + hdr" } else { "" }
            ));
            return;
        }

        let is_outgoing = phase == "tx_started";
        let mut saved_path: Option<String> = None;
        let mut preview_text: Option<String> = None;
        if phase == "complete" {
            if let Some(ref b64) = data_b64 {
                if let Ok(bytes) = B64.decode(b64) {
                    if let Ok(s) = std::str::from_utf8(&bytes) {
                        let snippet: String = s.chars().take(400).collect();
                        preview_text = Some(snippet);
                    }
                    if sha_ok != Some(false) {
                        let safe_orig: String = orig_up
                            .chars()
                            .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
                            .collect();
                        let safe_title: String = if title.trim().is_empty() {
                            "bulletin.bin".into()
                        } else {
                            title
                                .trim()
                                .chars()
                                .map(|c| {
                                    if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                                        c
                                    } else {
                                        '_'
                                    }
                                })
                                .take(48)
                                .collect()
                        };
                        let dir = PathBuf::from(&self.config.rx_dir).join("bulletins");
                        if fs::create_dir_all(&dir).is_ok() {
                            let fname = format!("{safe_orig}_{bid}_{safe_title}");
                            let path = dir.join(fname);
                            if fs::write(&path, &bytes).is_ok() {
                                saved_path = Some(path.to_string_lossy().into_owned());
                            }
                        }
                    }
                }
            }
            let tag = match sha_ok {
                Some(true) => "SHA OK",
                Some(false) => "SHA MISMATCH",
                None => "DONE",
            };
            self.set_last_notice(format!(
                "Bulletin '{title}' from {orig_up} complete ({tag}, {total_bytes} B)"
            ));
        } else if phase == "error" {
            self.set_last_notice(format!(
                "Bulletin bid={bid} error: {}",
                error.as_deref().unwrap_or("unknown")
            ));
        }

        if let Some(item) = self
            .bulletins
            .iter_mut()
            .find(|b| b.bid == bid && b.orig == orig_up)
        {
            item.phase = phase;
            if !dst.is_empty() {
                item.dst = dst;
            }
            if !title.is_empty() {
                item.title = title;
            }
            if total_blocks > 0 {
                item.total_blocks = total_blocks;
            }
            item.received_blocks = received_blocks;
            item.missing_blocks = missing_blocks;
            item.want_header = want_header;
            if total_bytes > 0 {
                item.total_bytes = total_bytes;
            }
            if sha256_hex.is_some() {
                item.sha256_hex = sha256_hex;
            }
            if sha_ok.is_some() {
                item.sha_ok = sha_ok;
            }
            if saved_path.is_some() {
                item.saved_path = saved_path;
            }
            if preview_text.is_some() {
                item.preview_text = preview_text;
            }
            if snr_db.is_some() {
                item.snr_db = snr_db;
            }
            item.error = error;
            item.updated_at = Utc::now();
        } else {
            if self.bulletins.len() >= MAX_BULLETIN_ITEMS {
                self.bulletins.remove(0);
            }
            self.bulletins.push(BulletinItem {
                bid,
                orig: orig_up,
                dst,
                title,
                outgoing: is_outgoing,
                phase,
                total_blocks,
                received_blocks,
                missing_blocks,
                want_header,
                total_bytes,
                sha256_hex,
                sha_ok,
                saved_path,
                preview_text,
                pending_fill_requesters: Vec::new(),
                pending_fill_blocks: Vec::new(),
                snr_db,
                error,
                updated_at: Utc::now(),
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_heard(
        &mut self,
        call: &str,
        snr_db: f32,
        evm_db: f32,
        carrier_hz: f32,
        rf_freq_hz: Option<f64>,
        gear: &str,
        grid: &str,
        caps: &[String],
        kind: &str,
    ) {
        let key = call.trim().to_ascii_uppercase();
        if key.is_empty() {
            return;
        }
        let entry = self.heard.entry(key.clone()).or_insert_with(|| HeardEntry {
            callsign: key,
            last_seen: Utc::now(),
            snr_db,
            evm_db,
            carrier_hz,
            rf_freq_hz,
            gear: gear.to_owned(),
            grid: grid.to_owned(),
            caps: caps.to_vec(),
            last_kind: kind.to_owned(),
            rx_count: 0,
        });
        entry.last_seen = Utc::now();
        entry.snr_db = snr_db;
        entry.evm_db = evm_db;
        entry.carrier_hz = carrier_hz;
        if rf_freq_hz.is_some() {
            entry.rf_freq_hz = rf_freq_hz;
        }
        if !gear.is_empty() {
            entry.gear = gear.to_owned();
        }
        if !grid.is_empty()
            && (entry.grid.is_empty()
                || grid.len() >= entry.grid.len()
                || !entry
                    .grid
                    .to_ascii_uppercase()
                    .starts_with(&grid.to_ascii_uppercase()))
        {
            entry.grid = grid.to_owned();
        }
        if !caps.is_empty() {
            entry.caps = caps.to_vec();
        }
        entry.last_kind = kind.to_owned();
        entry.rx_count += 1;
    }

    pub fn apply_telemetry(&mut self, frame: TelemetryFrame) {
        match frame {
            TelemetryFrame::FftRow(row) => {
                let alpha = self.config.spectrum_avg;
                self.waterfall.push_fft_row(&row, alpha);
            }
            TelemetryFrame::AudioMeter(m) => {
                self.waterfall.push_audio_meter(&m);
            }
            TelemetryFrame::Constellation(c) => {
                self.waterfall.push_constellation(c);
            }
            TelemetryFrame::WaterfallTag(t) => {
                self.waterfall.push_tag(t);
            }
            TelemetryFrame::ClientHello(_) => {}
        }
    }
}

/// Refuse files over `MAX_FILE_SIZE_BYTES`: receivers reject a header declaring more, so sending one would
/// only stall the transfer.
pub fn check_file_size_limit(size: u64) -> Result<(), std::io::Error> {
    if size > ohf_proto::MAX_FILE_SIZE_BYTES as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "file is {size} bytes, over the {} MiB file transfer limit",
                ohf_proto::MAX_FILE_SIZE_BYTES / (1024 * 1024)
            ),
        ));
    }
    Ok(())
}

/// Wire-compatible Profile 1 file stream payload packer (`[4B len][CBOR {name,size,sha256}][raw]`).
pub fn pack_file_bytes_payload(name: &str, raw: &[u8]) -> Result<(Vec<u8>, String, u64), std::io::Error> {
    check_file_size_limit(raw.len() as u64)?;
    #[derive(Serialize)]
    struct FileMeta<'a> {
        name: &'a str,
        size: u64,
        sha256: &'a str,
    }
    let mut hasher = Sha256::new();
    hasher.update(raw);
    let digest = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let meta = FileMeta {
        name,
        size: raw.len() as u64,
        sha256: &digest,
    };
    let mut cbor_buf = Vec::new();
    ciborium::into_writer(&meta, &mut cbor_buf)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    let mut out = Vec::with_capacity(4 + cbor_buf.len() + raw.len());
    out.extend_from_slice(&(cbor_buf.len() as u32).to_be_bytes());
    out.extend_from_slice(&cbor_buf);
    out.extend_from_slice(raw);
    Ok((out, digest, raw.len() as u64))
}

pub fn pack_file_stream_payload(path: &Path) -> Result<(Vec<u8>, String, String, u64), std::io::Error> {
    check_file_size_limit(fs::metadata(path)?.len())?;
    let raw = fs::read(path)?;
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file.bin".into());
    let (out, digest, size) = pack_file_bytes_payload(&name, &raw)?;
    Ok((out, name, digest, size))
}

/// RAII guard resetting an `AtomicBool` to `false` on drop (even across panics).
struct AtomicBoolResetGuard<'a>(&'a AtomicBool);

impl Drop for AtomicBoolResetGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// RAII guard maintaining `lifecycle_busy` on both `AppController` and `AppState`.
struct LifecycleBusyGuard<'a> {
    ctrl: &'a AppController,
}

impl Drop for LifecycleBusyGuard<'_> {
    fn drop(&mut self) {
        self.ctrl.lifecycle_busy.store(false, Ordering::SeqCst);
        if let Ok(mut st) = self.ctrl.state.lock() {
            st.lifecycle_busy = false;
        }
        (self.ctrl.wake_ui)();
    }
}

/// Thread-safe application controller usable identically from `ohf-gui` (`egui`) and `ohf-tui` (`ratatui`).
pub struct AppController {
    pub state: Arc<Mutex<AppState>>,
    pub daemon_logs: Arc<Mutex<VecDeque<String>>>,
    /// Serializes `start_or_connect` and `stop_or_disconnect` so concurrent calls can never race
    /// or spawn competing `ohf-modemd` instances.
    lifecycle_mu: Mutex<()>,
    lifecycle_starting: AtomicBool,
    lifecycle_busy: AtomicBool,
    supervisor: Mutex<Option<SupervisedDaemon>>,
    conn: Mutex<Option<Arc<OhfConnection>>>,
    auto_cq_gen: Arc<AtomicU64>,
    wake_ui: Arc<dyn Fn() + Send + Sync>,
    /// Whether an applied update restarts this program automatically (true for `ohf-gui`).
    /// Terminal frontends turn it off: a detached helper can't hand the user's terminal back.
    update_relaunch: AtomicBool,
}

impl AppController {
    pub fn new(config: ClientConfig, wake_ui: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self::with_profile(config, None, wake_ui)
    }

    pub fn with_profile(
        config: ClientConfig,
        profile_name: Option<String>,
        wake_ui: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(AppState::new(config, profile_name))),
            daemon_logs: Arc::new(Mutex::new(VecDeque::with_capacity(400))),
            lifecycle_mu: Mutex::new(()),
            lifecycle_starting: AtomicBool::new(false),
            lifecycle_busy: AtomicBool::new(false),
            supervisor: Mutex::new(None),
            conn: Mutex::new(None),
            auto_cq_gen: Arc::new(AtomicU64::new(0)),
            update_relaunch: AtomicBool::new(true),
            wake_ui,
        }
    }

    /// True while a daemon start/connect or stop/disconnect transition is actively in progress.
    pub fn is_lifecycle_busy(&self) -> bool {
        self.lifecycle_busy.load(Ordering::SeqCst)
    }

    fn enter_lifecycle_busy(&self) -> LifecycleBusyGuard<'_> {
        self.lifecycle_busy.store(true, Ordering::SeqCst);
        if let Ok(mut st) = self.state.lock() {
            st.lifecycle_busy = true;
        }
        (self.wake_ui)();
        LifecycleBusyGuard { ctrl: self }
    }

    pub fn start_or_connect(&self) {
        self.start_or_connect_with_spawner(|cfg, logs, wake| {
            let sup = SupervisedDaemon::spawn(&cfg, logs, wake)?;
            let api_p = sup.ready.api_port;
            let tel_p = sup.ready.telemetry_port;
            Ok((Some(sup), "127.0.0.1".to_owned(), api_p, tel_p))
        });
    }

    fn start_or_connect_with_spawner<F>(&self, spawn_fn: F)
    where
        F: FnOnce(
            ClientConfig,
            Arc<Mutex<VecDeque<String>>>,
            Arc<dyn Fn() + Send + Sync>,
        ) -> Result<(Option<SupervisedDaemon>, String, u16, u16), crate::supervisor::SupervisorError>,
    {
        // Coalesce concurrent start/connect requests so double-clicks or auto-start + button
        // clicks can never queue a second redundant restart or spawn two daemons.
        if self
            .lifecycle_starting
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let _start_guard = AtomicBoolResetGuard(&self.lifecycle_starting);
        let _lifecycle_lock = self.lifecycle_mu.lock().unwrap_or_else(|e| e.into_inner());
        let _busy_guard = self.enter_lifecycle_busy();

        self.stop_or_disconnect_locked();
        let cfg = {
            let mut st = self.state.lock().unwrap();
            st.conn_state = ConnectionState::Connecting;
            st.last_notice = None;
            st.config.clone()
        };
        (self.wake_ui)();

        let (host, api_port, tel_port, managed) = match cfg.daemon_mode {
            DaemonMode::ManagedLocal => {
                let cfg = self.migrate_legacy_audio_before_launch(cfg.clone());
                match spawn_fn(
                    cfg,
                    Arc::clone(&self.daemon_logs),
                    Arc::clone(&self.wake_ui),
                ) {
                    Ok((sup_opt, host, api_p, tel_p)) => {
                        *self.supervisor.lock().unwrap() = sup_opt;
                        (host, api_p, tel_p, true)
                    }
                    Err(e) => {
                        let mut st = self.state.lock().unwrap();
                        st.conn_state = ConnectionState::Error(e.to_string());
                        st.set_last_notice(e.to_string());
                        (self.wake_ui)();
                        return;
                    }
                }
            }
            DaemonMode::Remote => (
                cfg.remote_host.clone(),
                cfg.remote_api_port,
                cfg.remote_telemetry_port,
                false,
            ),
        };

        let st_ev = Arc::clone(&self.state);
        let conn_slot: Arc<Mutex<Option<Arc<OhfConnection>>>> = Arc::new(Mutex::new(None));
        let conn_ev = Arc::clone(&conn_slot);
        let wake_ev = Arc::clone(&self.wake_ui);
        let on_event = Arc::new(move |ev: ServerEvent| {
            let band_gain = if let Ok(mut s) = st_ev.lock() {
                s.apply_event(ev);
                s.pending_band_tx_gain.take()
            } else {
                None
            };
            if let Some((band, gain)) = band_gain {
                let conn_c = Arc::clone(&conn_ev);
                let st_c = Arc::clone(&st_ev);
                let wake_c = Arc::clone(&wake_ev);
                std::thread::spawn(move || {
                    if let Some(c) = conn_c.lock().unwrap().clone() {
                        if let Ok(resp) = c.send_cmd(&ControlCmd::SetTxGain { gain }) {
                            if resp.ok {
                                if let Ok(mut s) = st_c.lock() {
                                    s.set_last_notice(format!(
                                        "TX gain for {band} restored to {gain:.2}."
                                    ));
                                }
                            }
                        }
                    }
                    wake_c();
                });
            }
            wake_ev();
        });

        let st_tel = Arc::clone(&self.state);
        let wake_tel = Arc::clone(&self.wake_ui);
        let tel_pacer = Arc::new(Mutex::new(TelemetryWakePacer::new()));
        let on_telemetry = Arc::new(move |frame: TelemetryFrame| {
            let urgent = matches!(
                frame,
                TelemetryFrame::Constellation(_) | TelemetryFrame::WaterfallTag(_)
            );
            let (fps, is_sw) = if let Ok(mut s) = st_tel.lock() {
                s.apply_telemetry(frame);
                (s.config.waterfall_fps, s.gpu_is_software)
            } else {
                (60, false)
            };
            let should_wake = if let Ok(mut pacer) = tel_pacer.lock() {
                pacer.should_wake(Instant::now(), fps, is_sw, urgent)
            } else {
                true
            };
            if should_wake {
                wake_tel();
            }
        });

        let st_dc = Arc::clone(&self.state);
        let wake_dc = Arc::clone(&self.wake_ui);
        let on_disconnect = Arc::new(move |reason: String| {
            if let Ok(mut s) = st_dc.lock() {
                s.on_modem_disconnected("modem disconnected", false);
                s.conn_state = ConnectionState::Error(reason.clone());
                s.set_last_notice(reason);
            }
            wake_dc();
        });

        match OhfConnection::connect(
            &host,
            api_port,
            tel_port,
            cfg.waterfall_fps,
            on_event,
            on_telemetry,
            on_disconnect,
        ) {
            Ok(c) => {
                let c_arc = Arc::new(c);
                *conn_slot.lock().unwrap() = Some(Arc::clone(&c_arc));
                *self.conn.lock().unwrap() = Some(c_arc);
                {
                    let mut st = self.state.lock().unwrap();
                    st.conn_epoch += 1;
                    st.stream1_queued_bytes = 0;
                    st.conn_state = ConnectionState::Connected {
                        host,
                        api_port,
                        telemetry_port: tel_port,
                        managed,
                    };
                }
                self.refresh_devices();
                if managed {
                    let (prof, enf) = {
                        let st = self.state.lock().unwrap();
                        (
                            st.active_bandplan().profile.clone(),
                            st.config.enforce_bandplan,
                        )
                    };
                    self.push_profile_to_daemon(prof, Some(enf));
                }
                (self.wake_ui)();
            }
            Err(e) => {
                let mut st = self.state.lock().unwrap();
                st.conn_state = ConnectionState::Error(e.to_string());
                st.set_last_notice(e.to_string());
                (self.wake_ui)();
            }
        }
    }

    /// fix10: an old numeric `audio_in` / `audio_out` (a PortAudio index such as `"66"`) is resolved to the
    /// device's name before the daemon opens audio, using the isolated device probe, and saved. Before, the
    /// first start after an update opened audio by the old index (which can point at a different or silent
    /// device) and the names were only filled in after the daemon was already running.
    fn migrate_legacy_audio_before_launch(&self, mut cfg: ClientConfig) -> ClientConfig {
        use crate::audio_select::{has_legacy_numeric_audio, is_numeric, migrate_legacy_audio};
        if !has_legacy_numeric_audio(&cfg.audio_in, &cfg.audio_out) {
            return cfg;
        }
        let (orig_in, orig_out) = (cfg.audio_in.clone(), cfg.audio_out.clone());
        let (inputs, outputs, _ports, probe_err) = probe_local_devices(&cfg);
        let changed = migrate_legacy_audio(&mut cfg.audio_in, &mut cfg.audio_out, &inputs, &outputs);
        let still_numeric: Vec<&str> = [("in", &cfg.audio_in), ("out", &cfg.audio_out)]
            .into_iter()
            .filter(|(_, v)| is_numeric(v))
            .map(|(k, _)| k)
            .collect();
        let mut st = self.state.lock().unwrap();
        // Only replace a field the user has not changed since this start began (the probe takes a moment).
        let mut applied = false;
        if cfg.audio_in != orig_in && st.config.audio_in == orig_in {
            st.config.audio_in = cfg.audio_in.clone();
            applied = true;
        }
        if cfg.audio_out != orig_out && st.config.audio_out == orig_out {
            st.config.audio_out = cfg.audio_out.clone();
            applied = true;
        }
        if st.audio_inputs.is_empty() && st.audio_outputs.is_empty() {
            st.audio_inputs = inputs;
            st.audio_outputs = outputs;
        }
        let mut notice = String::new();
        if changed && applied {
            // Saved under the state lock like every other profile save here, so saves cannot land out of order.
            notice = match st.config.save_profile(st.profile_name.as_deref()) {
                Ok(_) => format!(
                    "Audio devices saved by name: in \"{}\", out \"{}\"",
                    st.config.audio_in, st.config.audio_out
                ),
                Err(e) => format!("Config save failed: {e}"),
            };
        }
        if !still_numeric.is_empty() {
            let which = still_numeric.join(" and ");
            let why = probe_err.as_deref().map(|e| format!(" (device probe: {e})")).unwrap_or_default();
            let msg = format!(
                "Audio {which} is still an old device number that no longer matches a device{why}; pick it again in Settings"
            );
            notice = if notice.is_empty() { msg } else { format!("{notice}. {msg}") };
        }
        if !notice.is_empty() {
            st.set_last_notice(notice);
        }
        drop(st);
        (self.wake_ui)();
        cfg
    }

    /// fix10: on GUI exit, stop a managed daemon right away (Shutdown command, then close its stdin and wait)
    /// so it logs its shutdown event and closes the session log, instead of relying on `Drop`, which does not
    /// run while other threads still hold the controller. A remote daemon is left running.
    pub fn shutdown_managed_daemon_on_exit(&self) {
        let _lifecycle_lock = self.lifecycle_mu.lock().unwrap_or_else(|e| e.into_inner());
        let managed = self.supervisor.lock().map(|s| s.is_some()).unwrap_or(false);
        if managed {
            let _busy_guard = self.enter_lifecycle_busy();
            self.stop_or_disconnect_locked();
        }
    }

    pub fn stop_or_disconnect(&self) {
        let _lifecycle_lock = self.lifecycle_mu.lock().unwrap_or_else(|e| e.into_inner());
        let _busy_guard = self.enter_lifecycle_busy();
        self.stop_or_disconnect_locked();
    }

    fn stop_or_disconnect_locked(&self) {
        self.stop_auto_cq("Modem disconnected");
        let is_cal = self
            .state
            .lock()
            .ok()
            .and_then(|s| s.link_status.as_ref().map(|ls| ls.calibrating_tx))
            .unwrap_or(false);
        // Only a daemon this client spawned is ours to shut down. A remote attach (e.g. a
        // headless systemd ohf-modemd on a Pi) must survive the client exiting, saving
        // settings and reconnecting, or applying an update.
        let we_spawned_daemon = self.supervisor.lock().map(|s| s.is_some()).unwrap_or(false);
        if let Some(c) = self.conn.lock().unwrap().take() {
            if is_cal {
                let _ = c.send_cmd(&ControlCmd::CalibrateTx {
                    mode: CalibrateMode::Stop,
                    duration_sec: None,
                    gain: None,
                });
            }
            if we_spawned_daemon {
                let _ = c.send_cmd(&ControlCmd::Shutdown);
            }
            c.close();
        }
        if let Some(mut sup) = self.supervisor.lock().unwrap().take() {
            sup.stop();
        }
        if let Ok(mut st) = self.state.lock() {
            st.on_modem_disconnected("modem stopped", true);
            st.conn_state = ConnectionState::Disconnected;
        }
        (self.wake_ui)();
    }

    pub fn send_cmd_async(&self, cmd: ControlCmd) {
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice(
                        "Modem is offline — click 'Save & Start / Restart Modem' in Setup first.",
                    );
                }
                wake();
                return;
            };
            let is_ptt_test = matches!(cmd, ControlCmd::PttTest { .. });
            match c.send_cmd(&cmd) {
                Ok(resp) if !resp.ok => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(
                            resp.error
                                .unwrap_or_else(|| "Daemon rejected command".into()),
                        );
                    }
                    wake();
                }
                Ok(_) if is_ptt_test => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice("PTT test OK — transceiver keyed and released.");
                    }
                    wake();
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(e.to_string());
                    }
                    wake();
                }
                _ => {}
            }
        });
    }

    pub fn refresh_devices(&self) {
        let conn = self.conn.lock().unwrap().clone();
        let cfg = {
            let mut st = self.state.lock().unwrap();
            st.devices_probing = true;
            st.device_probe_error = None;
            st.config.clone()
        };
        (self.wake_ui)();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            if let Some(c) = conn {
                let mut probe_err: Option<String> = None;
                match c.send_cmd(&ControlCmd::ListAudio) {
                    Ok(resp) if resp.ok => {
                        let inputs = resp
                            .extra
                            .get("inputs")
                            .and_then(|v| serde_json::from_value::<Vec<AudioDeviceInfo>>(v.clone()).ok())
                            .unwrap_or_default();
                        let outputs = resp
                            .extra
                            .get("outputs")
                            .and_then(|v| serde_json::from_value::<Vec<AudioDeviceInfo>>(v.clone()).ok())
                            .unwrap_or_default();
                        if let Ok(mut s) = st_c.lock() {
                            s.audio_inputs = inputs;
                            s.audio_outputs = outputs;
                            migrate_saved_audio_devices(&mut s);
                        }
                    }
                    Ok(resp) => {
                        probe_err = Some(
                            resp.error
                                .unwrap_or_else(|| "Daemon failed to list audio devices".into()),
                        );
                    }
                    Err(e) => {
                        probe_err = Some(format!("Audio device query failed: {e}"));
                    }
                }
                if let Ok(resp) = c.send_cmd(&ControlCmd::ListSerial) {
                    if resp.ok {
                        let ports = resp
                            .extra
                            .get("ports")
                            .and_then(|v| serde_json::from_value::<Vec<SerialPortInfo>>(v.clone()).ok())
                            .unwrap_or_default();
                        if let Ok(mut s) = st_c.lock() {
                            s.serial_ports = ports;
                        }
                    }
                }
                if let Ok(mut s) = st_c.lock() {
                    s.devices_probing = false;
                    s.device_probe_error = probe_err;
                }
            } else {
                // Offline / first-run Setup Wizard: probe local audio & serial devices directly!
                let (inputs, outputs, ports, probe_err) = probe_local_devices(&cfg);
                if let Ok(mut s) = st_c.lock() {
                    s.audio_inputs = inputs;
                    s.audio_outputs = outputs;
                    s.serial_ports = ports;
                    s.devices_probing = false;
                    s.device_probe_error = probe_err;
                    migrate_saved_audio_devices(&mut s);
                }
            }
            wake();
        });
    }

    pub fn connect_peer(&self, peer: String, gear: Option<String>, carrier_hz: Option<f32>) {
        self.stop_auto_cq("Connecting to peer");
        self.send_cmd_async(ControlCmd::Connect {
            peer: peer.trim().to_ascii_uppercase(),
            gear,
            carrier_hz,
        });
    }

    pub fn disconnect_peer(&self) {
        self.send_cmd_async(ControlCmd::Disconnect);
    }

    pub fn abort_link(&self) {
        self.stop_auto_cq("Aborted by operator");
        {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice("Aborted active session / TX queue.");
        }
        (self.wake_ui)();
        self.send_cmd_async(ControlCmd::Abort);
    }

    pub fn send_chat(&self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let payload = format!("{trimmed}\n");
        let payload_len = payload.len() as u64;
        let (chat_id, chat_epoch) = {
            let mut st = self.state.lock().unwrap();
            if !matches!(st.conn_state, ConnectionState::Connected { .. }) {
                st.set_last_notice(
                    "Modem is offline — click 'Save & Start / Restart Modem' in Setup first.",
                );
                drop(st);
                (self.wake_ui)();
                return;
            }
            let is_session = st
                .link_status
                .as_ref()
                .map(|s| matches!(s.state.as_str(), "CONNECTED" | "CONNECTING"))
                .unwrap_or(false);
            if !is_session {
                st.set_last_notice(
                    "Connect to a peer first for reliable Stream #1 chat (or use Send CQ / Rapid QSO for datagrams).",
                );
                drop(st);
                (self.wake_ui)();
                return;
            }
            let mc = st
                .link_status
                .as_ref()
                .map(|s| s.callsign.clone())
                .unwrap_or_else(|| st.config.callsign.clone());
            let base = st
                .link_status
                .as_ref()
                .map(|ls| {
                    ls.stream_tx_acked.get("1").copied().unwrap_or(0)
                        + ls.stream_tx_unacked.get("1").copied().unwrap_or(0)
                })
                .unwrap_or(0);
            let end_offset = st.stream1_queued_bytes.max(base) + payload.len() as u64;
            st.stream1_queued_bytes = end_offset;
            let (init_state, init_reason) = st
                .link_status
                .as_ref()
                .map(|ls| {
                    if ls.tx_hold {
                        ("waiting".into(), "TX Hold".into())
                    } else if ls.channel_busy && !ls.ignore_busy {
                        ("waiting".into(), "channel busy".into())
                    } else {
                        ("queued".into(), String::new())
                    }
                })
                .unwrap_or_else(|| ("queued".into(), String::new()));
            let epoch = st.conn_epoch;
            let tx_rf_hz = st.link_status.as_ref().and_then(|s| {
                s.dial_freq_hz
                    .filter(|d| d.is_finite() && *d >= 100_000.0)
                    .map(|d| d + s.session_carrier_hz as f64)
            });
            let id = st.push_chat_with_status(
                mc,
                trimmed.to_owned(),
                true,
                false,
                Some(ChatTxStatus::Stream {
                    epoch,
                    end_offset,
                    state: init_state,
                    reason: init_reason,
                }),
            );
            if let Some(m) = st.chat_mut_by_id(id) {
                m.rf_freq_hz = tx_rf_hz;
            }
            (id, epoch)
        };
        (self.wake_ui)();
        let cmd = ControlCmd::StreamData {
            stream_id: StreamId::Chat as u8,
            data_b64: B64.encode(payload.as_bytes()),
            fin: false,
            urgent: Some(true),
            compressible: Some(true),
        };
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.rollback_stream1_send(chat_epoch, chat_id, payload_len);
                    if let Some(m) = s.chat_mut_by_id(chat_id) {
                        m.tx_status = Some(ChatTxStatus::Terminal {
                            seq: None,
                            state: "failed".into(),
                            reason: "modem offline".into(),
                        });
                    }
                    s.set_last_notice("Modem is offline — message not sent.");
                }
                wake();
                return;
            };
            match c.send_cmd(&cmd) {
                Ok(resp) if !resp.ok => {
                    let err = resp.error.unwrap_or_else(|| "Daemon rejected command".into());
                    if let Ok(mut s) = st_c.lock() {
                        s.rollback_stream1_send(chat_epoch, chat_id, payload_len);
                        if let Some(m) = s.chat_mut_by_id(chat_id) {
                            m.tx_status = Some(ChatTxStatus::Terminal {
                                seq: None,
                                state: "failed".into(),
                                reason: err.clone(),
                            });
                        }
                        s.set_last_notice(err);
                    }
                    wake();
                }
                Err(e) => {
                    let err = e.to_string();
                    if let Ok(mut s) = st_c.lock() {
                        s.rollback_stream1_send(chat_epoch, chat_id, payload_len);
                        if let Some(m) = s.chat_mut_by_id(chat_id) {
                            m.tx_status = Some(ChatTxStatus::Terminal {
                                seq: None,
                                state: "failed".into(),
                                reason: err.clone(),
                            });
                        }
                        s.set_last_notice(err);
                    }
                    wake();
                }
                Ok(_) => {}
            }
        });
    }

    pub fn send_dgram(&self, dst: &str, text: &str, stream_id: u8, gear: Option<String>, carrier_hz: Option<f32>) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let dst_norm = dst.trim().to_ascii_uppercase();
        let (chat_id, submit_epoch) = {
            let mut st = self.state.lock().unwrap();
            let mc = st.config.callsign.clone();
            let epoch = st.conn_epoch;
            // Match `engine.rs` send_datagram carrier selection: narrow gears honor explicit
            // `carrier_hz` (falling back to 1500 Hz); wide gears always transmit at 1500 Hz.
            let is_narrow_gear = gear
                .as_deref()
                .and_then(ohf_proto::GearId::from_str_id)
                .map(ohf_proto::GearId::is_narrow)
                .unwrap_or_else(|| {
                    st.link_status
                        .as_ref()
                        .map(|s| s.narrow_only)
                        .unwrap_or(false)
                });
            let eff_carrier = match (is_narrow_gear, carrier_hz) {
                (true, Some(hz)) => hz,
                _ => 1500.0,
            };
            let tx_rf_hz = st.link_status.as_ref().and_then(|s| {
                s.dial_freq_hz
                    .filter(|d| d.is_finite() && *d >= 100_000.0)
                    .map(|d| d + eff_carrier as f64)
            });
            let id = st.push_chat_with_status(
                format!("{mc} -> {dst_norm}"),
                trimmed.to_owned(),
                true,
                false,
                Some(ChatTxStatus::Submitting { epoch }),
            );
            if let Some(m) = st.chat_mut_by_id(id) {
                m.rf_freq_hz = tx_rf_hz;
            }
            (id, epoch)
        };
        (self.wake_ui)();
        let cmd = ControlCmd::DgramTx {
            dst: dst_norm,
            data_b64: B64.encode(trimmed.as_bytes()),
            gear,
            stream_id,
            seq: None,
            rv: 0,
            ack_req: false,
            carrier_hz,
            backoff_ms: 0.0,
        };
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    if let Some(m) = s.chat_mut_by_id(chat_id) {
                        m.tx_status = Some(ChatTxStatus::Terminal {
                            seq: None,
                            state: "failed".into(),
                            reason: "modem offline".into(),
                        });
                    }
                    s.set_last_notice("Modem is offline — message not sent.");
                }
                wake();
                return;
            };
            match c.send_cmd(&cmd) {
                Ok(resp) => {
                    let seq = resp.extra.get("seq").and_then(|v| v.as_u64()).map(|v| v as u16);
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            if let Some(seq) = seq {
                                let cur_epoch = s.conn_epoch;
                                if let Some(m) = s.chat_mut_by_id(chat_id) {
                                    m.tx_seq = Some(seq);
                                    if cur_epoch == submit_epoch {
                                        m.tx_status = Some(ChatTxStatus::Dgram {
                                            epoch: submit_epoch,
                                            seq,
                                            state: "queued".into(),
                                            reason: String::new(),
                                            expires_in_sec: None,
                                        });
                                    } else {
                                        m.tx_status = Some(ChatTxStatus::Terminal {
                                            seq: Some(seq),
                                            state: "canceled".into(),
                                            reason: "modem disconnected".into(),
                                        });
                                    }
                                }
                                if cur_epoch == submit_epoch {
                                    s.reconcile_dgram_status_for_msg(chat_id);
                                }
                            }
                        } else {
                            let err = resp.error.unwrap_or_else(|| "Modem rejected the message".into());
                            if let Some(m) = s.chat_mut_by_id(chat_id) {
                                m.tx_seq = seq;
                                m.tx_status = Some(ChatTxStatus::Terminal {
                                    seq,
                                    state: "failed".into(),
                                    reason: err.clone(),
                                });
                            }
                            s.set_last_notice(err);
                        }
                    }
                }
                Err(e) => {
                    let err = e.to_string();
                    if let Ok(mut s) = st_c.lock() {
                        if let Some(m) = s.chat_mut_by_id(chat_id) {
                            m.tx_status = Some(ChatTxStatus::Terminal {
                                seq: None,
                                state: "failed".into(),
                                reason: err.clone(),
                            });
                        }
                        s.set_last_notice(err);
                    }
                }
            }
            wake();
        });
    }

    pub fn send_file(&self, path: &Path) {
        // Check the size before reading a possibly huge file; a missing file falls through to `fs::read`.
        let size_check = fs::metadata(path).map(|m| check_file_size_limit(m.len()));
        if let Ok(Err(e)) = size_check {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice(format!("Cannot send file: {e}"));
            (self.wake_ui)();
            return;
        }
        match fs::read(path) {
            Ok(raw) => {
                let name = path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "file.bin".into());
                self.send_file_bytes(&name, &raw, Some(path.to_string_lossy().into_owned()));
            }
            Err(e) => {
                let mut st = self.state.lock().unwrap();
                st.set_last_notice(format!("Failed to read file: {e}"));
                (self.wake_ui)();
            }
        }
    }

    pub fn send_file_bytes(&self, name: &str, raw: &[u8], path_str: Option<String>) {
        let is_connected = self
            .state
            .lock()
            .unwrap()
            .link_status
            .as_ref()
            .map(|s| s.state == "CONNECTED")
            .unwrap_or(false);
        if !is_connected {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice("Connect to a peer first before sending a file.");
            (self.wake_ui)();
            return;
        }
        match pack_file_bytes_payload(name, raw) {
            Ok((stream_bytes, sha256, size)) => {
                {
                    let mut st = self.state.lock().unwrap();
                    let id = st.next_transfer_id;
                    st.next_transfer_id += 1;
                    let peer = st
                        .link_status
                        .as_ref()
                        .and_then(|s| s.peer.clone())
                        .unwrap_or_else(|| "PEER".into());
                    st.transfers.push(FileTransferItem {
                        id,
                        dir: TransferDir::Outgoing,
                        name: name.to_owned(),
                        peer,
                        size: stream_bytes.len() as u64,
                        bytes_done: 0,
                        sha256,
                        sha_ok: Some(true),
                        path: path_str,
                        done: false,
                        error: None,
                    });
                    st.push_chat(
                        "FILE",
                        format!("Queued outgoing file '{name}' ({size} B)"),
                        true,
                        true,
                    );
                }
                (self.wake_ui)();
                self.send_cmd_async(ControlCmd::StreamData {
                    stream_id: StreamId::File as u8,
                    data_b64: B64.encode(&stream_bytes),
                    fin: true,
                    urgent: Some(false),
                    compressible: Some(true),
                });
            }
            Err(e) => {
                let mut st = self.state.lock().unwrap();
                st.set_last_notice(format!("Failed to pack file: {e}"));
                (self.wake_ui)();
            }
        }
    }

    /// Abort the active outgoing (`TransferDir::Outgoing`) or incoming (`TransferDir::Incoming`)
    /// file transfer on Stream #2 without disconnecting the link.
    pub fn abort_file_transfer(&self, dir: TransferDir) {
        let side = match dir {
            TransferDir::Outgoing => "tx",
            TransferDir::Incoming => "rx",
        };
        self.send_cmd_async(ControlCmd::StreamAbort {
            stream_id: StreamId::File as u8,
            side: side.to_owned(),
        });
    }

    pub fn set_waterfall_fps(&self, fps: u16) {
        {
            let mut st = self.state.lock().unwrap();
            let prof = st.profile_name.clone();
            st.config.waterfall_fps = fps;
            let _ = st.config.save_profile(prof.as_deref());
        }
        self.send_cmd_async(ControlCmd::SetWaterfallFps { fps });
    }

    /// Tune transceiver via CAT (when live) or update manual dial frequency, surfacing daemon feedback.
    pub fn set_freq_hz(&self, freq_hz: f64) {
        if !freq_hz.is_finite() || !(100_000.0..=1_500_000_000.0).contains(&freq_hz) {
            if let Ok(mut s) = self.state.lock() {
                s.set_last_notice(format!(
                    "Invalid QSY frequency ({:.4} MHz — expected 0.1–1500 MHz).",
                    freq_hz / 1e6
                ));
            }
            (self.wake_ui)();
            return;
        }
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.config.manual_freq_hz = freq_hz;
                    s.set_last_notice(
                        "Modem is offline — click 'Start / Connect' or start the modem in Setup to QSY.",
                    );
                }
                wake();
                return;
            };
            match c.send_cmd(&ControlCmd::SetFreq {
                freq_hz: Some(freq_hz),
            }) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            let actual = resp
                                .extra
                                .get("freq_hz")
                                .and_then(|v| v.as_f64())
                                .unwrap_or(freq_hz);
                            let source = resp
                                .extra
                                .get("source")
                                .and_then(|v| v.as_str())
                                .unwrap_or("manual");
                            if source != "cat" {
                                s.config.manual_freq_hz = actual;
                            }
                            if let Some(ls) = &mut s.link_status {
                                ls.dial_freq_hz = Some(actual);
                            }
                            s.set_last_notice(if source == "cat" {
                                format!("QSY via CAT -> {:.4} MHz", actual / 1e6)
                            } else {
                                format!("Dial frequency set to {:.4} MHz (manual)", actual / 1e6)
                            });
                        } else {
                            s.set_last_notice(
                                resp.error
                                    .unwrap_or_else(|| "Daemon refused QSY request".into()),
                            );
                        }
                    }
                    wake();
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("QSY failed: {e}"));
                    }
                    wake();
                }
            }
        });
    }

    /// Toggle the operator BUSY override and show what the daemon actually did.
    ///
    /// The checkbox reads `link_status.ignore_busy`, so it is updated right away and then
    /// corrected from the daemon's reply (the daemon also pushes a fresh LINK_STATUS).
    pub fn set_ignore_busy(&self, enabled: bool) {
        let prev = {
            let mut st = self.state.lock().unwrap();
            if let Some(ls) = &mut st.link_status {
                let old = ls.ignore_busy;
                if !ls.unattended {
                    ls.ignore_busy = enabled;
                }
                Some(old)
            } else {
                None
            }
        };
        (self.wake_ui)();

        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    if let (Some(ls), Some(old)) = (&mut s.link_status, prev) {
                        ls.ignore_busy = old;
                    }
                    s.set_last_notice(
                        "Modem is offline — click 'Save & Start / Restart Modem' in Setup first.",
                    );
                }
                wake();
                return;
            };
            match c.send_cmd(&ControlCmd::SetIgnoreBusy { enabled }) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if let Some(ls) = &mut s.link_status {
                            if let Some(actual) =
                                resp.extra.get("ignore_busy").and_then(|v| v.as_bool())
                            {
                                ls.ignore_busy = actual;
                            } else if !resp.ok {
                                if let Some(old) = prev {
                                    ls.ignore_busy = old;
                                }
                            }
                        }
                        if !resp.ok {
                            s.set_last_notice(
                                resp.error
                                    .unwrap_or_else(|| "Daemon rejected Override BUSY".into()),
                            );
                        }
                    }
                    wake();
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        if let (Some(ls), Some(old)) = (&mut s.link_status, prev) {
                            ls.ignore_busy = old;
                        }
                        s.set_last_notice(e.to_string());
                    }
                    wake();
                }
            }
        });
    }

    pub fn set_tx_hold(&self, enabled: bool) {
        // Optimistic update, reverted (like Override BUSY) if the modem is offline, errors, or refuses,
        // so the top bar never claims a Hold state the modem isn't in.
        let prev = {
            let mut st = self.state.lock().unwrap();
            st.link_status.as_mut().map(|ls| {
                let old = ls.tx_hold;
                ls.tx_hold = enabled;
                old
            })
        };
        (self.wake_ui)();
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let revert = |s: &mut AppState, notice: String| {
                if let (Some(ls), Some(old)) = (s.link_status.as_mut(), prev) {
                    ls.tx_hold = old;
                }
                s.set_last_notice(notice);
            };
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    revert(&mut s, "Modem is offline — TX Hold not changed.".into());
                }
                wake();
                return;
            };
            match c.send_cmd(&ControlCmd::SetTxHold { enabled }) {
                Ok(resp) if resp.ok => {
                    if let Ok(mut s) = st_c.lock() {
                        if let (Some(ls), Some(actual)) =
                            (s.link_status.as_mut(), resp.extra.get("tx_hold").and_then(|v| v.as_bool()))
                        {
                            ls.tx_hold = actual;
                        }
                    }
                    wake();
                }
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        revert(&mut s, resp.error.unwrap_or_else(|| "Modem refused TX Hold".into()));
                    }
                    wake();
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        revert(&mut s, format!("TX Hold not applied: {e}"));
                    }
                    wake();
                }
            }
        });
    }

    pub fn cancel_pending_tx(&self, seq: Option<u16>, kind: Option<String>) {
        self.send_cmd_async(ControlCmd::TxCancel { seq, kind });
    }

    pub fn id_now(&self) {
        let cw = {
            let st = self.state.lock().unwrap();
            st.link_status
                .as_ref()
                .map(|ls| ls.cw_id_enabled)
                .unwrap_or(st.config.cw_id_enabled)
        };
        self.send_cmd_async(ControlCmd::IdNow {
            text: String::new(),
            cw,
        });
    }

    pub fn send_beacon_now(&self) {
        let (grid, pwr, caps, narrow, slot) = {
            let st = self.state.lock().unwrap();
            (
                st.config.grid.clone(),
                st.config.pwr_dbm,
                st.config.beacon_caps,
                st.config.narrow_only || st.active_slot_hz != 1500.0,
                st.active_slot_hz,
            )
        };
        self.send_cmd_async(ControlCmd::BeaconTx {
            grid: if grid.is_empty() { None } else { Some(grid) },
            pwr_dbm: Some(pwr),
            caps: Some(caps),
            narrow: Some(narrow),
            carrier_hz: Some(slot),
        });
    }

    /// fix11: change a few Setup fields in memory now; returns what the background save needs.
    ///
    /// The Setup tab edits `st.config` directly, so saving all of it would also write other edits the operator
    /// has not saved yet. Instead only the edited fields are copied into the profile file as it is on disk
    /// (see `persist_settings_fields`, run off the UI thread and without the state lock held).
    fn stage_settings_fields(&self, edit: &dyn Fn(&mut ClientConfig)) -> (Option<String>, ClientConfig) {
        let mut st = self.state.lock().unwrap();
        edit(&mut st.config);
        (st.profile_name.clone(), st.config.clone())
    }

    /// fix11: apply BUSY sensitivity / extra offset to the running daemon now, and save them to client.toml.
    /// The status shows the daemon's actual settings, so the Setup tab can flag a daemon that didn't take them.
    pub fn set_busy_settings_live(&self, sensitivity: String, extra_offset_db: f32) {
        let sens_c = sensitivity.clone();
        let edit = move |cfg: &mut ClientConfig| {
            cfg.busy_sensitivity = sens_c.clone();
            cfg.busy_threshold_offset_db = extra_offset_db;
        };
        let (profile, fallback) = self.stage_settings_fields(&edit);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let seq = LIVE_BUSY_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        thread::spawn(move || {
            let _guard = LIVE_SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if LIVE_BUSY_SEQ.load(Ordering::SeqCst) != seq {
                return; // a newer live edit is queued; it carries the latest values
            }
            let saved = persist_settings_fields(profile.as_deref(), &fallback, &edit);
            let label = format!(
                "BUSY sensitivity {} ({:+.1} dB extra)",
                sensitivity, extra_offset_db
            );
            let saved_note = match &saved {
                Ok(_) => "",
                Err(_) => " (saving client.toml failed)",
            };
            let notice = match conn {
                None => format!("{label} saved; applies on the next modem start{saved_note}."),
                Some(c) => match c.send_cmd(&ControlCmd::SetBusySettings {
                    sensitivity: sensitivity.clone(),
                    extra_offset_db,
                }) {
                    Ok(resp) if resp.ok => {
                        if let Ok(mut s) = st_c.lock() {
                            if let Some(ls) = s.link_status.as_mut() {
                                if let Some(v) = resp.extra.get("busy_sensitivity").and_then(|v| v.as_str()) {
                                    ls.busy_sensitivity = Some(v.to_string());
                                }
                                if let Some(v) = resp.extra.get("busy_threshold_offset_db").and_then(|v| v.as_f64()) {
                                    ls.busy_threshold_offset_db = Some(v);
                                }
                            }
                        }
                        format!("{label} applied to the running modem and saved{saved_note}.")
                    }
                    Ok(resp) => format!(
                        "{label} saved{saved_note}, but the modem did not apply it ({}); restart the modem to apply.",
                        resp.error.unwrap_or_else(|| "rejected".into())
                    ),
                    Err(e) => format!("{label} saved{saved_note}, but the modem did not answer ({e}); restart the modem to apply."),
                },
            };
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(notice);
            }
            wake();
        });
    }

    /// fix11: apply the pending-TX auto-expire to the running daemon now, and save it to client.toml.
    pub fn set_tx_expire_live(&self, tx_expire_sec: Option<f32>) {
        let edit = move |cfg: &mut ClientConfig| cfg.tx_expire_sec = tx_expire_sec;
        let (profile, fallback) = self.stage_settings_fields(&edit);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let seq = LIVE_EXPIRE_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        thread::spawn(move || {
            let _guard = LIVE_SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if LIVE_EXPIRE_SEQ.load(Ordering::SeqCst) != seq {
                return;
            }
            let saved = persist_settings_fields(profile.as_deref(), &fallback, &edit);
            let label = match tx_expire_sec {
                Some(v) => format!("Auto-expire pending TX {v:.0} s"),
                None => "Auto-expire pending TX: never".to_string(),
            };
            let saved_note = if saved.is_ok() { "" } else { " (saving client.toml failed)" };
            let notice = match conn {
                None => format!("{label} saved; applies on the next modem start{saved_note}."),
                Some(c) => match c.send_cmd(&ControlCmd::SetTxExpire { tx_expire_sec }) {
                    Ok(resp) if resp.ok => {
                        if let Ok(mut s) = st_c.lock() {
                            if let Some(ls) = s.link_status.as_mut() {
                                ls.tx_expire_sec = resp.extra.get("tx_expire_sec").and_then(|v| v.as_f64());
                            }
                        }
                        format!("{label} applied to the running modem and saved{saved_note}.")
                    }
                    Ok(resp) => format!(
                        "{label} saved{saved_note}, but the modem did not apply it ({}); restart the modem to apply.",
                        resp.error.unwrap_or_else(|| "rejected".into())
                    ),
                    Err(e) => format!("{label} saved{saved_note}, but the modem did not answer ({e}); restart the modem to apply."),
                },
            };
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(notice);
            }
            wake();
        });
    }

    /// Issue #69: toggle 4-Slot 500 Hz RX live on the running daemon and persist to client.toml.
    pub fn set_narrow_slots_live(&self, enabled: bool) {
        let edit = move |cfg: &mut ClientConfig| cfg.narrow_slots_enabled = enabled;
        let (profile, fallback) = self.stage_settings_fields(&edit);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let seq = LIVE_NARROW_SLOTS_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        thread::spawn(move || {
            let _guard = LIVE_SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if LIVE_NARROW_SLOTS_SEQ.load(Ordering::SeqCst) != seq {
                return;
            }
            let saved = persist_settings_fields(profile.as_deref(), &fallback, &edit);
            let label = if enabled {
                "4-Slot 500 Hz RX enabled"
            } else {
                "4-Slot 500 Hz RX disabled (1500 Hz single-carrier RX)"
            };
            let saved_note = if saved.is_ok() { "" } else { " (saving client.toml failed)" };
            let notice = match conn {
                None => format!("{label} and saved; applies on the next modem start{saved_note}."),
                Some(c) => match c.send_cmd(&ControlCmd::SetNarrowSlots {
                    enabled: Some(enabled),
                    slots_hz: None,
                }) {
                    Ok(resp) if resp.ok => {
                        let applied: Vec<f32> = resp
                            .extra
                            .get("narrow_slots_hz")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|x| x.as_f64().map(|f| f as f32))
                                    .collect()
                            })
                            .unwrap_or_else(|| {
                                if enabled {
                                    ohf_proto::DEFAULT_NARROW_SLOTS_HZ.to_vec()
                                } else {
                                    Vec::new()
                                }
                            });
                        if let Ok(mut s) = st_c.lock() {
                            if let Some(ls) = s.link_status.as_mut() {
                                ls.narrow_slots_hz = applied;
                            }
                        }
                        format!("{label} on the running modem and saved{saved_note}.")
                    }
                    Ok(resp) => format!(
                        "{label} and saved{saved_note}, but the running modem did not apply it ({}); restart the modem to apply.",
                        resp.error.unwrap_or_else(|| "rejected".into())
                    ),
                    Err(e) => format!(
                        "{label} and saved{saved_note}, but the running modem did not answer ({e}); restart the modem to apply."
                    ),
                },
            };
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(notice);
            }
            wake();
        });
    }

    /// Toggle Monitor All QSOs live on the running daemon and persist to client.toml.
    pub fn set_monitor_dgrams_live(&self, enabled: bool) {
        let edit = move |cfg: &mut ClientConfig| cfg.monitor_dgrams = enabled;
        let (profile, fallback) = self.stage_settings_fields(&edit);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let seq = LIVE_MONITOR_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        thread::spawn(move || {
            let _guard = LIVE_SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if LIVE_MONITOR_SEQ.load(Ordering::SeqCst) != seq {
                return;
            }
            let saved = persist_settings_fields(profile.as_deref(), &fallback, &edit);
            let label = if enabled {
                "Monitor All QSOs enabled"
            } else {
                "Monitor All QSOs disabled"
            };
            let saved_note = if saved.is_ok() { "" } else { " (saving client.toml failed)" };
            let notice = match conn {
                None => format!("{label} and saved; applies on the next modem start{saved_note}."),
                Some(c) => match c.send_cmd(&ControlCmd::SetMonitor { enabled }) {
                    Ok(resp) if resp.ok => {
                        if let Ok(mut s) = st_c.lock() {
                            if let Some(ls) = s.link_status.as_mut() {
                                ls.monitor_dgrams = resp
                                    .extra
                                    .get("monitor_dgrams")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(enabled);
                            }
                        }
                        format!("{label} on the running modem and saved{saved_note}.")
                    }
                    Ok(resp) => format!(
                        "{label} and saved{saved_note}, but the running modem did not apply it ({}); restart the modem to apply.",
                        resp.error.unwrap_or_else(|| "rejected".into())
                    ),
                    Err(e) => format!(
                        "{label} and saved{saved_note}, but the running modem did not answer ({e}); restart the modem to apply."
                    ),
                },
            };
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(notice);
            }
            wake();
        });
    }

    /// Toggle audio CW ID live on the running daemon and persist to client.toml.
    pub fn set_cw_id_live(&self, enabled: bool) {
        let edit = move |cfg: &mut ClientConfig| cfg.cw_id_enabled = enabled;
        let (profile, fallback) = self.stage_settings_fields(&edit);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let seq = LIVE_CW_ID_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        thread::spawn(move || {
            let _guard = LIVE_SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if LIVE_CW_ID_SEQ.load(Ordering::SeqCst) != seq {
                return;
            }
            let saved = persist_settings_fields(profile.as_deref(), &fallback, &edit);
            let label = if enabled {
                "CW ID enabled"
            } else {
                "CW ID disabled"
            };
            let saved_note = if saved.is_ok() { "" } else { " (saving client.toml failed)" };
            let notice = match conn {
                None => format!("{label} and saved; applies on the next modem start{saved_note}."),
                Some(c) => match c.send_cmd(&ControlCmd::SetCwId { enabled }) {
                    Ok(resp) if resp.ok => {
                        if let Ok(mut s) = st_c.lock() {
                            if let Some(ls) = s.link_status.as_mut() {
                                ls.cw_id_enabled = resp
                                    .extra
                                    .get("cw_id_enabled")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(enabled);
                            }
                        }
                        format!("{label} on the running modem and saved{saved_note}.")
                    }
                    Ok(resp) => format!(
                        "{label} and saved{saved_note}, but the running modem did not apply it ({}); restart the modem to apply.",
                        resp.error.unwrap_or_else(|| "rejected".into())
                    ),
                    Err(e) => format!(
                        "{label} and saved{saved_note}, but the running modem did not answer ({e}); restart the modem to apply."
                    ),
                },
            };
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(notice);
            }
            wake();
        });
    }

    /// Persist Setup's permanent `500 Hz Narrow Only` option and apply it live when the running
    /// daemon permits (a daemon started with `--narrow-only` stays locked until restarted).
    pub fn set_narrow_only_setup(&self, enabled: bool) {
        let edit = move |cfg: &mut ClientConfig| cfg.narrow_only = enabled;
        let (profile, fallback) = self.stage_settings_fields(&edit);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let seq = LIVE_NARROW_ONLY_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        thread::spawn(move || {
            let _guard = LIVE_SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if LIVE_NARROW_ONLY_SEQ.load(Ordering::SeqCst) != seq {
                return;
            }
            let saved = persist_settings_fields(profile.as_deref(), &fallback, &edit);
            let label = if enabled {
                "500 Hz Narrow Only enabled"
            } else {
                "500 Hz Narrow Only disabled"
            };
            let saved_note = if saved.is_ok() { "" } else { " (saving client.toml failed)" };
            let notice = match conn {
                None => format!("{label} and saved; applies on the next modem start{saved_note}."),
                Some(c) => match c.send_cmd(&ControlCmd::SetNarrowOnly { enabled }) {
                    Ok(resp) if resp.ok => {
                        if let Ok(mut s) = st_c.lock() {
                            if let Some(ls) = s.link_status.as_mut() {
                                ls.narrow_only = resp
                                    .extra
                                    .get("narrow_only")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(enabled);
                            }
                        }
                        format!("{label} on the running modem and saved{saved_note}.")
                    }
                    Ok(resp) => format!(
                        "{label} and saved{saved_note}, but the running modem refused ({}); restart the modem to apply.",
                        resp.error.unwrap_or_else(|| "rejected".into())
                    ),
                    Err(e) => format!(
                        "{label} and saved{saved_note}, but the running modem did not answer ({e}); restart the modem to apply."
                    ),
                },
            };
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(notice);
            }
            wake();
        });
    }

    pub fn ptt_test(&self, duration_ms: u16) {
        self.send_cmd_async(ControlCmd::PttTest { duration_ms });
    }

    /// Return the normalized active RF band key (e.g. `"15m"`), if a dial frequency is known.
    pub fn active_band_key(&self) -> Option<String> {
        let st = self.state.lock().unwrap();
        let hz = st
            .link_status
            .as_ref()
            .and_then(|s| s.dial_freq_hz)
            .or_else(|| {
                if st.config.manual_freq_hz.is_finite() && st.config.manual_freq_hz > 0.0 {
                    Some(st.config.manual_freq_hz)
                } else {
                    None
                }
            })?;
        ClientConfig::normalize_tx_gain_band(crate::adif::freq_to_band(hz))
    }

    pub fn set_tx_gain(&self, gain: f32) {
        let clamped = if gain.is_finite() {
            gain.clamp(0.05, 5.0)
        } else {
            return;
        };
        self.send_cmd_async(ControlCmd::SetTxGain { gain: clamped });
    }

    /// Update the live Digital TX Gain AND remember it for the active RF band (persisted to disk
    /// when `persist` is true).
    pub fn set_tx_gain_for_active_band(&self, gain: f32, persist: bool) -> Option<String> {
        let band = self.active_band_key();
        let clamped = {
            let mut st = self.state.lock().unwrap();
            st.config.set_tx_gain_for_band(band.as_deref(), gain)
        };
        self.send_cmd_async(ControlCmd::SetTxGain { gain: clamped });
        if persist {
            self.save_config();
        }
        band
    }

    /// Persist the current `config.tx_gain` as the saved override for the active RF band.
    pub fn save_active_band_tx_gain(&self) -> Option<(String, f32)> {
        let band = self.active_band_key();
        let clamped = {
            let mut st = self.state.lock().unwrap();
            let g = st.config.tx_gain;
            st.config.set_tx_gain_for_band(band.as_deref(), g)
        };
        self.save_config();
        band.map(|b| (b, clamped))
    }

    pub fn calibrate_tx(&self, mode: CalibrateMode) {
        self.calibrate_tx_with_duration(mode, 15.0);
    }

    pub fn calibrate_tx_with_duration(&self, mode: CalibrateMode, duration_sec: f32) {
        if mode == CalibrateMode::Stop {
            self.stop_calibrate_tx();
            return;
        }
        let gain = self.state.lock().unwrap().config.tx_gain.clamp(0.05, 5.0);
        let dur = duration_sec.clamp(1.0, 15.0);
        self.send_cmd_async(ControlCmd::CalibrateTx {
            mode,
            duration_sec: Some(dur),
            gain: Some(gain),
        });
    }

    pub fn stop_calibrate_tx(&self) {
        self.send_cmd_async(ControlCmd::CalibrateTx {
            mode: CalibrateMode::Stop,
            duration_sec: None,
            gain: None,
        });
    }

    /// Synchronous best-effort calibration stop for window exit / shutdown paths.
    pub fn stop_calibrate_tx_sync(&self) {
        if let Some(c) = self.conn.lock().unwrap().clone() {
            let _ = c.send_cmd(&ControlCmd::CalibrateTx {
                mode: CalibrateMode::Stop,
                duration_sec: None,
                gain: None,
            });
        }
    }

    pub fn log_qso(&self, mut entry: QsoLogEntry) {
        let path_s = {
            let mut st = self.state.lock().unwrap();
            if let Some(eff) = st.coaching.latest_efficiency(Instant::now()) {
                if eff.peer.eq_ignore_ascii_case(entry.call.trim()) && !entry.comment.contains("PPV") {
                    let eb = eff
                        .eb_n0_db
                        .map(|e| format!(", L2 Eb/N0 {e:+.1} dB"))
                        .unwrap_or_default();
                    let tag = format!("{:.0}% PPV ({:.0} bps){eb}", eff.pct_of_ppv, eff.goodput_bps);
                    if entry.comment.trim().is_empty() {
                        entry.comment = tag;
                    } else {
                        entry.comment = format!("{} | {tag}", entry.comment.trim());
                    }
                }
            }
            st.qso_log.push(entry.clone());
            st.config.adif_log_path.clone()
        };
        if let Err(e) = append_adif(Path::new(&path_s), &entry) {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice(format!("ADIF write error: {e}"));
        } else {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice(format!("Logged QSO with {} to {path_s}", entry.call));
        }
        (self.wake_ui)();
    }

    pub fn clear_heard(&self) {
        self.state.lock().unwrap().heard.clear();
        (self.wake_ui)();
    }

    pub fn save_config(&self) {
        {
            let mut st = self.state.lock().unwrap();
            migrate_saved_audio_devices(&mut st);
        }
        let res = {
            let st = self.state.lock().unwrap();
            st.config.save_profile(st.profile_name.as_deref())
        };
        if let Err(e) = res {
            self.state.lock().unwrap().set_last_notice(format!("Config save failed: {e}"));
        }
    }

    /// Switch the active regional bandplan profile, persist config, and apply live to `ohf-modemd`.
    pub fn set_bandplan_profile(&self, profile_id: &str) -> Result<String, String> {
        let (profile, enforce) = {
            let mut st = self.state.lock().unwrap();
            let entry = st
                .bandplan_registry
                .get(profile_id)
                .ok_or_else(|| format!("Unknown bandplan profile {profile_id:?}"))?;
            let p = entry.profile.clone();
            st.config.bandplan_profile_id = p.id.clone();
            let enf = st.config.enforce_bandplan;
            st.set_last_notice(format!("Bandplan profile set to {} ({})", p.name, p.id));
            (p, enf)
        };
        self.save_config();
        (self.wake_ui)();
        let name = profile.name.clone();
        self.push_profile_to_daemon(profile, Some(enforce));
        Ok(name)
    }

    /// Toggle whether voluntary `bandplan` segment limits are hard-enforced like legal limits.
    pub fn set_enforce_bandplan(&self, enabled: bool) {
        {
            let mut st = self.state.lock().unwrap();
            st.config.enforce_bandplan = enabled;
            if let Some(ls) = st.link_status.as_mut() {
                ls.enforce_bandplan = enabled;
            }
            st.set_last_notice(if enabled {
                "Bandplan bandwidth enforcement enabled (strict)."
            } else {
                "Bandplan bandwidth enforcement set to advisory warnings."
            });
        }
        self.save_config();
        (self.wake_ui)();
        self.send_cmd_async(ControlCmd::SetEnforceBandplan { enabled });
    }

    // -----------------------------------------------------------------------
    // v0.5.2 Shared-Channel #TALKGROUP Roundtable, 1-Hop Relay & FLAMP Bulletins
    // -----------------------------------------------------------------------

    pub fn join_talkgroup(&self, group: &str) {
        let trimmed = group.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — cannot join talkgroup.");
                }
                wake();
                return;
            };
            match c.send_cmd(&ControlCmd::JoinTalkgroup { group: trimmed }) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            let norm = resp
                                .extra
                                .get("group")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_owned();
                            s.set_last_notice(format!("Joined talkgroup {norm}"));
                        } else {
                            s.set_last_notice(format!(
                                "Join talkgroup failed: {}",
                                resp.error.unwrap_or_else(|| "rejected".into())
                            ));
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("Join talkgroup RPC failed: {e}"));
                    }
                }
            }
            wake();
        });
    }

    pub fn leave_talkgroup(&self, group: &str) {
        let trimmed = group.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        self.send_cmd_async(ControlCmd::LeaveTalkgroup { group: trimmed });
    }

    /// Transmit a chat datagram (`StreamId::Chat`) addressed to a `#TALKGROUP` and mirror it in `talkgroup_feed`.
    pub fn send_talkgroup_chat(
        &self,
        group: &str,
        text: &str,
        gear: Option<String>,
        carrier_hz: Option<f32>,
    ) {
        let trimmed = text.trim();
        let raw_g = group.trim();
        if trimmed.is_empty() || raw_g.is_empty() {
            return;
        }
        let norm_g = if raw_g.starts_with('#') {
            raw_g.to_ascii_uppercase()
        } else {
            format!("#{}", raw_g.to_ascii_uppercase())
        };
        {
            let mut st = self.state.lock().unwrap();
            let orig = st.config.callsign.trim().to_ascii_uppercase();
            if st.talkgroup_feed.len() >= MAX_TALKGROUP_HISTORY {
                st.talkgroup_feed.pop_front();
            }
            st.talkgroup_feed.push_back(TalkgroupMessage {
                ts: Utc::now(),
                group: norm_g.clone(),
                orig,
                via: None,
                hop: 0,
                seq: 0,
                gear: gear.clone().unwrap_or_default(),
                snr_db: None,
                outgoing: true,
                text: trimmed.to_owned(),
            });
        }
        (self.wake_ui)();
        self.send_cmd_async(ControlCmd::DgramTx {
            dst: norm_g,
            data_b64: B64.encode(trimmed.as_bytes()),
            gear,
            stream_id: StreamId::Chat as u8,
            seq: None,
            rv: 0,
            ack_req: false,
            carrier_hz,
            backoff_ms: 0.0,
        });
    }

    pub fn set_relay_enabled(&self, enabled: bool) {
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — cannot change relay state.");
                }
                wake();
                return;
            };
            match c.send_cmd(&ControlCmd::SetRelay { enabled }) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            let on = resp
                                .extra
                                .get("relay_enabled")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(enabled);
                            if let Some(ls) = s.link_status.as_mut() {
                                ls.relay_enabled = on;
                            }
                            s.set_last_notice(if on {
                                "Attended 1-hop skip-zone relay ENABLED."
                            } else {
                                "Attended 1-hop skip-zone relay disabled."
                            });
                        } else {
                            s.set_last_notice(format!(
                                "Relay toggle refused: {}",
                                resp.error.unwrap_or_else(|| "rejected".into())
                            ));
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("Relay RPC failed: {e}"));
                    }
                }
            }
            wake();
        });
    }

    pub fn relay_last_talkgroup(&self, group: Option<String>) {
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — cannot relay.");
                }
                wake();
                return;
            };
            match c.send_cmd(&ControlCmd::RelayLast { group }) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            let seq = resp.extra.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
                            s.set_last_notice(format!("Queued manual 1-hop relay (seq={seq})."));
                        } else {
                            s.set_last_notice(format!(
                                "Manual relay refused: {}",
                                resp.error.unwrap_or_else(|| "rejected".into())
                            ));
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("Manual relay RPC failed: {e}"));
                    }
                }
            }
            wake();
        });
    }

    pub fn send_bulletin(
        &self,
        dst: &str,
        title: &str,
        bytes: Vec<u8>,
        gear: Option<String>,
        compress: bool,
        carrier_hz: Option<f32>,
    ) {
        if bytes.is_empty() {
            self.state.lock().unwrap().set_last_notice("Bulletin payload is empty.");
            (self.wake_ui)();
            return;
        }
        if bytes.len() > ohf_proto::MAX_BULLETIN_BYTES {
            self.state.lock().unwrap().set_last_notice(format!(
                "Bulletin too large ({} B; max {} B / 64 KiB).",
                bytes.len(),
                ohf_proto::MAX_BULLETIN_BYTES
            ));
            (self.wake_ui)();
            return;
        }
        let dst_norm = dst.trim().to_ascii_uppercase();
        let title_owned = title.trim().to_owned();
        let b64 = B64.encode(&bytes);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — cannot send bulletin.");
                }
                wake();
                return;
            };
            let cmd = ControlCmd::BulletinSend {
                dst: dst_norm.clone(),
                title: title_owned.clone(),
                data_b64: b64,
                gear,
                carrier_hz,
                compress,
            };
            match c.send_cmd(&cmd) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            let bid = resp.extra.get("bid").and_then(|v| v.as_u64()).unwrap_or(0);
                            let nblk = resp
                                .extra
                                .get("total_blocks")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            s.set_last_notice(format!(
                                "Queued bulletin '{title_owned}' to {dst_norm} (bid={bid}, {nblk} blocks)."
                            ));
                        } else {
                            s.set_last_notice(format!(
                                "Bulletin send failed: {}",
                                resp.error.unwrap_or_else(|| "rejected".into())
                            ));
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("Bulletin send RPC failed: {e}"));
                    }
                }
            }
            wake();
        });
    }

    pub fn send_bulletin_file(
        &self,
        dst: &str,
        path: &Path,
        gear: Option<String>,
        compress: bool,
        carrier_hz: Option<f32>,
    ) {
        match read_bulletin_file(path) {
            Ok(bytes) => {
                let title = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("bulletin.bin");
                self.send_bulletin(dst, title, bytes, gear, compress, carrier_hz);
            }
            Err(e) => {
                self.state.lock().unwrap().set_last_notice(e);
                (self.wake_ui)();
            }
        }
    }

    pub fn request_bulletin_fills(
        &self,
        orig: &str,
        bid: u16,
        dst: &str,
        gear: Option<String>,
        carrier_hz: Option<f32>,
    ) {
        let orig_u = orig.trim().to_ascii_uppercase();
        let dst_u = dst.trim().to_ascii_uppercase();
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — cannot request fills.");
                }
                wake();
                return;
            };
            let cmd = ControlCmd::BulletinReqFills {
                bid,
                orig: orig_u.clone(),
                dst: dst_u.clone(),
                gear,
                carrier_hz,
            };
            match c.send_cmd(&cmd) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            s.set_last_notice(format!(
                                "Queued fill request for {orig_u} bid={bid} -> {dst_u}."
                            ));
                        } else {
                            s.set_last_notice(format!(
                                "Fill request failed: {}",
                                resp.error.unwrap_or_else(|| "rejected".into())
                            ));
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("Fill request RPC failed: {e}"));
                    }
                }
            }
            wake();
        });
    }

    /// `orig` is the bulletin's author (needed when bulletins from two stations share `bid`).
    #[allow(clippy::too_many_arguments)]
    pub fn send_bulletin_fills(
        &self,
        bid: u16,
        orig: Option<String>,
        dst: Option<String>,
        blocks: Vec<u16>,
        include_header: bool,
        gear: Option<String>,
        carrier_hz: Option<f32>,
    ) {
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — cannot send fills.");
                }
                wake();
                return;
            };
            let orig_u = orig.map(|o| o.trim().to_ascii_uppercase()).filter(|o| !o.is_empty());
            let cmd = ControlCmd::BulletinSendFills {
                bid,
                orig: orig_u.clone(),
                dst,
                gear,
                carrier_hz,
                blocks,
                include_header,
            };
            match c.send_cmd(&cmd) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            let q = resp.extra.get("queued").and_then(|v| v.as_u64()).unwrap_or(0);
                            if let Some(item) = s.bulletins.iter_mut().find(|b| {
                                b.bid == bid && orig_u.as_ref().is_none_or(|o| &b.orig == o)
                            }) {
                                item.pending_fill_blocks.clear();
                                item.pending_fill_requesters.clear();
                                item.want_header = false;
                            }
                            s.set_last_notice(format!(
                                "Queued {q} fill frame(s) for bulletin bid={bid}."
                            ));
                        } else {
                            s.set_last_notice(format!(
                                "Send fills refused: {}",
                                resp.error.unwrap_or_else(|| "rejected".into())
                            ));
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("Send fills RPC failed: {e}"));
                    }
                }
            }
            wake();
        });
    }

    // -----------------------------------------------------------------------
    // v0.5.2 Fail-Safe Coordinated CAT QSY (`QSY_REQ` / `QSY_ACK`)
    // -----------------------------------------------------------------------

    pub fn propose_qsy(
        &self,
        freq_hz: f64,
        fallback_sec: Option<u16>,
        narrow: Option<bool>,
        reason: Option<String>,
        confirmed: bool,
    ) {
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — cannot propose coordinated QSY.");
                }
                wake();
                return;
            };
            let cmd = ControlCmd::QsyPropose {
                freq_hz,
                fallback_sec,
                narrow,
                reason: reason.clone(),
                confirmed,
            };
            match c.send_cmd(&cmd) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            s.pending_qsy_confirm = None;
                            s.set_last_notice(format!(
                                "Proposed coordinated QSY to {:.4} MHz.",
                                freq_hz / 1e6
                            ));
                        } else {
                            let err = resp.error.clone().unwrap_or_else(|| "rejected".into());
                            let needs_confirm = !confirmed
                                && resp.extra.get("needs_confirm").and_then(|v| v.as_bool())
                                    == Some(true);
                            if needs_confirm {
                                s.pending_qsy_confirm = Some(PendingQsyConfirm {
                                    freq_hz,
                                    fallback_sec,
                                    narrow,
                                    reason,
                                    message: err.clone(),
                                });
                                s.set_last_notice(format!(
                                    "QSY needs confirmation: {err} (TUI: rerun /qsy-peer with --confirm)"
                                ));
                            } else {
                                s.set_last_notice(format!("QSY proposal refused: {err}"));
                            }
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("QSY proposal RPC failed: {e}"));
                    }
                }
            }
            wake();
        });
    }

    pub fn respond_qsy(&self, accept: bool, qid: Option<u16>) {
        {
            let mut st = self.state.lock().unwrap();
            st.pending_qsy = None;
        }
        (self.wake_ui)();
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — cannot respond to QSY.");
                }
                wake();
                return;
            };
            match c.send_cmd(&ControlCmd::QsyRespond { accept, qid }) {
                Ok(resp) if !resp.ok => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!(
                            "QSY response error: {}",
                            resp.error.unwrap_or_else(|| "rejected".into())
                        ));
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("QSY response RPC failed: {e}"));
                    }
                }
                _ => {}
            }
            wake();
        });
    }

    pub fn cancel_qsy(&self) {
        {
            let mut st = self.state.lock().unwrap();
            st.pending_qsy = None;
            st.pending_qsy_confirm = None;
        }
        (self.wake_ui)();
        self.send_cmd_async(ControlCmd::QsyCancel);
    }

    /// Apply a Setup change to the QSY auto-accept policy: store it in the config and, when a
    /// modem is attached (managed or remote), push it to the running daemon. Offline, the
    /// config reaches the daemon as `--no-qsy-auto-same-band` / `--auto-bands` at start.
    pub fn set_qsy_config_live(&self, auto_accept_same_band: Option<bool>, auto_bands: Option<Vec<String>>) {
        {
            let mut st = self.state.lock().unwrap();
            if let Some(a) = auto_accept_same_band {
                st.config.qsy_auto_same_band = a;
            }
            if let Some(ref b) = auto_bands {
                st.config.qsy_auto_bands = b.clone();
            }
        }
        if self.conn.lock().unwrap().is_none() {
            return;
        }
        self.send_cmd_async(ControlCmd::SetQsyConfig {
            auto_accept_same_band,
            auto_bands,
        });
    }

    /// Update Deep-SNR `OHFD30/60/120` configuration in local state and push live to the daemon.
    pub fn set_ohfd_config_live(
        &self,
        enabled: Option<bool>,
        center_hz: Option<f32>,
        save_captures: Option<bool>,
    ) {
        let valid_center = match center_hz {
            Some(f) if f.is_finite() && (400.0..=3_200.0).contains(&f) => Some(f),
            Some(_) => return,
            None => None,
        };
        {
            let mut st = self.state.lock().unwrap();
            if let Some(e) = enabled {
                st.config.ohfd_enabled = e;
            }
            if let Some(f) = valid_center {
                st.config.ohfd_center_hz = f;
            }
        }
        if self.conn.lock().unwrap().is_none() {
            return;
        }
        self.send_cmd_async(ControlCmd::SetOhfdConfig {
            enabled,
            center_hz: valid_center,
            save_captures,
        });
    }

    /// Transmit a single Deep-SNR `OHFD30` / `OHFD60` / `OHFD120` beacon or short-text frame.
    pub fn send_ohfd_beacon(&self, tier: &str, text_note: Option<&str>) {
        let note = text_note.map(str::trim).unwrap_or("");
        let (schema, payload) = if note.is_empty() {
            (0u8, serde_json::json!({ "kind": "beacon", "caps": 0, "tag": "" }))
        } else {
            (
                4u8,
                serde_json::json!({ "kind": "short_text", "category": 0, "text": note }),
            )
        };
        self.send_ohfd_payload(tier, schema, payload, None);
    }

    /// Transmit an `OHFD30` / `OHFD60` / `OHFD120` Beacon (schema 0) or Short Text (schema 4) frame.
    pub fn send_ohfd_beacon_or_text(
        &self,
        tier: &str,
        is_short_text: bool,
        text: &str,
        offset_hz: Option<f32>,
    ) {
        let trimmed = text.trim();
        let (schema, payload) = if is_short_text {
            (
                4u8,
                serde_json::json!({
                    "kind": "short_text",
                    "category": 0,
                    "text": trimmed,
                }),
            )
        } else {
            (
                0u8,
                serde_json::json!({
                    "kind": "beacon",
                    "caps": 0,
                    "tag": trimmed.to_ascii_uppercase(),
                }),
            )
        };
        self.send_ohfd_payload(tier, schema, payload, offset_hz);
    }

    /// Transmit an `OHFD30` / `OHFD60` / `OHFD120` frame with explicit schema, JSON payload, and optional Hz offset.
    ///
    /// Refused (with a notice) when a non-zero OHFD drive backoff is set but the connected daemon
    /// does not advertise `ohfd_tx_backoff_supported`: an older daemon would drop the field and key
    /// the constant-envelope frame at full drive (PR #100 review).
    pub fn send_ohfd_payload(
        &self,
        tier: &str,
        schema: u8,
        payload: serde_json::Value,
        offset_hz: Option<f32>,
    ) {
        let (callsign, grid, pwr_dbm, backoff_db) = {
            let st = self.state.lock().unwrap();
            (
                st.config.callsign.trim().to_ascii_uppercase(),
                st.config.grid.trim().to_ascii_uppercase(),
                st.config.effective_ohfd_tx_power_dbm(),
                st.config.ohfd_tx_backoff_db_clamped(),
            )
        };
        if callsign.is_empty() || callsign == "N0CALL" {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice("Set your callsign first before transmitting an OHFD beacon.");
            (self.wake_ui)();
            return;
        }
        let is_connected = self.conn.lock().unwrap().is_some();
        if let Some(msg) = {
            let st = self.state.lock().unwrap();
            ohfd_backoff_unsupported_notice(st.link_status.as_ref(), is_connected, backoff_db)
        } {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice(msg);
            (self.wake_ui)();
            return;
        }
        let tier_upper = tier.trim().to_ascii_uppercase();
        // OHFD carries the SSID in its own field; the callsign alphabet has no '-'.
        let (base_call, ssid) = split_callsign_ssid(&callsign);
        self.send_cmd_async(ControlCmd::OhfdTx {
            tier: if tier_upper.is_empty() {
                "OHFD30".to_owned()
            } else {
                tier_upper
            },
            callsign: Some(base_call),
            ssid,
            grid: if grid.is_empty() { None } else { Some(grid) },
            power_dbm: pwr_dbm,
            seq: None,
            schema,
            payload,
            offset_hz,
            tx_backoff_db: Some(backoff_db),
        });
    }

    /// Immediately abort an active `OHFD` transmission without latching global TX Hold.
    pub fn abort_ohfd_tx(&self) {
        self.send_cmd_async(ControlCmd::OhfdAbort);
    }

    /// Update and optionally persist the OHFD-only TX audio drive backoff (`0..=30 dB`).
    pub fn set_ohfd_tx_backoff_db(&self, backoff_db: f32, persist: bool) -> f32 {
        let raw = if backoff_db.is_finite() {
            backoff_db.clamp(0.0, ohf_proto::OHFD_MAX_TX_BACKOFF_DB)
        } else {
            ohf_proto::OHFD_DEFAULT_TX_BACKOFF_DB
        };
        let clamped = if raw == 0.0 { 0.0 } else { raw };
        {
            let mut st = self.state.lock().unwrap();
            st.config.ohfd_tx_backoff_db = clamped;
        }
        if persist {
            self.save_config();
        }
        (self.wake_ui)();
        clamped
    }

    /// Update and persist how the `OHFD` payload `power_dbm` field is chosen (`Auto`, `Fixed(dbm)`, or `Omit`).
    pub fn set_ohfd_tx_power_setting(
        &self,
        mode: crate::config::OhfdTxPowerMode,
        fixed_dbm: Option<i8>,
    ) {
        {
            let mut st = self.state.lock().unwrap();
            st.config.ohfd_tx_power_mode = mode;
            if let Some(dbm) = fixed_dbm {
                st.config.ohfd_tx_power_dbm = ohf_proto::quantize_ohfd_power_dbm(dbm.clamp(-30, 60));
            }
        }
        self.save_config();
        (self.wake_ui)();
    }

    /// Clear the in-memory OHFD heard list (does not delete the durable JSONL log).
    pub fn clear_ohfd_rx_log(&self) {
        self.state.lock().unwrap().ohfd_rx_log.clear();
        (self.wake_ui)();
    }

    /// Ask the running daemon to dump its rolling 800 Hz `OHFD` IQ buffer for debugging.
    pub fn dump_ohfd_capture(&self) {
        self.send_cmd_async(ControlCmd::OhfdDumpCapture);
    }

    /// Attach an already-open daemon connection without the normal connect handshake.
    /// For frontend tests that run against a scripted fake daemon.
    #[doc(hidden)]
    pub fn attach_connection_for_test(&self, conn: OhfConnection) {
        *self.conn.lock().unwrap() = Some(Arc::new(conn));
    }

    /// Toggle 500 Hz Narrow Only mode live on the running daemon (without restarting).
    pub fn set_narrow_only_live(&self, enabled: bool) {
        let prev = {
            let mut st = self.state.lock().unwrap();
            let prev = st.link_status.as_mut().map(|ls| {
                let old = ls.narrow_only;
                ls.narrow_only = enabled;
                old
            });
            st.narrow_auto_cq_gear_if_needed();
            prev
        };
        (self.wake_ui)();
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                // No running modem: this is a *session* toggle, so there is nothing to switch.
                // Writing `config.narrow_only` here would turn it into Setup's permanent option,
                // which the next modem start passes as `--narrow-only` = a hard narrow lock.
                if let Ok(mut s) = st_c.lock() {
                    if let (Some(ls), Some(old)) = (s.link_status.as_mut(), prev) {
                        ls.narrow_only = old;
                    }
                    s.set_last_notice(
                        "No modem connected: narrow/wide session mode applies to a running modem. \
                         Use Setup → Narrow Only for a permanent 500 Hz lock.",
                    );
                }
                wake();
                return;
            };
            match c.send_cmd(&ControlCmd::SetNarrowOnly { enabled }) {
                Ok(resp) if resp.ok => {
                    if let Ok(mut s) = st_c.lock() {
                        if let (Some(ls), Some(actual)) = (
                            s.link_status.as_mut(),
                            resp.extra.get("narrow_only").and_then(|v| v.as_bool()),
                        ) {
                            ls.narrow_only = actual;
                        }
                        s.set_last_notice(if enabled {
                            "Switched session to 500 Hz Narrow Only (G0/N1–N3)."
                        } else {
                            "Switched session to Wide mode (G0–G7)."
                        });
                    }
                    wake();
                }
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if let (Some(ls), Some(old)) = (s.link_status.as_mut(), prev) {
                            ls.narrow_only = old;
                        }
                        s.set_last_notice(
                            resp.error
                                .unwrap_or_else(|| "Modem refused narrow/wide mode change".into()),
                        );
                    }
                    wake();
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        if let (Some(ls), Some(old)) = (s.link_status.as_mut(), prev) {
                            ls.narrow_only = old;
                        }
                        s.set_last_notice(format!("Narrow/wide switch failed: {e}"));
                    }
                    wake();
                }
            }
        });
    }

    /// QSY to a calling preset and optionally auto-switch session narrow/wide mode
    /// (never overrides a hard `--narrow-only` lock or Setup's permanent `narrow_only`).
    pub fn select_calling_preset(&self, dial_hz: f64, mode: CallingMode) {
        self.set_freq_hz(dial_hz);
        let switch_to = {
            let st = self.state.lock().unwrap();
            if !st.config.auto_narrow_on_preset {
                None
            } else if let Some(ls) = &st.link_status {
                if ls.narrow_locked {
                    None
                } else if mode.is_narrow() && !ls.narrow_only {
                    Some(true)
                } else if !mode.is_narrow() && ls.narrow_only && !st.config.narrow_only {
                    Some(false)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(en) = switch_to {
            self.set_narrow_only_live(en);
        }
    }

    fn push_profile_to_daemon(&self, profile: BandplanProfile, enforce_bandplan: Option<bool>) {
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || push_profile_blocking(conn, &st_c, &wake, profile, enforce_bandplan));
    }

    /// Fetch and SHA-256-verify updated country/regional profiles from GitHub in the background.
    pub fn check_verified_profiles(&self) {
        let root_dir = {
            let mut st = self.state.lock().unwrap();
            if matches!(st.profile_sync_state, ProfileSyncState::Checking) {
                return;
            }
            st.profile_sync_state = ProfileSyncState::Checking;
            st.bandplan_registry
                .root_dir()
                .map(Path::to_path_buf)
                .unwrap_or_else(default_profiles_dir)
        };
        (self.wake_ui)();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let conn = self.conn.lock().unwrap().clone();
        thread::spawn(move || {
            let mut reg = ProfileRegistry::load_from_dir(&root_dir);
            let outcome = sync_verified_profiles_online(&mut reg);
            let to_push = st_c
                .lock()
                .ok()
                .and_then(|mut st| st.apply_profile_sync_outcome(outcome));
            wake();
            if let Some((profile, enf)) = to_push {
                push_profile_blocking(conn, &st_c, &wake, profile, Some(enf));
            }
        });
    }

    /// Validate and import a local `.toml` profile file into `<data_dir>/profiles/custom/`,
    /// then select it as the active profile.
    ///
    /// When `overwrite` is `false` and a custom profile with the same ID already exists,
    /// returns `Err(BandplanError::AlreadyExists(id))` without modifying disk.
    pub fn import_profile_file(
        &self,
        src: &Path,
        overwrite: bool,
    ) -> Result<(BandplanProfile, PathBuf), ohf_proto::BandplanError> {
        let (profile, dest) = {
            let mut st = self.state.lock().unwrap();
            let (p, path) = st.bandplan_registry.import_local_file(src, overwrite)?;
            st.config.bandplan_profile_id = p.id.clone();
            st.set_last_notice(format!(
                "Imported custom profile {} ({}) -> {}",
                p.name,
                p.id,
                path.display()
            ));
            (p, path)
        };
        self.save_config();
        (self.wake_ui)();
        let enf = self.state.lock().unwrap().config.enforce_bandplan;
        self.push_profile_to_daemon(profile.clone(), Some(enf));
        Ok((profile, dest))
    }

    /// Clone the currently active profile into `<data_dir>/profiles/custom/<new_id>.toml`
    /// and switch to it.
    pub fn duplicate_active_profile(
        &self,
        new_id: &str,
        new_name: &str,
    ) -> Result<(BandplanProfile, PathBuf), String> {
        let (cloned, dest) = {
            let mut st = self.state.lock().unwrap();
            let active = st.active_bandplan().profile.clone();
            let cloned = active
                .clone_as_custom(new_id, new_name)
                .map_err(|e| e.to_string())?;
            let path = st
                .bandplan_registry
                .save_custom(&cloned)
                .map_err(|e| e.to_string())?;
            st.config.bandplan_profile_id = cloned.id.clone();
            st.set_last_notice(format!(
                "Duplicated profile as {} -> {}",
                cloned.id,
                path.display()
            ));
            (cloned, path)
        };
        self.save_config();
        (self.wake_ui)();
        let enf = self.state.lock().unwrap().config.enforce_bandplan;
        self.push_profile_to_daemon(cloned.clone(), Some(enf));
        Ok((cloned, dest))
    }

    /// Save edits to a custom profile and re-push it live if it is currently active.
    pub fn save_custom_profile(&self, profile: BandplanProfile) -> Result<PathBuf, String> {
        let (path, is_active, enf) = {
            let mut st = self.state.lock().unwrap();
            let path = st
                .bandplan_registry
                .save_custom(&profile)
                .map_err(|e| e.to_string())?;
            let active = st.config.bandplan_profile_id == profile.id;
            st.set_last_notice(format!(
                "Saved custom profile {} ({})",
                profile.id,
                path.display()
            ));
            (path, active, st.config.enforce_bandplan)
        };
        (self.wake_ui)();
        if is_active {
            self.push_profile_to_daemon(profile, Some(enf));
        }
        Ok(path)
    }

    /// Reload custom/verified profiles from disk (e.g. after editing a TOML file externally).
    pub fn reload_bandplan_profiles(&self) {
        let (profile, enf) = {
            let mut st = self.state.lock().unwrap();
            st.bandplan_registry.reload();
            let p = st.active_bandplan().profile.clone();
            let enf = st.config.enforce_bandplan;
            let n = st.bandplan_registry.list().len();
            st.set_last_notice(format!("Reloaded {n} bandplan profile(s) from disk."));
            (p, enf)
        };
        (self.wake_ui)();
        self.push_profile_to_daemon(profile, Some(enf));
    }

    /// Start periodic Auto-CQ calling with an operator safety timeout timer.
    #[allow(clippy::too_many_arguments)]
    pub fn start_auto_cq(
        self: &Arc<Self>,
        message: String,
        stream_id: u8,
        gear: String,
        carrier_hz: f32,
        interval_sec: u32,
        timeout_min: u32,
        stop_on_reply: bool,
    ) {
        let msg = message.trim().to_owned();
        if msg.is_empty() {
            self.state.lock().unwrap().set_last_notice("Enter a CQ message before starting Auto-CQ.");
            (self.wake_ui)();
            return;
        }
        let interval = interval_sec.clamp(15, 600);
        let timeout = timeout_min.clamp(1, 240);
        let now = Instant::now();
        {
            let mut st = self.state.lock().unwrap();
            if !matches!(st.conn_state, ConnectionState::Connected { .. }) {
                st.set_last_notice("Modem is offline — start the modem in Setup before starting Auto-CQ.");
                (self.wake_ui)();
                return;
            }
            if st
                .link_status
                .as_ref()
                .map(|s| s.state != "IDLE")
                .unwrap_or(false)
            {
                st.set_last_notice("Already connected to a peer — disconnect before starting Auto-CQ.");
                (self.wake_ui)();
                return;
            }
            st.config.auto_cq_interval_sec = interval;
            st.config.auto_cq_timeout_min = timeout;
            st.config.auto_cq_stop_on_reply = stop_on_reply;
            let prof = st.profile_name.clone();
            let _ = st.config.save_profile(prof.as_deref());

            st.auto_cq = AutoCqStatus {
                active: true,
                message: msg.clone(),
                gear: gear.clone(),
                carrier_hz,
                stream_id,
                interval_sec: interval,
                timeout_min: timeout,
                stop_on_reply,
                started_at: Some(now),
                expires_at: Some(now + Duration::from_secs(timeout as u64 * 60)),
                next_tx_at: Some(now),
                sent_count: 0,
                deferred_busy: false,
                last_stop_reason: None,
            };
            st.push_chat(
                "AUTO-CQ",
                format!("Started: calling every {interval}s on {gear} (auto-stop in {timeout}m)"),
                true,
                true,
            );
        }
        (self.wake_ui)();

        let my_gen = self.auto_cq_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let ctrl_c = Arc::clone(self);
        thread::Builder::new()
            .name("ohf-auto-cq".into())
            .spawn(move || {
                let mut last_ui_tick = Instant::now();
                loop {
                    if ctrl_c.auto_cq_gen.load(Ordering::SeqCst) != my_gen {
                        break;
                    }
                    let mut fire_cq: Option<(String, u8, String, f32)> = None;
                    let mut should_exit = false;
                    let mut wake_now = false;
                    {
                        let mut st = ctrl_c.state.lock().unwrap();
                        if !st.auto_cq.active {
                            break;
                        }
                        let now = Instant::now();
                        if !matches!(st.conn_state, ConnectionState::Connected { .. }) {
                            st.auto_cq.stop("Modem disconnected");
                            st.push_chat("AUTO-CQ", "Stopped (modem disconnected)", false, true);
                            should_exit = true;
                            wake_now = true;
                        } else if st
                            .link_status
                            .as_ref()
                            .map(|s| s.state != "IDLE")
                            .unwrap_or(false)
                        {
                            st.auto_cq.stop("Link active");
                            st.push_chat("AUTO-CQ", "Stopped (link active)", false, true);
                            should_exit = true;
                            wake_now = true;
                        } else if st.auto_cq.expires_at.map(|e| now >= e).unwrap_or(true) {
                            let count = st.auto_cq.sent_count;
                            let mins = st.auto_cq.timeout_min;
                            let reason = format!("Timeout reached ({mins}m, {count} CQs sent)");
                            st.auto_cq.stop(reason.clone());
                            st.push_chat("AUTO-CQ", format!("Stopped: {reason}"), false, true);
                            st.set_last_notice(format!("Auto-CQ finished: {reason}"));
                            should_exit = true;
                            wake_now = true;
                        } else if st.auto_cq.next_tx_at.map(|t| now >= t).unwrap_or(false) {
                            let ignore_busy = st
                                .link_status
                                .as_ref()
                                .map(|s| s.ignore_busy)
                                .unwrap_or(false);
                            let wf_flags = st.waterfall.state_flags;
                            let wf_busy_mask = if ignore_busy {
                                state_flags::PTT | state_flags::RX_SYNC
                            } else {
                                state_flags::PTT | state_flags::BUSY | state_flags::RX_SYNC
                            };
                            let wf_busy = (wf_flags & wf_busy_mask) != 0;
                            let ls_busy = st
                                .link_status
                                .as_ref()
                                .map(|s| {
                                    s.tx_hold
                                        || (s.channel_busy && !s.ignore_busy)
                                        || !s.tx_pending.is_empty()
                                        || s.pending_dgrams > 0
                                        || s.tx_queue_bytes > 0
                                })
                                .unwrap_or(false);
                            if wf_busy || ls_busy {
                                st.auto_cq.deferred_busy = true;
                                st.auto_cq.next_tx_at = Some(now + Duration::from_secs(2));
                                wake_now = true;
                            } else {
                                st.auto_cq.deferred_busy = false;
                                st.narrow_auto_cq_gear_if_needed();
                                st.auto_cq.sent_count += 1;
                                let iv = st.auto_cq.interval_sec as u64;
                                st.auto_cq.next_tx_at = Some(now + Duration::from_secs(iv));
                                fire_cq = Some((
                                    st.auto_cq.message.clone(),
                                    st.auto_cq.stream_id,
                                    st.auto_cq.gear.clone(),
                                    st.auto_cq.carrier_hz,
                                ));
                                wake_now = true;
                            }
                        }
                    }

                    if let Some((txt, sid, g, slot)) = fire_cq {
                        ctrl_c.send_dgram("CQ", &txt, sid, Some(g), Some(slot));
                    }
                    if wake_now || last_ui_tick.elapsed() >= Duration::from_secs(1) {
                        last_ui_tick = Instant::now();
                        (ctrl_c.wake_ui)();
                    }
                    if should_exit {
                        break;
                    }
                    thread::sleep(Duration::from_millis(250));
                }
            })
            .ok();
    }

    /// Stop periodic Auto-CQ calling cleanly.
    pub fn stop_auto_cq(&self, reason: &str) {
        self.auto_cq_gen.fetch_add(1, Ordering::SeqCst);
        let was_active = {
            let mut st = self.state.lock().unwrap();
            if st.auto_cq.active {
                let count = st.auto_cq.sent_count;
                st.auto_cq.stop(reason);
                st.push_chat(
                    "AUTO-CQ",
                    format!("Stopped ({reason}; {count} CQs sent)"),
                    false,
                    true,
                );
                true
            } else {
                false
            }
        };
        if was_active {
            (self.wake_ui)();
        }
    }

    /// Render the selected QSL template, save an archived copy, bump card serial, and transmit over HF Stream #2.
    pub fn send_qsl_card(
        &self,
        template_filename: &str,
        peer_override: Option<&str>,
    ) -> Result<(PathBuf, QslRenderResult), String> {
        let (rendered, sent_dir, is_connected) = {
            let st = self.state.lock().unwrap();
            let conn = st
                .link_status
                .as_ref()
                .map(|s| s.state == "CONNECTED")
                .unwrap_or(false);
            let res = render_qsl_for_state(&st, template_filename, peer_override);
            (res, PathBuf::from(&st.config.qsl_sent_dir), conn)
        };
        if !is_connected {
            return Err("Connect to a peer first before sending a QSL card over HF.".into());
        }
        fs::create_dir_all(&sent_dir).map_err(|e| format!("Failed to create qsl_sent folder: {e}"))?;
        let saved_path = sent_dir.join(&rendered.filename);
        fs::write(&saved_path, rendered.text.as_bytes())
            .map_err(|e| format!("Failed to archive QSL card: {e}"))?;

        {
            let mut st = self.state.lock().unwrap();
            st.config.qsl_selected_template = template_filename.to_owned();
            st.config.qsl_card_counter = st.config.qsl_card_counter.saturating_add(1);
            let prof = st.profile_name.clone();
            let _ = st.config.save_profile(prof.as_deref());
        }

        self.send_file_bytes(
            &rendered.filename,
            rendered.text.as_bytes(),
            Some(saved_path.to_string_lossy().into_owned()),
        );
        Ok((saved_path, rendered))
    }

    /// Render the selected QSL template and save a `.txt` copy locally (without transmitting).
    pub fn save_qsl_card_copy(
        &self,
        template_filename: &str,
        peer_override: Option<&str>,
        dest_override: Option<&Path>,
    ) -> Result<(PathBuf, QslRenderResult), String> {
        let (rendered, sent_dir) = {
            let st = self.state.lock().unwrap();
            let res = render_qsl_for_state(&st, template_filename, peer_override);
            (res, PathBuf::from(&st.config.qsl_sent_dir))
        };
        let dest = match dest_override {
            Some(p) => {
                if let Some(parent) = p.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                p.to_path_buf()
            }
            None => {
                fs::create_dir_all(&sent_dir)
                    .map_err(|e| format!("Failed to create qsl_sent folder: {e}"))?;
                sent_dir.join(&rendered.filename)
            }
        };
        fs::write(&dest, rendered.text.as_bytes())
            .map_err(|e| format!("Failed to save QSL card: {e}"))?;
        {
            let mut st = self.state.lock().unwrap();
            st.config.qsl_selected_template = template_filename.to_owned();
            st.set_last_notice(format!("Saved QSL card -> {}", dest.display()));
            let prof = st.profile_name.clone();
            let _ = st.config.save_profile(prof.as_deref());
        }
        (self.wake_ui)();
        Ok((dest, rendered))
    }

    /// Check GitHub Releases in a background thread for a newer version of `open-hf-2800`.
    /// When `manual` is false (startup check), transient network errors remain silent so
    /// offline / field-day operators are never interrupted.
    pub fn check_for_updates(self: &Arc<Self>, manual: bool) {
        let include_pre = {
            let mut st = self.state.lock().unwrap();
            if matches!(
                st.update_state,
                UpdateState::Checking
                    | UpdateState::Downloading { .. }
                    | UpdateState::LaunchingInstaller { .. }
            ) {
                return;
            }
            if manual {
                st.update_state = UpdateState::Checking;
            }
            st.config.update_include_prereleases
        };
        if manual {
            (self.wake_ui)();
        }

        let ctrl_c = Arc::clone(self);
        thread::Builder::new()
            .name("ohf-update-check".into())
            .spawn(move || {
                match check_latest_release(include_pre) {
                    Ok(UpdateCheckOutcome::UpdateAvailable(info)) => {
                        let mut st = ctrl_c.state.lock().unwrap();
                        st.update_state = UpdateState::Available(info);
                    }
                    Ok(UpdateCheckOutcome::UpToDate { latest_tag, .. }) => {
                        let mut st = ctrl_c.state.lock().unwrap();
                        if manual || !matches!(st.update_state, UpdateState::Available(_)) {
                            st.update_state = UpdateState::UpToDate { latest_tag };
                        }
                    }
                    Err(e) => {
                        if manual {
                            let mut st = ctrl_c.state.lock().unwrap();
                            st.update_state = UpdateState::Error(e);
                        }
                    }
                }
                (ctrl_c.wake_ui)();
            })
            .ok();
    }

    /// Choose whether an applied update restarts this program automatically (default `true`).
    /// Terminal frontends should pass `false` and tell the user to start them again.
    pub fn set_update_relaunch(&self, relaunch: bool) {
        self.update_relaunch
            .store(relaunch, std::sync::atomic::Ordering::Relaxed);
    }

    /// Download, SHA-256 verify, and apply an available release update across Windows, Linux, and macOS.
    ///
    /// Stops any supervised `ohf-modemd` cleanly (unkeying PTT and releasing file locks) right
    /// before replacing binaries or launching the platform installer.
    pub fn install_available_update(self: &Arc<Self>, release: ReleaseInfo) {
        let install_kind = detect_install_kind();
        let ver = release.version.clone();
        {
            let mut st = self.state.lock().unwrap();
            if matches!(
                st.update_state,
                UpdateState::Downloading { .. } | UpdateState::LaunchingInstaller { .. }
            ) {
                return;
            }
            st.update_state = UpdateState::Downloading {
                version: ver.clone(),
                stage: "Fetching SHA-256 checksums & downloading update...".into(),
            };
        }
        (self.wake_ui)();

        let ctrl_c = Arc::clone(self);
        thread::Builder::new()
            .name("ohf-update-install".into())
            .spawn(move || {
                let stage_root = match default_update_stage_root() {
                    Ok(p) => p,
                    Err(e) => {
                        let mut st = ctrl_c.state.lock().unwrap();
                        st.update_state = UpdateState::Error(e);
                        (ctrl_c.wake_ui)();
                        return;
                    }
                };
                let Some(asset) = release.asset_for(&install_kind) else {
                    let mut st = ctrl_c.state.lock().unwrap();
                    st.update_state = UpdateState::Error(format!(
                        "This release does not contain a matching package for '{}' yet. Open the GitHub Releases page to download manually.",
                        install_kind.label()
                    ));
                    (ctrl_c.wake_ui)();
                    return;
                };

                {
                    let mut st = ctrl_c.state.lock().unwrap();
                    st.update_state = UpdateState::Downloading {
                        version: ver.clone(),
                        stage: format!("Downloading & SHA-256 verifying {}...", asset.name),
                    };
                }
                (ctrl_c.wake_ui)();

                let verified_path = match download_and_verify_release_asset_for(
                    &release,
                    &install_kind,
                    &asset,
                    &stage_root,
                ) {
                    Ok(p) => p,
                    Err(e) => {
                        let mut st = ctrl_c.state.lock().unwrap();
                        st.update_state = UpdateState::Error(e);
                        (ctrl_c.wake_ui)();
                        return;
                    }
                };

                let apply_stage = match &install_kind {
                    InstallKind::LinuxDeb { .. } | InstallKind::LinuxArchPkg { .. } => {
                        format!(
                            "SHA-256 verified! Waiting for administrator authorization to install v{ver}..."
                        )
                    }
                    _ => format!("SHA-256 verified! Applying v{ver} update..."),
                };
                {
                    let mut st = ctrl_c.state.lock().unwrap();
                    st.update_state = UpdateState::Downloading {
                        version: ver.clone(),
                        stage: apply_stage,
                    };
                }
                (ctrl_c.wake_ui)();

                // Remember whether we took the modem down, so a canceled or failed apply
                // (pkexec dismissed, partial tarball replace, ...) can bring it back up.
                let mut modem_stopped_was_active = None;
                let relaunch = ctrl_c
                    .update_relaunch
                    .load(std::sync::atomic::Ordering::Relaxed);
                let res = apply_verified_update(
                    &install_kind,
                    &ver,
                    &verified_path,
                    &stage_root,
                    relaunch,
                    || {
                        let was_active = matches!(
                            ctrl_c.state.lock().unwrap().conn_state,
                            ConnectionState::Connected { .. } | ConnectionState::Connecting
                        );
                        modem_stopped_was_active = Some(was_active);
                        ctrl_c.save_config();
                        ctrl_c.stop_or_disconnect();
                    },
                );
                let restore_modem = !matches!(res, Ok(ApplyUpdateResult::Relaunching { .. }))
                    && modem_stopped_was_active == Some(true);

                match res {
                    Ok(ApplyUpdateResult::Relaunching { detail }) => {
                        let mut st = ctrl_c.state.lock().unwrap();
                        st.update_state = UpdateState::LaunchingInstaller {
                            version: ver,
                            detail,
                        };
                        st.update_restart_requested = true;
                    }
                    Ok(ApplyUpdateResult::ManualAction {
                        file_path,
                        command_hint,
                        guidance,
                    }) => {
                        let mut st = ctrl_c.state.lock().unwrap();
                        st.update_state = UpdateState::ManualInstallReady {
                            version: ver,
                            file_path,
                            command_hint,
                            guidance,
                        };
                    }
                    Err(e) => {
                        let mut st = ctrl_c.state.lock().unwrap();
                        st.update_state = UpdateState::Error(e);
                    }
                }
                (ctrl_c.wake_ui)();
                if restore_modem {
                    ctrl_c.start_or_connect();
                }
            })
            .ok();
    }
}

/// Send `SET_PROFILE` on `conn` (if connected) and mirror the daemon's answer into `state`.
fn push_profile_blocking(
    conn: Option<Arc<OhfConnection>>,
    st_c: &Arc<Mutex<AppState>>,
    wake: &Arc<dyn Fn() + Send + Sync>,
    profile: BandplanProfile,
    enforce_bandplan: Option<bool>,
) {
    let Some(c) = conn else {
        return;
    };
    let cmd = ControlCmd::SetProfile {
        profile_id: Some(profile.id.clone()),
        profile: Some(Box::new(profile)),
        enforce_bandplan,
    };
    match c.send_cmd(&cmd) {
        Ok(resp) if resp.ok => {
            if let Ok(mut s) = st_c.lock() {
                if let Some(ls) = s.link_status.as_mut() {
                    if let Some(id) = resp.extra.get("profile_id").and_then(|v| v.as_str())
                    {
                        ls.profile_id = id.to_owned();
                    }
                    if let Some(name) =
                        resp.extra.get("profile_name").and_then(|v| v.as_str())
                    {
                        ls.profile_name = name.to_owned();
                    }
                    if let Some(enf) = resp
                        .extra
                        .get("enforce_bandplan")
                        .and_then(|v| v.as_bool())
                    {
                        ls.enforce_bandplan = enf;
                    }
                }
            }
            wake();
        }
        Ok(resp) => {
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(
                    resp.error
                        .unwrap_or_else(|| "Daemon refused bandplan profile change".into()),
                );
            }
            wake();
        }
        Err(e) => {
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(format!("Failed to apply bandplan profile: {e}"));
            }
            wake();
        }
    }
}

/// Read a bulletin file, refusing anything over `MAX_BULLETIN_BYTES` *before* reading it, so a
/// large file picked by mistake does not stall the UI thread or load gigabytes into memory.
/// The read itself is also capped, for files whose metadata size is 0 or wrong (pipes, `/dev/*`).
pub fn read_bulletin_file(path: &Path) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let max = ohf_proto::MAX_BULLETIN_BYTES;
    let too_large = |n: u64| {
        format!(
            "Bulletin file {} is too large ({n} B; max {max} B / 64 KiB).",
            path.display()
        )
    };
    let meta = fs::metadata(path)
        .map_err(|e| format!("Failed to read bulletin file {}: {e}", path.display()))?;
    if meta.len() > max as u64 {
        return Err(too_large(meta.len()));
    }
    let f = fs::File::open(path)
        .map_err(|e| format!("Failed to read bulletin file {}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    f.take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Failed to read bulletin file {}: {e}", path.display()))?;
    if bytes.len() > max {
        return Err(too_large(bytes.len() as u64));
    }
    Ok(bytes)
}

impl Drop for AppController {
    fn drop(&mut self) {
        self.stop_or_disconnect();
    }
}

/// Replace old numeric `audio_in` / `audio_out` settings with the matching device's
/// stable `"<name>, <host API>"` id, in memory only; the next save writes it to disk.
fn migrate_saved_audio_devices(s: &mut AppState) {
    use crate::audio_select::migrate_audio_setting;
    if let Some(id) = migrate_audio_setting(&s.config.audio_in, &s.audio_inputs) {
        s.config.audio_in = id;
    }
    if let Some(id) = migrate_audio_setting(&s.config.audio_out, &s.audio_outputs) {
        s.config.audio_out = id;
    }
}

/// Cap software-rendered (`llvmpipe` / WARP) UI repaint wakeups so CPU rasterizers stay cool
/// and leave ample CPU headroom for real-time 48 kHz audio/DSP on RDP, VMs, and older laptops.
pub const SOFTWARE_RENDERER_MAX_WAKE_FPS: u16 = 10;

/// Compute the minimum interval between telemetry-triggered UI repaint requests.
pub fn telemetry_wake_interval(waterfall_fps: u16, gpu_is_software: bool) -> Duration {
    let mut target_fps = waterfall_fps.clamp(5, 240);
    if gpu_is_software {
        target_fps = target_fps.min(SOFTWARE_RENDERER_MAX_WAKE_FPS);
    }
    // Slight 0.9x headroom so jittery socket arrivals don't skip every other frame.
    let nanos = (900_000_000u64) / u64::from(target_fps);
    Duration::from_nanos(nanos)
}

/// Coalesces rapid back-to-back telemetry frames (e.g. `FftRow` + `AudioMeter` during TX,
/// or socket burst reads) into at most one UI repaint per target frame interval.
pub struct TelemetryWakePacer {
    last_wake: Option<Instant>,
}

impl TelemetryWakePacer {
    pub fn new() -> Self {
        Self { last_wake: None }
    }

    pub fn should_wake(
        &mut self,
        now: Instant,
        waterfall_fps: u16,
        gpu_is_software: bool,
        urgent: bool,
    ) -> bool {
        if urgent {
            self.last_wake = Some(now);
            return true;
        }
        let min_dt = telemetry_wake_interval(waterfall_fps, gpu_is_software);
        let due = self
            .last_wake
            .map(|prev| now.saturating_duration_since(prev) >= min_dt)
            .unwrap_or(true);
        if due {
            self.last_wake = Some(now);
        }
        due
    }
}

impl Default for TelemetryWakePacer {
    fn default() -> Self {
        Self::new()
    }
}

/// fix11: serializes live Setup saves + daemon commands, newest edit wins (rapid edits can't land out of order).
static LIVE_SETTINGS_LOCK: Mutex<()> = Mutex::new(());
static LIVE_BUSY_SEQ: AtomicU64 = AtomicU64::new(0);
static LIVE_EXPIRE_SEQ: AtomicU64 = AtomicU64::new(0);
static LIVE_NARROW_SLOTS_SEQ: AtomicU64 = AtomicU64::new(0);
static LIVE_MONITOR_SEQ: AtomicU64 = AtomicU64::new(0);
static LIVE_CW_ID_SEQ: AtomicU64 = AtomicU64::new(0);
static LIVE_NARROW_ONLY_SEQ: AtomicU64 = AtomicU64::new(0);

/// fix11: write only the edited fields into the profile file as it is on disk (blocking file I/O; call it from
/// a worker thread, never with the state mutex held).
fn persist_settings_fields(
    profile: Option<&str>,
    fallback: &ClientConfig,
    edit: &dyn Fn(&mut ClientConfig),
) -> Result<PathBuf, std::io::Error> {
    let path = ClientConfig::config_path_for(profile);
    let mut to_save = if path.exists() { ClientConfig::load_profile(profile) } else { fallback.clone() };
    edit(&mut to_save);
    to_save.save_profile(profile)
}

/// Extract a 4- or 6-character Maidenhead grid locator (e.g. `CN85` or `CN85kb`) from a QSO/CQ
/// datagram payload so `Heard Stations` displays grids even before a micro-beacon arrives.
fn extract_maidenhead_grid(text: &str) -> Option<String> {
    for raw in text.split_whitespace().rev() {
        let tok = raw.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if tok.len() != 4 && tok.len() != 6 {
            continue;
        }
        let b = tok.as_bytes();
        let f0 = b[0].to_ascii_uppercase();
        let f1 = b[1].to_ascii_uppercase();
        if !(b'A'..=b'R').contains(&f0) || !(b'A'..=b'R').contains(&f1) {
            continue;
        }
        if !b[2].is_ascii_digit() || !b[3].is_ascii_digit() {
            continue;
        }
        // Explicitly exclude common QSO shorthand that happens to match `[A-R]{2}[0-9]{2}`.
        if tok.eq_ignore_ascii_case("RR73") {
            continue;
        }
        if tok.len() == 6 {
            let s4 = b[4].to_ascii_lowercase();
            let s5 = b[5].to_ascii_lowercase();
            if !(b'a'..=b'x').contains(&s4) || !(b'a'..=b'x').contains(&s5) {
                continue;
            }
            return Some(format!(
                "{}{}{}{}{}{}",
                f0 as char, f1 as char, b[2] as char, b[3] as char, s4 as char, s5 as char
            ));
        }
        return Some(format!(
            "{}{}{}{}",
            f0 as char, f1 as char, b[2] as char, b[3] as char
        ));
    }
    None
}

#[cfg(test)]
mod wake_pacer_tests {
    use super::*;

    #[test]
    fn coalesces_back_to_back_telemetry_frames() {
        let mut p = TelemetryWakePacer::new();
        let t0 = Instant::now();
        assert!(p.should_wake(t0, 60, false, false));
        // Back-to-back AudioMeter right after FftRow should coalesce into the same frame.
        assert!(!p.should_wake(t0 + Duration::from_millis(1), 60, false, false));
        // Urgent constellation/tag frame wakes immediately.
        assert!(p.should_wake(t0 + Duration::from_millis(2), 60, false, true));
        // Next frame due after ~15 ms at 60 Hz.
        assert!(!p.should_wake(t0 + Duration::from_millis(10), 60, false, false));
        assert!(p.should_wake(t0 + Duration::from_millis(18), 60, false, false));
    }

    #[test]
    fn caps_software_renderer_wake_rate() {
        let mut p = TelemetryWakePacer::new();
        let t0 = Instant::now();
        assert!(p.should_wake(t0, 60, true, false));
        // Even if configured for 60 Hz, software renderer caps wakes at 10 Hz (~90 ms).
        assert!(!p.should_wake(t0 + Duration::from_millis(45), 60, true, false));
        assert!(p.should_wake(t0 + Duration::from_millis(95), 60, true, false));
    }

    #[test]
    fn maidenhead_extraction_and_beacon_rx_grid_and_mode_formatting() {
        assert_eq!(extract_maidenhead_grid("CQ POTA DE NT7S-2 CN85"), Some("CN85".into()));
        assert_eq!(extract_maidenhead_grid("NT7S-1 DE NT7S-2 +14 cn85KB"), Some("CN85kb".into()));
        assert_eq!(extract_maidenhead_grid("NT7S-1 DE NT7S-2 RR73"), None);
        assert_eq!(extract_maidenhead_grid("HELLO WORLD"), None);

        let mut st = AppState::new(ClientConfig::default(), None);
        // Narrow G0 beacon with WIDE station capability populates 6-char grid and clearly distinguishes
        // the beacon's own 500 Hz mode from the station's `caps: WIDE` flag.
        st.apply_event(ServerEvent::BeaconRx {
            src: "NT7S-2".into(),
            grid: "CN85kb".into(),
            pwr_dbm: Some(40),
            caps: ohf_proto::beacon_caps::WIDE,
            caps_names: vec!["WIDE".into()],
            beacon_seq: 2,
            gear: "G0".into(),
            snr_db: Some(23.7),
            evm_db: Some(-14.2),
            carrier_hz: Some(600.0),
            rf_freq_hz: Some(14_115_000.0),
            delay_spread_ms: Some(0.0),
            coherence: Some(1.0),
        });
        let h = st.heard.get("NT7S-2").expect("heard entry from beacon");
        assert_eq!(h.grid, "CN85kb");
        let bcn_item = st.qso_feed.back().expect("beacon feed item");
        assert_eq!(bcn_item.text, "Beacon (500 Hz) CN85kb 40 dBm · caps: WIDE");

        // Subsequent 4-char QSO datagram from same square must not downgrade the 6-char grid.
        st.apply_event(ServerEvent::DgramRx {
            src: "NT7S-2".into(),
            dst: "CQ".into(),
            addressed_to_us: false,
            stream_id: StreamId::Qso as u8,
            seq: 100,
            gear: "N2".into(),
            snr_db: Some(25.0),
            evm_db: Some(-14.5),
            cfo_hz: Some(-10.6),
            carrier_hz: Some(600.0),
            rf_freq_hz: Some(14_115_000.0),
            delay_spread_ms: Some(0.0),
            coherence: Some(1.0),
            data_b64: B64.encode(b"CQ POTA DE NT7S-2 CN85"),
        });
        assert_eq!(st.heard.get("NT7S-2").unwrap().grid, "CN85kb");

        // A station heard ONLY via QSO datagram still gets its 4-char grid populated.
        st.apply_event(ServerEvent::DgramRx {
            src: "W7AW-1".into(),
            dst: "CQ".into(),
            addressed_to_us: false,
            stream_id: StreamId::Qso as u8,
            seq: 101,
            gear: "G2".into(),
            snr_db: Some(15.0),
            evm_db: Some(-13.0),
            cfo_hz: Some(0.0),
            carrier_hz: Some(1500.0),
            rf_freq_hz: Some(14_115_000.0),
            delay_spread_ms: Some(0.0),
            coherence: Some(1.0),
            data_b64: B64.encode(b"CQ POTA DE W7AW-1 CN87"),
        });
        assert_eq!(st.heard.get("W7AW-1").unwrap().grid, "CN87");
    }
}

#[cfg(test)]
mod rapid_qso_gear_tests {
    use super::*;

    #[test]
    fn narrow_session_or_off_center_slot_uses_rugged_n1_for_gui_and_tui() {
        let c = ohf_proto::USB_CARRIER_HZ;
        assert_eq!(rapid_qso_gear(false, c, "G2"), "G2");
        assert_eq!(rapid_qso_gear(false, c + 39.0, "G3"), "G3");
        assert_eq!(rapid_qso_gear(true, c, "G2"), NARROW_QSO_GEAR);
        for slot in ohf_proto::DEFAULT_NARROW_SLOTS_HZ {
            assert_eq!(rapid_qso_gear(false, slot, "G2"), "N1", "slot {slot} Hz must use N1");
            assert_eq!(rapid_qso_gear(true, slot, "G4"), "N1");
        }
    }

    #[test]
    fn band_change_queues_saved_tx_gain_push() {
        let mut cfg = ClientConfig {
            tx_gain: 0.40,
            ..Default::default()
        };
        cfg.set_tx_gain_for_band(Some("10m"), 0.10);
        cfg.set_tx_gain_for_band(Some("17m"), 0.05);
        let mut st = AppState::new(cfg, None);

        let mut ls: LinkStatus = serde_json::from_value(serde_json::json!({
            "callsign": "NT7S",
            "state": "IDLE",
            "peer": null,
            "session_id": 0,
            "last_disconnect_reason": null,
            "tx_gear": "G2",
            "tx_bps": 1800,
            "narrow_only": false,
            "narrow_locked": false,
            "unattended": false,
            "regulatory_blocks": 0,
            "channel_busy": false,
            "ignore_busy": false,
            "session_carrier_hz": 1500.0,
            "narrow_slots_hz": [],
            "monitor_dgrams": false,
            "dial_freq_hz": 21_165_000.0,
            "rx_snr_db": null,
            "rx_evm_db": null,
            "tx_check": { "state": "no_reports", "reports": 0 },
            "rx_cfo_hz": 0.0,
            "hum_freq_hz": 0.0,
            "delay_spread_ms": 0.0,
            "doppler_coherence": 1.0,
            "tx_queue_bytes": 0,
            "pending_dgrams": 0,
            "pending_beacons": 0,
            "heard_count": 0,
            "in_flight_seq": null,
            "in_flight_rv": null,
            "frames_tx": 0,
            "frames_rx": 0,
            "harq_repairs_tx": 0,
            "harq_repairs_rx": 0,
            "bytes_tx_app": 0,
            "bytes_rx_app": 0,
            "bytes_tx_wire": 0,
            "tx_gain": 0.40
        }))
        .unwrap();
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        assert_eq!(st.pending_band_tx_gain.take(), None);

        ls.dial_freq_hz = Some(28_110_000.0); // 10m -> saved 0.10
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        assert_eq!(st.pending_band_tx_gain.take(), Some(("10m".into(), 0.10)));
        assert_eq!(st.config.tx_gain, 0.10);

        // Staying on 10m does not re-queue a push.
        ls.tx_gain = Some(0.10);
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        assert_eq!(st.pending_band_tx_gain.take(), None);

        ls.dial_freq_hz = Some(18_095_000.0); // 17m -> saved 0.05
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls)));
        assert_eq!(st.pending_band_tx_gain.take(), Some(("17m".into(), 0.05)));
        assert_eq!(st.config.tx_gain, 0.05);
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[test]
    fn concurrent_start_or_connect_spawns_only_one_daemon() {
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;
        use std::sync::Barrier;

        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral test port");
        let port = listener.local_addr().unwrap().port();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_c = Arc::clone(&stop_srv);
        let srv_thread = thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            let mut held = Vec::new();
            while !stop_srv_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => held.push(stream),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let cfg = ClientConfig {
            daemon_mode: DaemonMode::ManagedLocal,
            ..Default::default()
        };
        let ctrl = Arc::new(AppController::new(cfg, Arc::new(|| {})));
        let spawns = Arc::new(AtomicUsize::new(0));
        let busy_observed = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(4));

        let mut handles = Vec::new();
        for _ in 0..4 {
            let c = Arc::clone(&ctrl);
            let sp = Arc::clone(&spawns);
            let bo = Arc::clone(&busy_observed);
            let bar = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                bar.wait();
                c.start_or_connect_with_spawner(|_cfg, _logs, _wake| {
                    sp.fetch_add(1, Ordering::SeqCst);
                    if c.is_lifecycle_busy() {
                        bo.store(true, Ordering::SeqCst);
                    }
                    thread::sleep(Duration::from_millis(150));
                    Ok((None, "127.0.0.1".to_owned(), port, 0))
                });
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(
            spawns.load(Ordering::SeqCst),
            1,
            "concurrent start_or_connect calls must spawn only one daemon"
        );
        assert!(
            busy_observed.load(Ordering::SeqCst),
            "lifecycle_busy must be true while starting"
        );
        assert!(
            !ctrl.is_lifecycle_busy(),
            "lifecycle_busy must clear after start completes"
        );
        assert!(
            !ctrl.state.lock().unwrap().lifecycle_busy,
            "AppState::lifecycle_busy must clear after start completes"
        );

        ctrl.stop_or_disconnect();
        stop_srv.store(true, Ordering::SeqCst);
        let _ = srv_thread.join();
    }
}
