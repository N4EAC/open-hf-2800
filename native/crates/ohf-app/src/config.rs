//! Persistent client & station configuration (`client.toml`).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use directories::ProjectDirs;
use ohf_proto::{
    DEFAULT_API_PORT, DEFAULT_KISS_PORT, DEFAULT_TELEMETRY_PORT, DEFAULT_WINLINK_CTRL_PORT,
    DEFAULT_WINLINK_DATA_PORT,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonMode {
    /// GUI spawns and supervises a local `ohf-modemd` / `ohf-daemon` child process.
    ManagedLocal,
    /// GUI connects to an already-running local or LAN daemon (`host:api_port`).
    Remote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PttKind {
    Vox,
    Flrig,
    Tci,
    TciAudio,
    Rigctld,
    Civ,
    Kenwood,
    Rts,
    Dtr,
}

impl PttKind {
    pub fn cli_name(self) -> &'static str {
        match self {
            Self::Vox => "vox",
            Self::Flrig => "flrig",
            Self::Tci => "tci",
            Self::TciAudio => "tci-audio",
            Self::Rigctld => "rigctld",
            Self::Civ => "civ",
            Self::Kenwood => "kenwood",
            Self::Rts => "rts",
            Self::Dtr => "dtr",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Vox => "VOX / SignaLink / External App (TCP 8300 PTT)",
            Self::Flrig => "FLRIG (XML-RPC)",
            Self::Tci => "TCI control (separate audio)",
            Self::TciAudio => "AetherSDR TCI audio + control",
            Self::Rigctld => "Hamlib rigctld",
            Self::Civ => "Icom CI-V Serial",
            Self::Kenwood => "Kenwood / Flex / Elecraft CAT",
            Self::Rts => "Serial RTS",
            Self::Dtr => "Serial DTR",
        }
    }
}

/// A one-click starting point for the managed rigctld fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RigctldPreset {
    pub label: &'static str,
    pub model: u32,
    pub rig_path: &'static str,
    pub serial_speed: u32,
}

pub const RIGCTLD_PRESETS: [RigctldPreset; 1] = [RigctldPreset {
    label: "FlexRadio SmartSDR CAT (TCP)",
    model: 2036,
    rig_path: "127.0.0.1:60000",
    serial_speed: 0,
}];

/// Hamlib's built-in test rigs (1 = Dummy, 6 = Dummy without VFO). Neither is a real radio.
pub fn is_hamlib_dummy_model(model: i64) -> bool {
    model == 1 || model == 6
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColormapKind {
    ClassicSdr,
    Viridis,
    Inferno,
    AmberMono,
}

impl ColormapKind {
    pub const ALL: [Self; 4] = [Self::ClassicSdr, Self::Viridis, Self::Inferno, Self::AmberMono];

    pub fn label(self) -> &'static str {
        match self {
            Self::ClassicSdr => "Classic SDR",
            Self::Viridis => "Viridis",
            Self::Inferno => "Inferno",
            Self::AmberMono => "Amber Mono",
        }
    }
}

/// How the `OHFD` payload `power_dbm` field is chosen on TX.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OhfdTxPowerMode {
    /// Derive from Station Setup `pwr_dbm` minus `ohfd_tx_backoff_db`, quantized to `OHFD_POWER_TABLE_DBM`.
    #[default]
    Auto,
    /// Transmit an explicit operator-chosen `ohfd_tx_power_dbm` (`-30..=+60 dBm`).
    Fixed,
    /// Omit TX power (`N/A` on the wire).
    Omit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ClientConfig {
    pub first_run_complete: bool,
    pub daemon_mode: DaemonMode,
    /// Optional explicit daemon binary path (auto-discovers `ohf-modemd` / `ohf-daemon` if empty).
    pub daemon_cmd: String,
    pub remote_host: String,
    pub remote_api_port: u16,
    pub remote_telemetry_port: u16,

    // Station identity
    pub callsign: String,
    pub grid: String,
    pub pwr_dbm: u8,
    pub beacon_interval_sec: f64,
    pub beacon_caps: u8,

    // Audio & rig
    pub audio_backend: String,
    pub audio_in: String,
    pub audio_out: String,
    pub tx_gain: f32,
    /// Per-band Digital TX Gain overrides (e.g. `"10m" -> 0.10`, `"17m" -> 0.05`).
    /// Falls back to `tx_gain` for bands without a saved override.
    #[serde(default)]
    pub tx_gain_by_band: BTreeMap<String, f32>,
    pub ptt_kind: PttKind,
    pub tci_host: String,
    pub tci_port: u16,
    pub tci_receiver: u8,
    pub flrig_host: String,
    pub flrig_port: u16,
    pub rigctld_host: String,
    pub rigctld_port: u16,
    /// Let the daemon start and stop the bundled `hamlib/rigctld` itself (off = use a rigctld you run).
    pub rigctld_managed: bool,
    /// Hamlib model for the managed rigctld (2036 = FlexRadio SmartSDR CAT).
    pub rigctld_model: u32,
    /// Rig path for the managed rigctld: COM port, /dev/tty*, or host:port (SmartSDR CAT TCP).
    pub rigctld_rig_path: String,
    /// Serial baud for the managed rigctld (0 = Hamlib default; unused for TCP rigs).
    pub rigctld_serial_speed: u32,
    /// BUSY detector sensitivity: "normal" (defaults) or "low" (+3 dB thresholds, 7-of-9 hops).
    #[serde(default = "default_busy_sensitivity")]
    pub busy_sensitivity: String,
    /// Advanced: extra dB added to the BUSY thresholds on top of the preset.
    #[serde(default)]
    pub busy_threshold_offset_db: f32,
    /// Auto-expire a pending transmission held by BUSY / TX Hold after this many seconds.
    /// `None` (key absent, blank in Setup, or 0) = never auto-expire. This is the default.
    #[serde(default)]
    pub tx_expire_sec: Option<f32>,
    pub serial_port: String,
    pub civ_port: String,
    pub civ_baud: u32,
    pub civ_addr: String,
    pub kenwood_port: String,
    pub kenwood_baud: u32,
    pub kenwood_ptt_mode: String,
    pub kenwood_ptt_port: String,
    pub manual_freq_hz: f64,

    // Mode & protocol
    pub initial_gear: String,
    pub max_gear: String,
    pub narrow_only: bool,
    pub narrow_slots_enabled: bool,
    pub monitor_dgrams: bool,
    /// Send raised-cosine audio CW ID (<=20 WPM) after QSO disconnect and on 10-min periodic ID expiry.
    #[serde(default = "default_true")]
    pub cw_id_enabled: bool,
    /// Active regional bandplan & regulatory profile ID (e.g. `us-fcc`, `uk-rsgb`, `iaru-r1`).
    #[serde(default = "default_bandplan_profile_id")]
    pub bandplan_profile_id: String,
    /// Hard-enforce voluntary `bandplan` segment bandwidth limits in addition to statutory `legal` rules.
    #[serde(default)]
    pub enforce_bandplan: bool,
    /// Automatically switch session narrow/wide mode when picking a calling preset marked Narrow/Wide.
    #[serde(default = "default_true")]
    pub auto_narrow_on_preset: bool,
    /// Talkgroups (`#PNWNET`, etc.) to auto-join when starting the managed daemon.
    #[serde(default)]
    pub default_talkgroups: Vec<String>,
    /// Allow auto-accepting clean same-band coordinated CAT QSY shifts (<= 25 kHz) during 1-to-1 sessions.
    #[serde(default = "default_true")]
    pub qsy_auto_same_band: bool,
    /// Antenna/ATU band whitelist (e.g. `["40m", "20m"]`) allowed to auto-accept cross-band coordinated QSY.
    #[serde(default)]
    pub qsy_auto_bands: Vec<String>,

    // Winlink / KISS / Inbox / Logs
    pub winlink_enabled: bool,
    pub winlink_ctrl_port: u16,
    pub winlink_data_port: u16,
    /// Optional advertised VARA HF version override for the TNC `VERSION` reply (blank = built-in default `4.9.3`).
    #[serde(default)]
    pub tnc_vara_version: String,
    pub kiss_enabled: bool,
    pub kiss_port: u16,
    pub rx_dir: String,
    pub log_dir: String,
    pub save_failed_wavs: bool,
    /// Maximum number of failed-burst WAV snippets saved per daemon session (`0` = unlimited).
    #[serde(default = "default_max_failed_wavs")]
    pub max_failed_wavs: usize,
    pub adif_log_path: String,

    // QSL card templates & station card defaults
    pub qsl_templates_dir: String,
    pub qsl_sent_dir: String,
    pub qsl_selected_template: String,
    pub qsl_operator: String,
    pub qsl_qth: String,
    pub qsl_url: String,
    pub qsl_rig: String,
    pub qsl_pwr: String,
    pub qsl_ant: String,
    pub qsl_remarks: String,
    pub qsl_card_prefix: String,
    pub qsl_card_counter: u32,
    pub qsl_tnx: bool,

    // Auto-CQ defaults
    pub auto_cq_interval_sec: u32,
    pub auto_cq_timeout_min: u32,
    pub auto_cq_stop_on_reply: bool,

    // High-refresh SDR display settings
    pub waterfall_fps: u16,
    pub ref_level_db: f32,
    pub dyn_range_db: f32,
    pub colormap: ColormapKind,
    pub spectrum_avg: f32,
    pub peak_hold: bool,

    // In-app software update checks (GitHub Releases)
    pub auto_check_updates: bool,
    pub update_include_prereleases: bool,

    // Opt-in PSKReporter spotting & monitor presence (default OFF)
    #[serde(default)]
    pub pskreporter_enabled: bool,
    #[serde(default)]
    pub pskreporter_antenna: String,
    #[serde(default)]
    pub pskreporter_rig: String,
    #[serde(default = "default_pskreporter_host")]
    pub pskreporter_host: String,
    #[serde(default = "default_pskreporter_port")]
    pub pskreporter_port: u16,
    #[serde(default = "default_pskreporter_mode")]
    pub pskreporter_mode: String,
    #[serde(default)]
    pub pskreporter_include_hdr_only: bool,
    /// Editable Rapid QSO CQ template (supports `{CALL}` and `{GRID}` placeholders, or literal text).
    #[serde(default = "default_rapid_qso_cq")]
    pub rapid_qso_cq: String,
    /// Parallel Deep-SNR `OHFD30/60/120` receiver (on by default at 2600 Hz, clear of slots 1-4).
    #[serde(default = "default_true")]
    pub ohfd_enabled: bool,
    /// Center frequency (Hz) of the 200 Hz Deep-SNR `OHFD` sub-band (default `2600.0`).
    #[serde(default = "default_ohfd_center_hz")]
    pub ohfd_center_hz: f32,
    /// OHFD-only TX audio drive backoff in dB (`0.0..=30.0`, default `10.0` = `-10 dB` = 1/10 power).
    /// Applied on top of per-band `tx_gain` without modifying normal OFDM TX drive.
    #[serde(default = "default_ohfd_tx_backoff_db")]
    pub ohfd_tx_backoff_db: f32,
    /// How the `OHFD` payload `power_dbm` field is selected (`auto`, `fixed`, or `omit`).
    #[serde(default)]
    pub ohfd_tx_power_mode: OhfdTxPowerMode,
    /// Explicit `OHFD` payload power in dBm (`-30..=+60`, used when `ohfd_tx_power_mode == Fixed`).
    #[serde(default = "default_ohfd_tx_power_dbm")]
    pub ohfd_tx_power_dbm: i8,
    /// Opt-in APRS-IS iGate upload (requires `OHF_APRS_PASSCODE` env var; never stored on disk).
    #[serde(default)]
    pub aprs_igate_enabled: bool,
    /// APRS-IS server host (default `rotate.aprs2.net`).
    #[serde(default = "default_aprs_host")]
    pub aprs_host: String,
    /// APRS-IS server port (default `14580`).
    #[serde(default = "default_aprs_port")]
    pub aprs_port: u16,
    /// Opt-in SondeHub Amateur telemetry upload for schema 1 (`OHFD` balloon) frames.
    #[serde(default)]
    pub sondehub_enabled: bool,
    /// Opt-in forwarding of `OHFD30/60/120` decodes to the PSKReporter IPFIX worker.
    #[serde(default)]
    pub pskreporter_ohfd_enabled: bool,
}

impl Default for ClientConfig {
    fn default() -> Self {
        let base_data = ProjectDirs::from("org", "open-hf-2800", "open-hf-2800")
            .map(|p| p.data_local_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            first_run_complete: false,
            daemon_mode: DaemonMode::ManagedLocal,
            daemon_cmd: String::new(),
            remote_host: "127.0.0.1".into(),
            remote_api_port: DEFAULT_API_PORT,
            remote_telemetry_port: DEFAULT_TELEMETRY_PORT,
            callsign: "N0CALL".into(),
            grid: String::new(),
            pwr_dbm: 40,
            beacon_interval_sec: 0.0,
            beacon_caps: ohf_proto::beacon_caps::WIDE,
            audio_backend: "sounddevice".into(),
            audio_in: String::new(),
            audio_out: String::new(),
            tx_gain: 0.50,
            tx_gain_by_band: BTreeMap::new(),
            ptt_kind: PttKind::Vox,
            tci_host: "127.0.0.1".into(),
            tci_port: 40001,
            tci_receiver: 0,
            flrig_host: "127.0.0.1".into(),
            flrig_port: 12345,
            rigctld_host: "127.0.0.1".into(),
            rigctld_port: 4532,
            rigctld_managed: false,
            rigctld_model: RIGCTLD_PRESETS[0].model,
            rigctld_rig_path: RIGCTLD_PRESETS[0].rig_path.into(),
            rigctld_serial_speed: 0,
            busy_sensitivity: default_busy_sensitivity(),
            busy_threshold_offset_db: 0.0,
            tx_expire_sec: None,
            serial_port: "/dev/ttyUSB0".into(),
            civ_port: if cfg!(windows) { "COM3".into() } else { "/dev/ttyUSB0".into() },
            civ_baud: 19200,
            civ_addr: "0x94".into(),
            kenwood_port: if cfg!(windows) { "COM3".into() } else { "/dev/ttyUSB0".into() },
            kenwood_baud: 38400,
            kenwood_ptt_mode: "cat".into(),
            kenwood_ptt_port: String::new(),
            manual_freq_hz: 14_145_000.0,
            initial_gear: "G2".into(),
            max_gear: "G7".into(),
            narrow_only: false,
            narrow_slots_enabled: false,
            monitor_dgrams: true,
            cw_id_enabled: true,
            bandplan_profile_id: default_bandplan_profile_id(),
            enforce_bandplan: false,
            auto_narrow_on_preset: true,
            default_talkgroups: Vec::new(),
            qsy_auto_same_band: true,
            qsy_auto_bands: Vec::new(),
            winlink_enabled: true,
            winlink_ctrl_port: DEFAULT_WINLINK_CTRL_PORT,
            winlink_data_port: DEFAULT_WINLINK_DATA_PORT,
            tnc_vara_version: String::new(),
            kiss_enabled: false,
            kiss_port: DEFAULT_KISS_PORT,
            rx_dir: base_data.join("inbox").to_string_lossy().into_owned(),
            log_dir: base_data.join("logs").to_string_lossy().into_owned(),
            save_failed_wavs: true,
            max_failed_wavs: DEFAULT_MAX_FAILED_WAVS,
            adif_log_path: base_data.join("ohf_qso_log.adi").to_string_lossy().into_owned(),
            qsl_templates_dir: base_data.join("qsl_templates").to_string_lossy().into_owned(),
            qsl_sent_dir: base_data.join("qsl_sent").to_string_lossy().into_owned(),
            qsl_selected_template: "default_open_hf_2800.txt".into(),
            qsl_operator: String::new(),
            qsl_qth: String::new(),
            qsl_url: String::new(),
            qsl_rig: String::new(),
            qsl_pwr: String::new(),
            qsl_ant: String::new(),
            qsl_remarks: "Thanks for the QSO on open-hf-2800! 73!".into(),
            qsl_card_prefix: "BETA".into(),
            qsl_card_counter: 1,
            qsl_tnx: false,
            auto_cq_interval_sec: 45,
            auto_cq_timeout_min: 30,
            auto_cq_stop_on_reply: true,
            waterfall_fps: 30,
            ref_level_db: -5.0,
            dyn_range_db: 95.0,
            colormap: ColormapKind::ClassicSdr,
            spectrum_avg: 0.35,
            peak_hold: true,
            auto_check_updates: true,
            update_include_prereleases: crate::updater::default_include_prereleases(),
            pskreporter_enabled: false,
            pskreporter_antenna: String::new(),
            pskreporter_rig: String::new(),
            pskreporter_host: default_pskreporter_host(),
            pskreporter_port: default_pskreporter_port(),
            pskreporter_mode: default_pskreporter_mode(),
            pskreporter_include_hdr_only: false,
            rapid_qso_cq: default_rapid_qso_cq(),
            ohfd_enabled: true,
            ohfd_center_hz: default_ohfd_center_hz(),
            ohfd_tx_backoff_db: default_ohfd_tx_backoff_db(),
            ohfd_tx_power_mode: OhfdTxPowerMode::Auto,
            ohfd_tx_power_dbm: default_ohfd_tx_power_dbm(),
            aprs_igate_enabled: false,
            aprs_host: default_aprs_host(),
            aprs_port: default_aprs_port(),
            sondehub_enabled: false,
            pskreporter_ohfd_enabled: false,
        }
    }
}

fn sanitize_profile(name: &str) -> String {
    name.trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect()
}

fn default_busy_sensitivity() -> String {
    "normal".to_string()
}
fn default_true() -> bool {
    true
}

/// Default maximum number of failed-burst WAV snippets saved per daemon session (`0` = unlimited).
pub const DEFAULT_MAX_FAILED_WAVS: usize = 100;

fn default_max_failed_wavs() -> usize {
    DEFAULT_MAX_FAILED_WAVS
}
fn default_ohfd_center_hz() -> f32 {
    ohf_proto::OHFD_DEFAULT_CENTER_HZ
}
fn default_ohfd_tx_backoff_db() -> f32 {
    ohf_proto::OHFD_DEFAULT_TX_BACKOFF_DB
}
fn default_ohfd_tx_power_dbm() -> i8 {
    37
}

pub const DEFAULT_APRS_HOST: &str = "rotate.aprs2.net";
pub const DEFAULT_APRS_PORT: u16 = 14580;

fn default_aprs_host() -> String {
    DEFAULT_APRS_HOST.to_owned()
}
fn default_aprs_port() -> u16 {
    DEFAULT_APRS_PORT
}

/// The APRS-IS passcode lives only in the *daemon's* environment (`OHF_APRS_PASSCODE`, e.g. in
/// `modemd.env` for systemd) or its `--aprs-passcode`, so the client must not check its own
/// environment: it can differ (remote daemon, systemd unit, desktop launcher). This reads the
/// daemon-reported `LinkStatus::igate_aprs_passcode_set` instead and is shared by GUI and TUI.
/// Returns `(short label, is_problem)`.
pub fn aprs_passcode_status(
    daemon_passcode_set: Option<bool>,
    aprs_igate_enabled: bool,
) -> (&'static str, bool) {
    match daemon_passcode_set {
        Some(true) => ("set in the daemon environment", false),
        Some(false) => ("MISSING: set OHF_APRS_PASSCODE for ohf-modemd", true),
        None if aprs_igate_enabled => ("unknown until the modem restarts with APRS-IS on", false),
        None => ("not used (APRS-IS off)", false),
    }
}

fn default_bandplan_profile_id() -> String {
    ohf_proto::DEFAULT_PROFILE_ID.to_owned()
}

pub const DEFAULT_PSKREPORTER_HOST: &str = ohf_proto::pskreporter::DEFAULT_HOST;
pub const DEFAULT_PSKREPORTER_PORT: u16 = ohf_proto::pskreporter::DEFAULT_PORT;
pub const DEFAULT_PSKREPORTER_MODE: &str = "";
pub const DEFAULT_RAPID_QSO_CQ: &str = "CQ DE {CALL} {GRID}";

fn default_rapid_qso_cq() -> String {
    DEFAULT_RAPID_QSO_CQ.to_owned()
}

fn default_pskreporter_host() -> String {
    DEFAULT_PSKREPORTER_HOST.to_owned()
}

fn default_pskreporter_port() -> u16 {
    DEFAULT_PSKREPORTER_PORT
}

fn default_pskreporter_mode() -> String {
    DEFAULT_PSKREPORTER_MODE.to_owned()
}

/// Longest auto-expire accepted in Setup (24 hours).
pub const TX_EXPIRE_MAX_SEC: f32 = 86_400.0;
/// Shortest accepted auto-expire. Anything smaller would print as `--tx-expire-sec 0.0` (= never).
pub const TX_EXPIRE_MIN_SEC: f32 = 1.0;

/// Parse the Setup "Auto-expire pending TX (seconds)" field.
///
/// Blank or 0 -> `Ok(None)` (never auto-expire). A positive number of seconds -> `Ok(Some(secs))`.
/// Anything else (text, negative, NaN/inf, over 24 h) is rejected with a short message for the operator.
pub fn parse_tx_expire_input(raw: &str) -> Result<Option<f32>, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(None);
    }
    let numeric = t.strip_prefix('-').unwrap_or(t);
    if numeric.is_empty() || !numeric.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return Err("Enter a number of seconds, or leave blank for no expiry.".into());
    }
    let v: f32 = t
        .parse()
        .map_err(|_| "Enter a number of seconds, or leave blank for no expiry.".to_string())?;
    if !v.is_finite() {
        return Err("Enter a number of seconds, or leave blank for no expiry.".into());
    }
    if v < 0.0 {
        return Err("Seconds can't be negative. Leave blank (or 0) for no expiry.".into());
    }
    if v == 0.0 {
        return Ok(None);
    }
    if v < TX_EXPIRE_MIN_SEC {
        return Err("Too short: use at least 1 second, or leave blank for no expiry.".into());
    }
    if v > TX_EXPIRE_MAX_SEC {
        return Err("Too long: the limit is 86400 seconds (24 h). Leave blank for no expiry.".into());
    }
    Ok(Some(v))
}

pub const MAX_DEFAULT_TALKGROUPS: usize = 8;

/// Parse a comma- or whitespace-separated list of `#TALKGROUP` names for Setup.
///
/// Blank input -> `Ok(vec![])`. Each token is normalized with a leading `#` and uppercase,
/// validated against the L2 broadcast talkgroup rules (1..=10 chars in `[0-9A-Z/]`, not a
/// reserved broadcast call like `CQ`/`QST`/`ALL`), deduplicated, and capped at
/// [`MAX_DEFAULT_TALKGROUPS`].
pub fn parse_default_talkgroups_input(raw: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for tok in raw.split(|c: char| c == ',' || c.is_whitespace()) {
        let t = tok.trim();
        if t.is_empty() {
            continue;
        }
        let body = t.strip_prefix('#').unwrap_or(t).trim().to_ascii_uppercase();
        if body.is_empty() || body.len() > 10 {
            return Err(format!(
                "Invalid talkgroup {t:?}: use 1-10 characters (A-Z, 0-9, /), e.g. #PNWNET."
            ));
        }
        if !body
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '/')
        {
            return Err(format!(
                "Invalid talkgroup {t:?}: only A-Z, 0-9, and '/' are allowed."
            ));
        }
        if matches!(
            body.as_str(),
            "CQ" | "QST" | "ALL" | "ID" | "BEACON" | "TEST"
        ) {
            return Err(format!(
                "Invalid talkgroup {t:?}: '{body}' is a reserved broadcast address."
            ));
        }
        let norm = format!("#{body}");
        if !out.contains(&norm) {
            if out.len() >= MAX_DEFAULT_TALKGROUPS {
                return Err(format!(
                    "Too many auto-join talkgroups (max {MAX_DEFAULT_TALKGROUPS})."
                ));
            }
            out.push(norm);
        }
    }
    Ok(out)
}

/// Format saved `default_talkgroups` for the Setup input field.
pub fn format_default_talkgroups(groups: &[String]) -> String {
    groups.join(", ")
}

pub const VALID_QSY_AUTO_BANDS: [&str; 12] = [
    "160m", "80m", "60m", "40m", "30m", "20m", "17m", "15m", "12m", "10m", "6m", "4m",
];

/// Parse a comma- or whitespace-separated `auto_bands` antenna/ATU whitelist for Setup.
pub fn parse_auto_bands_input(raw: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for tok in raw.split(|c: char| c == ',' || c.is_whitespace()) {
        let low = tok.trim().to_ascii_lowercase();
        if low.is_empty() {
            continue;
        }
        if !VALID_QSY_AUTO_BANDS.contains(&low.as_str()) {
            return Err(format!(
                "Invalid band {tok:?} (valid: {}).",
                VALID_QSY_AUTO_BANDS.join(", ")
            ));
        }
        if !out.contains(&low) {
            out.push(low);
        }
    }
    Ok(out)
}

/// Format saved `qsy_auto_bands` for Setup.
pub fn format_auto_bands(bands: &[String]) -> String {
    bands.join(", ")
}

/// Text for the Setup field: empty for "never expire", else the seconds without a trailing `.0`.
pub fn format_tx_expire_input(v: Option<f32>) -> String {
    match v {
        Some(s) if s.is_finite() && s > 0.0 => {
            if (s - s.round()).abs() < 1e-4 {
                format!("{}", s.round() as u64)
            } else {
                format!("{s}")
            }
        }
        _ => String::new(),
    }
}

impl ClientConfig {
    /// Normalize a band label (`"40m|narrow"` -> `"40m"`, `" 15M "` -> `"15m"`).
    pub fn normalize_tx_gain_band(band: &str) -> Option<String> {
        let base = band.split('|').next().unwrap_or("").trim().to_ascii_lowercase();
        if base.is_empty() || base == "?" || base == "unknown" {
            None
        } else {
            Some(base)
        }
    }

    /// Return the saved per-band `tx_gain` override for `band`, if one exists and is finite.
    pub fn saved_tx_gain_for_band(&self, band: &str) -> Option<f32> {
        let key = Self::normalize_tx_gain_band(band)?;
        self.tx_gain_by_band
            .get(&key)
            .copied()
            .filter(|g| g.is_finite())
            .map(|g| g.clamp(0.05, 5.0))
    }

    /// Return the effective Digital TX Gain for `band` (saved per-band override or global `tx_gain`).
    pub fn effective_tx_gain_for_band(&self, band: Option<&str>) -> f32 {
        band.and_then(|b| self.saved_tx_gain_for_band(b))
            .unwrap_or(self.tx_gain)
            .clamp(0.05, 5.0)
    }

    /// Save Digital TX Gain for `band` (and update global `tx_gain` as the active fallback).
    pub fn set_tx_gain_for_band(&mut self, band: Option<&str>, gain: f32) -> f32 {
        let clamped = if gain.is_finite() {
            gain.clamp(0.05, 5.0)
        } else {
            return self.tx_gain.clamp(0.05, 5.0);
        };
        self.tx_gain = clamped;
        if let Some(key) = band.and_then(Self::normalize_tx_gain_band) {
            self.tx_gain_by_band.insert(key, clamped);
        }
        clamped
    }

    /// Clamped OHFD-only TX audio backoff in dB (`0.0..=30.0`), normalizing `-0.0` to `0.0`.
    pub fn ohfd_tx_backoff_db_clamped(&self) -> f32 {
        let v = if self.ohfd_tx_backoff_db.is_finite() {
            self.ohfd_tx_backoff_db
                .clamp(0.0, ohf_proto::OHFD_MAX_TX_BACKOFF_DB)
        } else {
            ohf_proto::OHFD_DEFAULT_TX_BACKOFF_DB
        };
        if v == 0.0 { 0.0 } else { v }
    }

    /// Estimated OHFD RF output power in dBm assuming Station Setup `pwr_dbm` at `0 dB` drive
    /// and linear SSB-DATA audio scaling (`pwr_dbm - ohfd_tx_backoff_db`).
    pub fn estimated_ohfd_tx_dbm(&self) -> f64 {
        (self.pwr_dbm.min(60) as f64) - (self.ohfd_tx_backoff_db_clamped() as f64)
    }

    /// Estimated OHFD RF output power in watts derived from `pwr_dbm` and `ohfd_tx_backoff_db`.
    pub fn estimated_ohfd_tx_watts(&self) -> f64 {
        ohf_proto::dbm_to_watts(self.estimated_ohfd_tx_dbm())
    }

    /// Quantized OHFD wire `power_dbm` (`OHFD_POWER_TABLE_DBM`) corresponding to the estimated drive.
    pub fn auto_ohfd_tx_power_dbm(&self) -> i8 {
        let est = self.estimated_ohfd_tx_dbm().round().clamp(-30.0, 60.0) as i8;
        ohf_proto::quantize_ohfd_power_dbm(est)
    }

    /// Effective `power_dbm` placed into outgoing OHFD frames (`None` = N/A).
    pub fn effective_ohfd_tx_power_dbm(&self) -> Option<i8> {
        match self.ohfd_tx_power_mode {
            OhfdTxPowerMode::Auto => Some(self.auto_ohfd_tx_power_dbm()),
            OhfdTxPowerMode::Fixed => Some(ohf_proto::quantize_ohfd_power_dbm(
                self.ohfd_tx_power_dbm.clamp(-30, 60),
            )),
            OhfdTxPowerMode::Omit => None,
        }
    }

    /// Effective PSKReporter antenna description (`pskreporter_antenna`, falling back to `qsl_ant`),
    /// sanitized of control characters and newlines.
    pub fn effective_pskreporter_antenna(&self) -> String {
        let a = ohf_proto::pskreporter::sanitize_text_field(&self.pskreporter_antenna);
        if !a.is_empty() {
            a
        } else {
            ohf_proto::pskreporter::sanitize_text_field(&self.qsl_ant)
        }
    }

    /// Display name of the radio preset the operator actually selected.
    ///
    /// Matches only while PTT is managed `rigctld` and the model, rig path, and baud
    /// equal a [`RIGCTLD_PRESETS`] entry. Default model numbers on a VOX config are not a selection.
    pub fn selected_rigctld_preset_label(&self) -> Option<&'static str> {
        if self.ptt_kind != PttKind::Rigctld || !self.rigctld_managed {
            return None;
        }
        let path = self.rigctld_rig_path.trim();
        RIGCTLD_PRESETS
            .iter()
            .find(|p| {
                p.model == self.rigctld_model
                    && p.rig_path == path
                    && p.serial_speed == self.rigctld_serial_speed
            })
            .map(|p| p.label)
    }

    /// Effective PSKReporter rig description, sanitized of control characters and newlines.
    ///
    /// Uses `pskreporter_rig` when set. Otherwise the selected radio preset's display
    /// name, then `qsl_rig`. Empty when none of those are set.
    pub fn effective_pskreporter_rig(&self) -> String {
        let r = ohf_proto::pskreporter::sanitize_text_field(&self.pskreporter_rig);
        if !r.is_empty() {
            return r;
        }
        if let Some(label) = self.selected_rigctld_preset_label() {
            return label.to_owned();
        }
        ohf_proto::pskreporter::sanitize_text_field(&self.qsl_rig)
    }

    /// Effective PSKReporter UDP collector hostname, sanitized of control characters and newlines.
    pub fn effective_pskreporter_host(&self) -> String {
        let h = ohf_proto::pskreporter::sanitize_text_field(&self.pskreporter_host);
        if !h.is_empty() {
            h
        } else {
            DEFAULT_PSKREPORTER_HOST.to_owned()
        }
    }

    /// Effective PSKReporter UDP collector port.
    pub fn effective_pskreporter_port(&self) -> u16 {
        if self.pskreporter_port > 0 {
            self.pskreporter_port
        } else {
            DEFAULT_PSKREPORTER_PORT
        }
    }

    /// Effective PSKReporter mode override (empty = per-spot mode, `OHF2800`/`OHF500`).
    pub fn effective_pskreporter_mode(&self) -> String {
        ohf_proto::pskreporter::sanitize_text_field(&self.pskreporter_mode)
    }

    /// Whether the supervised daemon gets its dial frequency from CAT (so `--freq-hz` is not
    /// passed). The simulated UDP backend never uses CAT.
    pub fn uses_cat_dial_freq(&self) -> bool {
        self.ptt_kind == PttKind::TciAudio
            || (matches!(
                self.ptt_kind,
                PttKind::Tci | PttKind::Flrig | PttKind::Rigctld | PttKind::Civ | PttKind::Kenwood
            ) && !self.audio_backend.trim().eq_ignore_ascii_case("udp"))
    }

    /// Warning when the saved PSKReporter toggle disagrees with how the running daemon was started
    /// (`LinkStatus.pskreporter_active`). `None` when they agree, when the daemon does not say, or
    /// in Remote mode, where local Setup cannot restart the daemon (see
    /// [`Self::pskreporter_setup_warnings`]). Reporting that is enabled but skipped or paused (no
    /// grid, bad callsign, simulated UDP backend with a live target) is not a mismatch: the setup
    /// warnings explain those and a restart would not change them.
    pub fn pskreporter_running_mismatch_warning(
        &self,
        running_enabled: Option<bool>,
    ) -> Option<&'static str> {
        let running = running_enabled?;
        if self.daemon_mode == DaemonMode::Remote {
            return None;
        }
        let host = self.effective_pskreporter_host();
        let expected_running = self.pskreporter_enabled
            && !ohf_proto::pskreporter::udp_backend_blocks_live_reporting(
                &self.audio_backend,
                &host,
                self.effective_pskreporter_port(),
            );
        if running == expected_running {
            return None;
        }
        Some(if expected_running {
            "PSKReporter setting is ON, but the running modem was started without it \u{2014} restart the modem to start spotting."
        } else {
            "PSKReporter setting is OFF, but the running modem is still reporting \u{2014} restart the modem to stop spotting."
        })
    }

    /// Why PSKReporter would send nothing with this config (empty when it is off or ready).
    /// Shared by the GUI and TUI Setup tabs.
    pub fn pskreporter_setup_warnings(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if !self.pskreporter_enabled {
            return out;
        }
        if self.daemon_mode == DaemonMode::Remote {
            out.push("Remote daemon mode: configure PSKReporter on the remote host (--pskreporter / modemd.env); local Setup settings do not change a remote daemon.");
            return out;
        }
        if ohf_proto::pskreporter::normalized_station_callsign(&self.callsign).is_none() {
            out.push("Set a valid station callsign — PSKReporter pauses without one.");
        }
        if ohf_proto::pskreporter::normalize_grid(&self.grid).is_empty() {
            out.push("Set a valid Maidenhead grid (e.g. CN85 or CN85kc) — PSKReporter pauses without it.");
        }
        if !self.uses_cat_dial_freq()
            && !(self.manual_freq_hz.is_finite() && self.manual_freq_hz > 0.0)
        {
            out.push("PSKReporter needs CAT or a manual dial frequency to report spots.");
        }
        let host = self.effective_pskreporter_host();
        if ohf_proto::pskreporter::udp_backend_blocks_live_reporting(
            &self.audio_backend,
            &host,
            self.effective_pskreporter_port(),
        ) {
            out.push("Simulated UDP backend: live reporting is skipped (use a loopback host to test).");
        }
        out
    }

    /// Auto-expire for pending TX in seconds, or `None` = never. Zero, negative and non-finite values count as never.
    pub fn effective_tx_expire_sec(&self) -> Option<f32> {
        // A hand-edited client.toml may hold a tiny positive value; never let it round to "0.0" (never).
        self.tx_expire_sec
            .filter(|s| s.is_finite() && *s > 0.0)
            .map(|s| s.clamp(TX_EXPIRE_MIN_SEC, TX_EXPIRE_MAX_SEC))
    }

    pub fn default_for_profile(profile: Option<&str>) -> Self {
        let mut cfg = Self::default();
        if let Some(raw) = profile {
            let p = sanitize_profile(raw);
            if !p.is_empty() {
                let base_data = ProjectDirs::from("org", "open-hf-2800", "open-hf-2800")
                    .map(|d| d.data_local_dir().to_path_buf())
                    .unwrap_or_else(|| PathBuf::from("."));
                cfg.winlink_enabled = false;
                cfg.rx_dir = base_data.join(format!("inbox_{p}")).to_string_lossy().into_owned();
                cfg.log_dir = base_data.join(format!("logs_{p}")).to_string_lossy().into_owned();
            }
        }
        cfg
    }

    pub fn config_path() -> PathBuf {
        Self::config_path_for(None)
    }

    pub fn config_path_for(profile: Option<&str>) -> PathBuf {
        let fname = match profile.map(sanitize_profile) {
            Some(p) if !p.is_empty() => format!("client_{p}.toml"),
            _ => "client.toml".to_owned(),
        };
        if let Some(dirs) = ProjectDirs::from("org", "open-hf-2800", "open-hf-2800") {
            dirs.config_dir().join(fname)
        } else {
            PathBuf::from(fname)
        }
    }

    pub fn load() -> Self {
        Self::load_profile(None)
    }

    pub fn load_profile(profile: Option<&str>) -> Self {
        let path = Self::config_path_for(profile);
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(cfg) = toml::from_str::<Self>(&raw) {
                return cfg;
            }
        }
        Self::default_for_profile(profile)
    }

    pub fn save(&self) -> Result<PathBuf, std::io::Error> {
        self.save_profile(None)
    }

    pub fn save_profile(&self, profile: Option<&str>) -> Result<PathBuf, std::io::Error> {
        let path = Self::config_path_for(profile);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = toml::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        fs::write(&path, body)?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {

    /// PR #87 review: the passcode badge must reflect what the *daemon* reports, not this
    /// client's environment (which differs for systemd, remote, or desktop-launched daemons).
    #[test]
    fn aprs_passcode_status_uses_daemon_report_not_client_env() {
        let (txt, problem) = aprs_passcode_status(Some(false), true);
        assert!(problem && txt.contains("MISSING"), "{txt}");
        assert!(!aprs_passcode_status(Some(true), true).1);
        let (txt, problem) = aprs_passcode_status(None, true);
        assert!(!problem && txt.contains("unknown"), "{txt}");
        assert!(!aprs_passcode_status(None, false).1);
    }

    use super::*;

    #[test]
    fn old_client_toml_without_new_fields_still_loads() {
        let raw = "ptt_kind = \"rigctld\"\naudio_in = \"13\"\naudio_out = \"51\"\nrigctld_port = 4532\n";
        let cfg: ClientConfig = toml::from_str(raw).unwrap();
        assert_eq!(cfg.audio_in, "13");
        assert!(!cfg.rigctld_managed, "managed rigctld must stay opt-in for existing setups");
        assert_eq!(cfg.rigctld_model, 2036);
        assert_eq!(cfg.rigctld_rig_path, "127.0.0.1:60000");
        assert!(cfg.cw_id_enabled, "CW ID should default to enabled on existing configs too");
    }

    #[test]
    fn fresh_defaults_favor_low_cpu_shack_pcs() {
        let cfg = ClientConfig::default();
        assert_eq!(cfg.waterfall_fps, 30);
        assert!(!cfg.narrow_slots_enabled);
        assert!(cfg.cw_id_enabled);
    }

    #[test]
    fn tx_expire_defaults_to_never_for_new_and_existing_configs() {
        assert_eq!(ClientConfig::default().tx_expire_sec, None);
        assert_eq!(ClientConfig::default().effective_tx_expire_sec(), None);
        let old: ClientConfig = toml::from_str("callsign = \"K5PO\"\n").unwrap();
        assert_eq!(old.effective_tx_expire_sec(), None);
        // fix3/fix4 wrote the old hard-coded 30 s under another key; it must not carry over.
        let fix4: ClientConfig = toml::from_str("callsign = \"K5PO\"\nbusy_hold_timeout_sec = 30.0\n").unwrap();
        assert_eq!(fix4.effective_tx_expire_sec(), None);
    }

    #[test]
    fn tx_expire_round_trips_through_toml() {
        let mut cfg = ClientConfig::default();
        let blank = toml::to_string_pretty(&cfg).unwrap();
        assert!(!blank.contains("tx_expire_sec"), "unset must stay out of client.toml:\n{blank}");
        let back: ClientConfig = toml::from_str(&blank).unwrap();
        assert_eq!(back.tx_expire_sec, None);

        cfg.tx_expire_sec = Some(90.0);
        let body = toml::to_string_pretty(&cfg).unwrap();
        assert!(body.contains("tx_expire_sec = 90.0"), "{body}");
        let back: ClientConfig = toml::from_str(&body).unwrap();
        assert_eq!(back.effective_tx_expire_sec(), Some(90.0));
        let parsed: ClientConfig = toml::from_str("tx_expire_sec = 120.0\n").unwrap();
        assert_eq!(parsed.effective_tx_expire_sec(), Some(120.0));
    }

    #[test]
    fn tx_expire_zero_or_negative_in_file_means_never() {
        for raw in ["tx_expire_sec = 0.0\n", "tx_expire_sec = -5.0\n"] {
            let cfg: ClientConfig = toml::from_str(raw).unwrap();
            assert_eq!(cfg.effective_tx_expire_sec(), None, "{raw}");
        }
    }

    #[test]
    fn tx_expire_input_blank_and_zero_mean_never() {
        for raw in ["", "   ", "0", "0.0", " 0 ", "-0"] {
            assert_eq!(parse_tx_expire_input(raw), Ok(None), "{raw:?}");
        }
    }

    #[test]
    fn tx_expire_input_accepts_positive_seconds() {
        assert_eq!(parse_tx_expire_input("120"), Ok(Some(120.0)));
        assert_eq!(parse_tx_expire_input(" 45 "), Ok(Some(45.0)));
        assert_eq!(parse_tx_expire_input("1"), Ok(Some(1.0)));
        assert_eq!(parse_tx_expire_input("2.5"), Ok(Some(2.5)));
        assert_eq!(parse_tx_expire_input("86400"), Ok(Some(86_400.0)));
    }

    #[test]
    fn tx_expire_below_one_second_is_rejected_or_clamped() {
        // 0.04 used to be accepted and then passed as "--tx-expire-sec 0.0", which means never.
        for raw in ["0.5", "0.04", "0.999"] {
            let err = parse_tx_expire_input(raw).unwrap_err();
            assert!(err.contains("at least 1 second"), "{raw}: {err}");
        }
        let cfg = ClientConfig {
            tx_expire_sec: Some(0.04),
            ..Default::default()
        };
        assert_eq!(cfg.effective_tx_expire_sec(), Some(TX_EXPIRE_MIN_SEC));
    }

    #[test]
    fn tx_expire_input_rejects_bad_text_negative_and_huge() {
        for raw in ["abc", "30s", "1e3", "nan", "inf", "-", ".", "1.2.3", "--5", "+5", "1,5", "NaN"] {
            assert!(parse_tx_expire_input(raw).is_err(), "{raw:?} should be rejected");
        }
        let neg = parse_tx_expire_input("-5").unwrap_err();
        assert!(neg.contains("negative"), "{neg}");
        assert!(parse_tx_expire_input("86401").is_err());
        assert!(parse_tx_expire_input("99999999999").is_err());
    }

    #[test]
    fn tx_expire_input_formats_cleanly() {
        assert_eq!(format_tx_expire_input(None), "");
        assert_eq!(format_tx_expire_input(Some(0.0)), "");
        assert_eq!(format_tx_expire_input(Some(120.0)), "120");
        assert_eq!(format_tx_expire_input(Some(2.5)), "2.5");
        assert_eq!(parse_tx_expire_input(&format_tx_expire_input(Some(75.0))), Ok(Some(75.0)));
    }

    #[test]
    fn dummy_models_are_flagged() {
        assert!(is_hamlib_dummy_model(1));
        assert!(is_hamlib_dummy_model(6));
        assert!(!is_hamlib_dummy_model(2036));
    }

    #[test]
    fn default_talkgroups_parse_normalizes_dedups_and_rejects_invalid() {
        assert_eq!(parse_default_talkgroups_input("").unwrap(), Vec::<String>::new());
        assert_eq!(
            parse_default_talkgroups_input("pnwnet, #ares/7  #PNWNET").unwrap(),
            vec!["#PNWNET".to_owned(), "#ARES/7".to_owned()]
        );
        assert_eq!(
            format_default_talkgroups(&["#PNWNET".into(), "#ARES".into()]),
            "#PNWNET, #ARES"
        );
        for bad in ["CQ", "#QST", "#ALL", "bad-dash", "#WAYTOOLONGNAME", "#"] {
            assert!(
                parse_default_talkgroups_input(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
        let too_many = (0..=MAX_DEFAULT_TALKGROUPS)
            .map(|i| format!("#TG{i}"))
            .collect::<Vec<_>>()
            .join(",");
        assert!(parse_default_talkgroups_input(&too_many).is_err());
    }

    #[test]
    fn auto_bands_parse_normalizes_dedups_and_rejects_invalid() {
        assert_eq!(parse_auto_bands_input("").unwrap(), Vec::<String>::new());
        assert_eq!(
            parse_auto_bands_input("40M, 20m  40m 15m").unwrap(),
            vec!["40m".to_owned(), "20m".to_owned(), "15m".to_owned()]
        );
        assert_eq!(format_auto_bands(&["40m".into(), "20m".into()]), "40m, 20m");
        assert!(parse_auto_bands_input("2m").is_err());
        assert!(parse_auto_bands_input("70cm").is_err());
    }

    #[test]
    fn pskreporter_defaults_opt_in_off_and_falls_back_to_qsl_fields() {
        let cfg = ClientConfig::default();
        assert!(!cfg.pskreporter_enabled, "PSKReporter must default to off");
        assert_eq!(cfg.pskreporter_host, "report.pskreporter.info");
        assert_eq!(cfg.pskreporter_port, 4739);
        assert_eq!(cfg.pskreporter_mode, "");
        assert!(!cfg.pskreporter_include_hdr_only);
        assert_eq!(cfg.effective_pskreporter_antenna(), "");
        // Default model numbers are the Flex preset, but VOX with managed rigctld off is not a selection.
        assert!(cfg.selected_rigctld_preset_label().is_none());
        assert_eq!(cfg.effective_pskreporter_rig(), "");

        let mut selected = ClientConfig {
            ptt_kind: PttKind::Rigctld,
            rigctld_managed: true,
            qsl_rig: "IC-7300".into(),
            ..Default::default()
        };
        assert_eq!(
            selected.selected_rigctld_preset_label(),
            Some(RIGCTLD_PRESETS[0].label)
        );
        assert_eq!(selected.effective_pskreporter_rig(), RIGCTLD_PRESETS[0].label);
        selected.pskreporter_rig = "Flex 6400".into();
        assert_eq!(selected.effective_pskreporter_rig(), "Flex 6400");
        selected.pskreporter_rig.clear();
        selected.rigctld_model = 3073;
        assert!(selected.selected_rigctld_preset_label().is_none());
        assert_eq!(selected.effective_pskreporter_rig(), "IC-7300");

        // Existing client.toml without pskreporter_* keys must remain opted out
        let old: ClientConfig = toml::from_str("callsign = \"K5PO\"\nqsl_ant = \"Dipole\"\nqsl_rig = \"IC-7300\"\n").unwrap();
        assert!(!old.pskreporter_enabled);
        assert_eq!(old.effective_pskreporter_antenna(), "Dipole");
        assert_eq!(old.effective_pskreporter_rig(), "IC-7300");
        assert_eq!(old.effective_pskreporter_host(), "report.pskreporter.info");
        assert_eq!(old.effective_pskreporter_port(), 4739);
        assert_eq!(old.effective_pskreporter_mode(), "");

        // Explicit pskreporter_antenna / pskreporter_rig override QSL values
        let mut custom = old;
        custom.pskreporter_antenna = "Hexbeam".into();
        custom.pskreporter_rig = "Flex 6400".into();
        assert_eq!(custom.effective_pskreporter_antenna(), "Hexbeam");
        assert_eq!(custom.effective_pskreporter_rig(), "Flex 6400");

        // Named profiles also default to off
        let prof = ClientConfig::default_for_profile(Some("v05"));
        assert!(!prof.pskreporter_enabled);
    }

    #[test]
    fn pskreporter_setup_warnings_cover_call_grid_freq_and_udp() {
        let mut cfg = ClientConfig {
            callsign: "K5PO".into(),
            grid: "EM12ab".into(),
            ptt_kind: PttKind::Rigctld,
            ..Default::default()
        };
        assert!(cfg.pskreporter_setup_warnings().is_empty(), "off: no warnings");
        cfg.pskreporter_enabled = true;
        assert!(cfg.pskreporter_setup_warnings().is_empty(), "{:?}", cfg.pskreporter_setup_warnings());

        // 8-character locators are fine (sent as 6); a malformed grid is not.
        cfg.grid = "EM12ab34".into();
        assert!(cfg.pskreporter_setup_warnings().is_empty());
        cfg.grid = "EM1".into();
        assert!(cfg.pskreporter_setup_warnings().iter().any(|w| w.contains("grid")));
        cfg.grid = "EM12ab".into();

        for bad_call in ["N0CALL", "N0CALL-7", "TEST", "CQ", "1234", "AB"] {
            cfg.callsign = bad_call.into();
            assert!(
                cfg.pskreporter_setup_warnings()
                    .iter()
                    .any(|w| w.contains("callsign")),
                "{bad_call} must produce a callsign warning"
            );
        }
        cfg.callsign = "K5PO".into();

        // VOX with no (or non-finite) manual dial frequency: spots would have no RF frequency.
        cfg.ptt_kind = PttKind::Vox;
        cfg.manual_freq_hz = f64::NAN;
        assert!(cfg.pskreporter_setup_warnings().iter().any(|w| w.contains("CAT")));
        cfg.manual_freq_hz = 0.0;
        assert!(cfg.pskreporter_setup_warnings().iter().any(|w| w.contains("CAT")));
        cfg.manual_freq_hz = 14_145_000.0;
        assert!(cfg.pskreporter_setup_warnings().is_empty());

        // Case-insensitive simulated UDP backend disables CAT and triggers UDP warning.
        cfg.ptt_kind = PttKind::Rigctld;
        cfg.audio_backend = "UDP".into();
        assert!(!cfg.uses_cat_dial_freq());
        assert!(cfg.pskreporter_setup_warnings().iter().any(|w| w.contains("UDP")));

        // Remote daemon mode emits a clear remote-host warning instead of local audio/CAT checks.
        cfg.daemon_mode = DaemonMode::Remote;
        let rem_warnings = cfg.pskreporter_setup_warnings();
        assert_eq!(rem_warnings.len(), 1);
        assert!(rem_warnings[0].contains("Remote daemon mode"));
    }

    #[test]
    fn max_failed_wavs_defaults_for_old_configs_and_round_trips_including_zero() {
        let def = ClientConfig::default();
        assert_eq!(def.max_failed_wavs, DEFAULT_MAX_FAILED_WAVS);
        assert_eq!(def.max_failed_wavs, 100);

        // Existing client.toml omitting max_failed_wavs must default to 100.
        let legacy: ClientConfig =
            toml::from_str("callsign = \"K5PO\"\nsave_failed_wavs = true\n").unwrap();
        assert!(legacy.save_failed_wavs);
        assert_eq!(legacy.max_failed_wavs, 100);

        // Explicit positive cap round-trips through TOML.
        let mut custom = ClientConfig {
            max_failed_wavs: 250,
            ..ClientConfig::default()
        };
        let raw_custom = toml::to_string_pretty(&custom).unwrap();
        assert!(raw_custom.contains("max_failed_wavs = 250"), "{raw_custom}");
        let back_custom: ClientConfig = toml::from_str(&raw_custom).unwrap();
        assert_eq!(back_custom.max_failed_wavs, 250);

        // Explicit 0 (unlimited) round-trips through TOML without reverting to default.
        custom.max_failed_wavs = 0;
        let raw_unlimited = toml::to_string_pretty(&custom).unwrap();
        assert!(raw_unlimited.contains("max_failed_wavs = 0"), "{raw_unlimited}");
        let back_unlimited: ClientConfig = toml::from_str(&raw_unlimited).unwrap();
        assert_eq!(back_unlimited.max_failed_wavs, 0);
    }

    #[test]
    fn tx_gain_by_band_normalizes_clamps_and_falls_back() {
        let mut cfg = ClientConfig {
            tx_gain: 0.40,
            ..Default::default()
        };
        assert_eq!(cfg.saved_tx_gain_for_band("10m"), None);
        assert_eq!(cfg.effective_tx_gain_for_band(Some("10m")), 0.40);

        assert_eq!(cfg.set_tx_gain_for_band(Some("10M"), 0.10), 0.10);
        assert_eq!(cfg.set_tx_gain_for_band(Some("17m|narrow"), 0.05), 0.05);
        assert_eq!(cfg.set_tx_gain_for_band(Some("40m"), 0.01), 0.05);
        assert_eq!(cfg.set_tx_gain_for_band(Some("20m"), 2.0), 2.0);
        assert_eq!(cfg.set_tx_gain_for_band(Some("20m"), 5.0), 5.0);
        assert_eq!(cfg.set_tx_gain_for_band(Some("20m"), 9.0), 5.0);

        assert_eq!(cfg.saved_tx_gain_for_band("10m"), Some(0.10));
        assert_eq!(cfg.saved_tx_gain_for_band("17m"), Some(0.05));
        assert_eq!(cfg.saved_tx_gain_for_band("40m|narrow"), Some(0.05));
        assert_eq!(cfg.saved_tx_gain_for_band("20m"), Some(5.0));
        assert_eq!(cfg.effective_tx_gain_for_band(Some("15m")), cfg.tx_gain);
        assert_eq!(ClientConfig::normalize_tx_gain_band("?"), None);
        assert_eq!(ClientConfig::normalize_tx_gain_band("  "), None);
    }

    #[test]
    fn ohfd_tx_backoff_and_power_estimation() {
        let mut cfg = ClientConfig {
            pwr_dbm: 50, // 100 W rig
            ..Default::default()
        };
        // Default backoff is 10 dB -> ~10 W, Auto payload power -> 40 dBm.
        assert_eq!(cfg.ohfd_tx_backoff_db_clamped(), 10.0);
        assert!((cfg.estimated_ohfd_tx_watts() - 10.0).abs() < 1e-6);
        assert_eq!(cfg.effective_ohfd_tx_power_dbm(), Some(40));

        // 13 dB backoff -> ~5 W, Auto payload power -> 37 dBm.
        cfg.ohfd_tx_backoff_db = 13.0;
        assert!((cfg.estimated_ohfd_tx_watts() - 5.01187).abs() < 0.01);
        assert_eq!(cfg.effective_ohfd_tx_power_dbm(), Some(37));

        // Fixed mode pins reported power independently of backoff.
        cfg.ohfd_tx_power_mode = OhfdTxPowerMode::Fixed;
        cfg.ohfd_tx_power_dbm = 30; // 1 W
        assert_eq!(cfg.effective_ohfd_tx_power_dbm(), Some(30));

        // Omit mode sends None (N/A on wire).
        cfg.ohfd_tx_power_mode = OhfdTxPowerMode::Omit;
        assert_eq!(cfg.effective_ohfd_tx_power_dbm(), None);

        // Clamping & legacy TOML defaults.
        cfg.ohfd_tx_backoff_db = -5.0;
        assert_eq!(cfg.ohfd_tx_backoff_db_clamped(), 0.0);
        cfg.ohfd_tx_backoff_db = 99.0;
        assert_eq!(cfg.ohfd_tx_backoff_db_clamped(), 30.0);
        cfg.ohfd_tx_backoff_db = f32::NAN;
        assert_eq!(cfg.ohfd_tx_backoff_db_clamped(), 10.0);

        let legacy: ClientConfig = toml::from_str("callsign = \"NT7S\"\npwr_dbm = 50\n").unwrap();
        assert_eq!(legacy.ohfd_tx_backoff_db, 10.0);
        assert_eq!(legacy.ohfd_tx_power_mode, OhfdTxPowerMode::Auto);
        assert_eq!(legacy.effective_ohfd_tx_power_dbm(), Some(40));
    }
}
