//! `ohf-modemd` — Native Rust Layer 2 modem daemon & Winlink/KISS gateway binary.
//!
//! Drop-in compiled replacement for Python `ohf-daemon` with 100% over-the-air (`L1 0x42`,
//! `L2 0x32`), IPC (`:7350` JSON-lines, `:7351` `OHFT`, `:8300/:8301` Winlink TNC, `:8100` KISS),
//! and CLI/supervisor (`--supervised`, `OHF_READY`, `--list-*-json`, `--busy-replay`) parity.

mod api_srv;
mod kiss;
mod ohfd;
mod pskreporter;
mod telemetry_srv;
mod winlink;

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use clap::{ArgAction, Parser};
use directories::ProjectDirs;
use ohf_l2::{
    busy_sensitivity_settings, evaluate_tx_policy_with_profile, EngineConfig, FieldTrialLogger,
    L2RigBackend, OpenHFLinkEngine, TxPolicyInput, DEFAULT_MAX_FAILED_WAVS,
};
use ohf_phy::HarqPhyModem;
use ohf_proto::telemetry::{state_flags, tag_flags};
use ohf_proto::{resolve_profile_arg, GearId, DEFAULT_NARROW_SLOTS_HZ, USB_CARRIER_HZ};
use ohf_rig::{
    find_rigctld, list_serial_ports, probe_audio_devices, read_wav_mono, replay_busy, CivPtt,
    FlrigPtt, KenwoodCatPtt, KenwoodPttMode, ManagedRigctld, PttDriver, RigctldPtt, SerialPin,
    SerialPtt, SoundcardConfig, SoundcardRigBackend, UdpAudioBackend, VoxPtt,
};
use serde_json::{json, Map as JsonMap, Value as JsonValue};

use crate::api_srv::L2ApiServer;
use crate::kiss::KissTncServer;
use crate::pskreporter::{
    effective_target as psk_effective_target, udp_backend_blocks_live_reporting, PskEventSink,
    PskReporter, PskReporterConfig,
};
use crate::telemetry_srv::OhftTelemetryServer;
use crate::winlink::WinlinkTncShim;

#[derive(Debug, Parser)]
#[command(
    name = "ohf-modemd",
    version,
    about = "open-hf-2800 Native Layer 2 Modem Daemon"
)]
struct Cli {
    #[arg(long)]
    list_audio: bool,
    #[arg(long)]
    list_devices_json: bool,
    #[arg(long)]
    list_audio_json: bool,
    #[arg(long)]
    list_serial_json: bool,

    /// Offline BUSY detector WAV replay mode (receive-only forensic tool).
    #[arg(long, value_name = "WAV")]
    busy_replay: Option<PathBuf>,
    #[arg(long, default_value = "normal")]
    sensitivity: String,
    #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
    offset: f64,
    #[arg(long)]
    band: Option<String>,
    #[arg(long)]
    csv: Option<PathBuf>,
    #[arg(long, default_value_t = 0.0)]
    every: f64,

    #[arg(long, default_value = "")]
    callsign: String,
    #[arg(long, default_value = "sounddevice")]
    backend: String,
    #[arg(long, default_value = "")]
    audio_in: String,
    #[arg(long, default_value = "")]
    audio_out: String,
    #[arg(long, default_value_t = 0.5)]
    tx_gain: f64,
    #[arg(long, default_value_t = 120.0)]
    ptt_lead_ms: f64,
    #[arg(long, default_value_t = 120.0)]
    ptt_tail_ms: f64,
    #[arg(long, default_value_t = 25.0)]
    tx_timeout: f64,
    #[arg(long, default_value_t = 3)]
    max_link_timeouts: u32,
    #[arg(long, default_value = "")]
    sink: String,
    #[arg(long, default_value = "")]
    source: String,
    #[arg(long, default_value = "127.0.0.1:9100")]
    udp_bind: String,
    #[arg(long, default_value = "127.0.0.1:9101")]
    udp_peer: String,

    #[arg(long, default_value = "vox")]
    ptt: String,
    #[arg(long, default_value = "127.0.0.1")]
    rigctld_host: String,
    #[arg(long, default_value_t = 4532)]
    rigctld_port: u16,
    #[arg(long)]
    rigctld_managed: bool,
    #[arg(long, default_value = "")]
    rigctld_exe: String,
    #[arg(long, default_value_t = 0)]
    rigctld_model: u32,
    #[arg(long, default_value = "")]
    rigctld_rig_path: String,
    #[arg(long, default_value_t = 0)]
    rigctld_serial_speed: u32,
    #[arg(long, default_value = "127.0.0.1")]
    flrig_host: String,
    /// TCI WebSocket control endpoint (audio still uses the selected soundcard).
    #[arg(long, default_value = "127.0.0.1")]
    tci_host: String,
    #[arg(long, default_value_t = 40001)]
    tci_port: u16,
    #[arg(long, default_value_t = 0)]
    tci_receiver: u8,
    #[arg(long, default_value_t = 12345)]
    flrig_port: u16,
    #[arg(long, default_value = "/dev/ttyUSB0")]
    serial_port: String,
    #[arg(long, default_value = "/dev/ttyUSB0")]
    civ_port: String,
    #[arg(long, default_value_t = 19200)]
    civ_baud: u32,
    #[arg(long, default_value = "0x94")]
    civ_addr: String,
    #[arg(long, default_value = "/dev/ttyUSB0")]
    kenwood_port: String,
    #[arg(long, default_value_t = 38400)]
    kenwood_baud: u32,
    #[arg(long, default_value = "cat")]
    kenwood_ptt_mode: String,
    #[arg(long, default_value = "")]
    kenwood_ptt_port: String,

    #[arg(long)]
    calibrate_tx: bool,
    #[arg(long, default_value = "./ohf_inbox")]
    rx_dir: String,
    #[arg(long, default_value = "")]
    log_dir: String,
    #[arg(long)]
    save_failed_wavs: bool,
    /// Maximum number of failed-burst WAV snippets saved per session (0 = unlimited).
    #[arg(long, default_value_t = DEFAULT_MAX_FAILED_WAVS)]
    max_failed_wavs: usize,
    #[arg(long, default_value = "G2")]
    initial_gear: String,
    #[arg(long, default_value = "G0")]
    min_gear: String,
    #[arg(long, default_value = "G7")]
    max_gear: String,
    #[arg(long)]
    narrow_only: bool,
    #[arg(long, default_value = "us-fcc")]
    profile: String,
    #[arg(long)]
    enforce_bandplan: bool,
    #[arg(long)]
    unattended: bool,
    #[arg(long)]
    ignore_busy: bool,
    #[arg(long, default_value = "normal")]
    busy_sensitivity: String,
    #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
    busy_threshold_offset_db: f64,
    #[arg(long, alias = "busy-hold-timeout", default_value_t = 0.0)]
    tx_expire_sec: f64,

    #[arg(long = "cw-id", action = ArgAction::SetTrue, overrides_with = "no_cw_id")]
    cw_id: bool,
    #[arg(long = "no-cw-id", action = ArgAction::SetTrue, overrides_with = "cw_id")]
    no_cw_id: bool,
    #[arg(long, default_value_t = 18.0)]
    cw_id_wpm: f64,
    #[arg(long, default_value_t = 750.0)]
    cw_id_tone_hz: f64,

    #[arg(long, default_value = "")]
    narrow_slots: String,
    #[arg(long)]
    monitor: bool,
    #[arg(long)]
    auto_ack_anycast: bool,
    #[arg(long = "talkgroup", value_delimiter = ',')]
    talkgroups: Vec<String>,
    #[arg(long)]
    relay: bool,
    #[arg(long = "auto-bands", value_delimiter = ',')]
    auto_bands: Vec<String>,
    #[arg(long = "no-qsy-auto-same-band")]
    no_qsy_auto_same_band: bool,
    #[arg(long, default_value_t = 0.0)]
    freq_hz: f64,
    #[arg(long, default_value = "")]
    grid: String,
    #[arg(long, default_value_t = 37)]
    pwr_dbm: u8,
    #[arg(long, default_value_t = 0.0)]
    beacon_interval: f64,
    #[arg(long, default_value = "")]
    beacon_caps: String,
    #[arg(long, default_value_t = 6.0)]
    ack_timeout: f64,

    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, default_value_t = 7350)]
    api_port: u16,
    #[arg(long, default_value_t = 7351, allow_hyphen_values = true)]
    telemetry_port: i32,
    #[arg(long, default_value_t = 30)]
    waterfall_fps: u16,
    #[arg(long)]
    supervised: bool,
    #[arg(long, default_value_t = 8300)]
    tnc_ctrl_port: u16,
    #[arg(long, default_value_t = 8301)]
    tnc_data_port: u16,
    /// Optional advertised VARA HF version string for the TNC `VERSION` command (default: 4.9.3).
    #[arg(long, default_value = "")]
    tnc_vara_version: String,
    #[arg(long, default_value_t = 0)]
    kiss_port: u16,

    /// Opt-in PSKReporter spotting & active monitor presence (off by default).
    #[arg(long = "pskreporter", action = ArgAction::SetTrue, overrides_with = "no_pskreporter")]
    pskreporter: bool,
    #[arg(long = "no-pskreporter", action = ArgAction::SetTrue, overrides_with = "pskreporter")]
    no_pskreporter: bool,
    #[arg(long, default_value = crate::pskreporter::DEFAULT_HOST)]
    pskreporter_host: String,
    #[arg(long, default_value_t = crate::pskreporter::DEFAULT_PORT)]
    pskreporter_port: u16,
    /// Optional PSKReporter mode override (overrides per-spot OHF2800/OHF500 mode when set).
    #[arg(long, default_value = "")]
    pskreporter_mode: String,
    #[arg(long, default_value = "")]
    pskreporter_antenna: String,
    #[arg(long, default_value = "")]
    pskreporter_rig: String,
    /// Also spot L1 header-only bursts (L1 headers use a 16-bit CRC and can occasionally false-decode on noise at low SNR).
    #[arg(long)]
    pskreporter_include_hdr_only: bool,

    /// Parallel Deep-SNR `OHFD30/60/120` receiver (on by default at 2600 Hz, clear of narrow slots 1-4).
    #[arg(long = "ohfd", action = ArgAction::SetTrue, overrides_with = "no_ohfd", default_value_t = true)]
    ohfd: bool,
    #[arg(long = "no-ohfd", action = ArgAction::SetTrue, overrides_with = "ohfd")]
    no_ohfd: bool,
    /// Center frequency (Hz) of the 200 Hz Deep-SNR `OHFD` sub-band (default `2600.0` = `2500-2700 Hz`).
    #[arg(long, default_value_t = ohf_proto::OHFD_DEFAULT_CENTER_HZ)]
    ohfd_center_hz: f32,
    /// Save rolling 800 Hz `OHFD` IQ debug captures into `<log_dir>/ohfd_debug/`.
    #[arg(long)]
    ohfd_save_captures: bool,

    /// Opt-in APRS-IS iGate upload for `OHFD` schemas 0..=6 and `StreamId::Aprs` TNC2 frames.
    /// Requires `--aprs-passcode` or `OHF_APRS_PASSCODE` env var (never logged).
    #[arg(long = "aprs-igate", action = ArgAction::SetTrue, overrides_with = "no_aprs_igate")]
    aprs_igate: bool,
    #[arg(long = "no-aprs-igate", action = ArgAction::SetTrue, overrides_with = "aprs_igate")]
    no_aprs_igate: bool,
    #[arg(long, default_value = ohf_igate::DEFAULT_APRS_HOST)]
    aprs_host: String,
    #[arg(long, default_value_t = ohf_igate::DEFAULT_APRS_PORT)]
    aprs_port: u16,
    #[arg(long, default_value = "", allow_hyphen_values = true)]
    aprs_passcode: String,

    /// Opt-in SondeHub Amateur telemetry uploader for `OHFD` schema 1 (high-altitude balloon) frames.
    #[arg(long = "sondehub", action = ArgAction::SetTrue, overrides_with = "no_sondehub")]
    sondehub: bool,
    #[arg(long = "no-sondehub", action = ArgAction::SetTrue, overrides_with = "sondehub")]
    no_sondehub: bool,
    #[arg(long, default_value = ohf_igate::DEFAULT_SONDEHUB_URL)]
    sondehub_url: String,

    /// Forward `OHFD30/60/120` decodes into the existing opt-in PSKReporter IPFIX worker.
    #[arg(long = "pskreporter-ohfd", action = ArgAction::SetTrue, overrides_with = "no_pskreporter_ohfd")]
    pskreporter_ohfd: bool,
    #[arg(long = "no-pskreporter-ohfd", action = ArgAction::SetTrue, overrides_with = "pskreporter_ohfd")]
    no_pskreporter_ohfd: bool,
}

fn build_version() -> String {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    build_version_from(exe_dir.as_deref())
}

/// Release label packaged with the binary, else the crate version. Bundles (Windows, macOS, tarball,
/// AppImage) put `BUILD-VERSION.txt` next to the executable; the `.deb` and Arch packages install
/// binaries to `/usr/bin` and the label to `/usr/share/open-hf-2800/BUILD-VERSION.txt`.
fn build_version_from(exe_dir: Option<&Path>) -> String {
    if let Some(dir) = exe_dir {
        let candidates = [
            dir.join("BUILD-VERSION.txt"),
            dir.join("..")
                .join("share")
                .join("open-hf-2800")
                .join("BUILD-VERSION.txt"),
        ];
        for path in candidates {
            if let Ok(text) = std::fs::read_to_string(&path) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_owned();
                }
            }
        }
    }
    env!("CARGO_PKG_VERSION").to_owned()
}

fn attach_pskreporter_callbacks(
    engine: &OpenHFLinkEngine,
    backend: &Arc<dyn L2RigBackend>,
    psk: &Arc<PskReporter>,
) {
    let psk_spot = Arc::clone(psk);
    let be_spot = Arc::clone(backend);
    let include_hdr_only = psk.include_hdr_only();
    let psk_hdr = Arc::clone(psk);
    let be_hdr = Arc::clone(backend);
    engine.update_callbacks(|cbs| {
        let prev_spot = cbs.on_spot_rx.take();
        cbs.on_spot_rx = Some(Arc::new(move |spot| {
            psk_spot.submit_spot_json(&spot, be_spot.is_tx_active());
            if let Some(ref prev) = prev_spot {
                prev(spot);
            }
        }));
        if include_hdr_only {
            let prev_telem = cbs.on_burst_telemetry.take();
            cbs.on_burst_telemetry = Some(Arc::new(move |rx, spot| {
                if spot.get("ftype").and_then(JsonValue::as_str) == Some("HDR_ONLY") {
                    psk_hdr.submit_spot_json(&spot, be_hdr.is_tx_active());
                }
                if let Some(ref prev) = prev_telem {
                    prev(rx, spot);
                }
            }));
        }
    });
}

fn parse_hex_u8(s: &str, default: u8) -> u8 {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u8::from_str_radix(hex, 16).unwrap_or(default)
    } else {
        t.parse::<u8>().unwrap_or(default)
    }
}

fn parse_beacon_caps(s: &str) -> u8 {
    let mut caps = 0u8;
    for tok in s.split(',') {
        match tok.trim().to_ascii_uppercase().as_str() {
            "QRP" => caps |= 1 << 0,
            "POTA" => caps |= 1 << 1,
            "SOTA" => caps |= 1 << 2,
            "IGATE" => caps |= 1 << 3,
            "BBS" => caps |= 1 << 4,
            "WINLINK" => caps |= 1 << 5,
            "WIDE" => caps |= 1 << 6,
            "SPOTTER" => caps |= 1 << 7,
            _ => {}
        }
    }
    caps
}

fn build_ptt(cli: &Cli, rigctld_host: &str) -> Result<Arc<dyn PttDriver>, String> {
    match cli.ptt.trim().to_ascii_lowercase().as_str() {
        "civ" => {
            let addr = parse_hex_u8(&cli.civ_addr, 0x94);
            CivPtt::open(&cli.civ_port, cli.civ_baud, addr, 0xE0)
                .map(|p| Arc::new(p) as Arc<dyn PttDriver>)
                .map_err(|e| format!("CI-V open failed: {e}"))
        }
        "kenwood" => {
            let mode = match cli.kenwood_ptt_mode.trim().to_ascii_lowercase().as_str() {
                "rts" => KenwoodPttMode::Rts,
                "dtr" => KenwoodPttMode::Dtr,
                _ => KenwoodPttMode::Cat,
            };
            KenwoodCatPtt::open(&cli.kenwood_port, cli.kenwood_baud, mode, &cli.kenwood_ptt_port)
                .map(|p| Arc::new(p) as Arc<dyn PttDriver>)
                .map_err(|e| format!("Kenwood CAT open failed: {e}"))
        }
        "rigctld" => Ok(Arc::new(RigctldPtt::new(
            rigctld_host,
            cli.rigctld_port,
            1.5,
        ))),
        "tci" => ohf_rig::TciPtt::connect(&cli.tci_host, cli.tci_port, cli.tci_receiver)
            .map(|p| Arc::new(p) as Arc<dyn PttDriver>)
            .map_err(|e| format!("TCI connection failed: {e}")),
        "flrig" => Ok(Arc::new(FlrigPtt::new(&cli.flrig_host, cli.flrig_port))),
        "rts" => SerialPtt::open(&cli.serial_port, SerialPin::Rts)
            .map(|p| Arc::new(p) as Arc<dyn PttDriver>)
            .map_err(|e| format!("Serial RTS open failed: {e}")),
        "dtr" => SerialPtt::open(&cli.serial_port, SerialPin::Dtr)
            .map(|p| Arc::new(p) as Arc<dyn PttDriver>)
            .map_err(|e| format!("Serial DTR open failed: {e}")),
        _ => Ok(Arc::new(VoxPtt)),
    }
}

/// True if SIGHUP is currently ignored (e.g. the daemon was started under `nohup`).
#[cfg(unix)]
fn sighup_is_ignored() -> bool {
    // SAFETY: querying the current disposition (null `act`) into a zeroed, caller-owned `sigaction`.
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut old) == 0 && old.sa_sigaction == libc::SIG_IGN
    }
}

#[cfg(unix)]
fn ignore_sighup() {
    // SAFETY: setting a standard disposition (SIG_IGN) for SIGHUP; no handler code is involved.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
}

fn run_busy_replay(wav: &Path, cli: &Cli) -> ExitCode {
    if !cli.offset.is_finite() {
        eprintln!("--offset must be a finite number");
        return ExitCode::from(2);
    }
    let (samples, rate) = match read_wav_mono(wav) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[ohf-modemd] {e}");
            return ExitCode::FAILURE;
        }
    };
    let (summary, rows) = replay_busy(
        &samples,
        rate,
        &cli.sensitivity,
        cli.offset,
        cli.band.as_deref(),
        cli.every,
    );
    if let Some(ref csv_path) = cli.csv {
        if !rows.is_empty() {
            let mut keys: Vec<String> = Vec::new();
            for r in &rows {
                for k in r.keys() {
                    if !keys.contains(k) {
                        keys.push(k.clone());
                    }
                }
            }
            match File::create(csv_path) {
                Ok(mut f) => {
                    let _ = writeln!(f, "{}", keys.join(","));
                    for r in &rows {
                        let vals: Vec<String> = keys
                            .iter()
                            .map(|k| match r.get(k) {
                                None | Some(JsonValue::Null) => String::new(),
                                Some(JsonValue::String(s)) => s.clone(),
                                Some(v) => v.to_string(),
                            })
                            .collect();
                        let _ = writeln!(f, "{}", vals.join(","));
                    }
                    println!("wrote {} rows to {}", rows.len(), csv_path.display());
                }
                Err(e) => {
                    eprintln!("[ohf-modemd] Failed to write CSV {}: {e}", csv_path.display());
                    return ExitCode::FAILURE;
                }
            }
        }
    }
    println!(
        "file {}: {} s at {} Hz, sensitivity {} (offset {:+.1} dB)",
        wav.display(),
        summary.duration_sec,
        rate,
        summary.sensitivity,
        summary.offset_db
    );
    let fmt_opt = |v: Option<f64>| v.map_or_else(|| "None".to_owned(), |x| format!("{x}"));
    println!(
        "BUSY {:.1}% of the time, {} flips, {} busy stretches (median {} s), median clear {} s, longest clear {} s",
        100.0 * summary.busy_share,
        summary.flips,
        summary.busy_stretches,
        fmt_opt(summary.busy_stretch_median_sec),
        fmt_opt(summary.clear_stretch_median_sec),
        fmt_opt(summary.longest_clear_sec),
    );
    let branches = if summary.hot_share_by_branch.is_empty() {
        "none".to_owned()
    } else {
        summary
            .hot_share_by_branch
            .iter()
            .map(|(k, v)| format!("{k} {:.1}%", 100.0 * v))
            .collect::<Vec<_>>()
            .join(", ")
    };
    println!("hot hops by branch: {branches}");
    println!(
        "final thresholds: tonal +{} dB, peak +{} dB, slow +{} dB (learned: {})",
        summary.final_tonal_thresh_db,
        summary.final_peak_thresh_db,
        summary.final_slow_thresh_db,
        if summary.adapt_ready { "yes" } else { "no" },
    );
    let per_min = summary
        .busy_share_per_minute
        .iter()
        .map(|v| format!("{:.0}", 100.0 * v))
        .collect::<Vec<_>>()
        .join(" ");
    println!("busy % per minute: {per_min}");
    ExitCode::SUCCESS
}

/// Parse `--narrow-slots` ("default"/"auto"/"4" or a comma-separated Hz list) with the same rules the
/// slot detector applies (250..=2800 Hz, duplicates within 1 Hz dropped, at most 8 slots), returning the
/// slots kept and the entries dropped so start-up can warn instead of losing a slot silently.
fn parse_narrow_slots_arg(raw: &str) -> (Vec<f64>, Vec<String>) {
    let ns = raw.trim().to_ascii_lowercase();
    if ns.is_empty() {
        return (Vec::new(), Vec::new());
    }
    if matches!(ns.as_str(), "default" | "auto" | "4") {
        return (DEFAULT_NARROW_SLOTS_HZ.iter().map(|&f| f as f64).collect(), Vec::new());
    }
    let mut kept: Vec<f64> = Vec::new();
    let mut dropped = Vec::new();
    for tok in ns.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        match tok.parse::<f64>() {
            Ok(f)
                if f.is_finite()
                    && (250.0..=2800.0).contains(&f)
                    && !kept.iter().any(|&x| (x - f).abs() < 1.0)
                    && kept.len() < 8 =>
            {
                kept.push(f)
            }
            _ => dropped.push(tok.to_owned()),
        }
    }
    (kept, dropped)
}

/// One `--list-audio` line. Devices without a numeric index (PipeWire nodes) show `[--]`: they are
/// selected only by their quoted ID, and a bare number would pick a different (ALSA/cpal) device.
fn list_audio_line(d: &ohf_proto::AudioDeviceInfo) -> String {
    let sr = d.sample_rates.first().copied().unwrap_or(48000);
    let idx = d.index.map_or_else(|| "--".to_owned(), |i| format!("{i:2}"));
    format!("  [{idx}] \"{}\" (default={}, sr={} Hz)", d.id, d.is_default, sr)
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    if let Some(ref wav) = cli.busy_replay {
        return run_busy_replay(wav, &cli);
    }

    if cli.ignore_busy && cli.unattended {
        println!(
            "[ohf-modemd] REFUSED: --ignore-busy needs an operator listening and cannot run with --unattended."
        );
        return ExitCode::from(2);
    }
    if cli.relay && cli.unattended {
        println!(
            "[ohf-modemd] REFUSED: --relay (1-hop skip-zone relay) is attended-only and cannot run with --unattended."
        );
        return ExitCode::from(2);
    }

    if cli.list_devices_json || cli.list_audio_json || cli.list_serial_json {
        let mut inputs = Vec::new();
        let mut outputs = Vec::new();
        let mut ports = Vec::new();
        if cli.list_devices_json || cli.list_audio_json {
            match probe_audio_devices() {
                Ok((ins, outs)) => {
                    inputs = ins;
                    outputs = outs;
                }
                Err(e) => {
                    eprintln!("[ohf-modemd] Audio device probe failed: {e}");
                }
            }
        }
        if cli.list_devices_json || cli.list_serial_json {
            ports = list_serial_ports();
        }
        let payload = json!({"inputs": inputs, "outputs": outputs, "ports": ports});
        println!("{payload}");
        return ExitCode::SUCCESS;
    }

    if cli.list_audio {
        match probe_audio_devices() {
            Ok((inputs, outputs)) => {
                println!(
                    "Available audio devices. Use the quoted \"name, host API\" for --audio-in / --audio-out:"
                );
                println!("Inputs:");
                for d in &inputs {
                    println!("{}", list_audio_line(d));
                }
                println!("Outputs:");
                for d in &outputs {
                    println!("{}", list_audio_line(d));
                }
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("[ohf-modemd] Audio device probe failed: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    if cli.callsign.trim().is_empty() {
        eprintln!("--callsign is required (e.g. --callsign NT7S)");
        return ExitCode::from(2);
    }

    let (narrow_slots, dropped_slots) = parse_narrow_slots_arg(&cli.narrow_slots);
    if !dropped_slots.is_empty() {
        eprintln!(
            "Warning: --narrow-slots ignored {} (each slot must be a number in 250..2800 Hz, no duplicates, at most 8 slots); monitoring {:?} Hz",
            dropped_slots.join(", "),
            narrow_slots
        );
    }
    let manual_freq = (cli.freq_hz.is_finite() && cli.freq_hz > 0.0).then_some(cli.freq_hz);

    // Optional managed rigctld
    let mut rigctld_host = cli.rigctld_host.clone();
    let mut managed_rigctld: Option<ManagedRigctld> = None;
    if cli.rigctld_managed && cli.ptt.eq_ignore_ascii_case("rigctld") {
        match find_rigctld(&cli.rigctld_exe) {
            None => {
                println!(
                    "[ohf-modemd] --rigctld-managed: rigctld not found (bundled hamlib folder or PATH); not starting it."
                );
            }
            Some(_) if cli.rigctld_model == 0 => {
                println!(
                    "[ohf-modemd] --rigctld-managed needs --rigctld-model; not starting rigctld."
                );
            }
            Some(exe) => {
                rigctld_host = "127.0.0.1".to_owned();
                let mut mgr = ManagedRigctld::new(
                    exe,
                    cli.rigctld_model,
                    &cli.rigctld_rig_path,
                    cli.rigctld_port,
                    cli.rigctld_serial_speed,
                    &rigctld_host,
                    None,
                );
                if !mgr.start(2.0) {
                    println!(
                        "[ohf-modemd] rigctld is not answering yet; CAT will show as disconnected until it does."
                    );
                }
                managed_rigctld = Some(mgr);
            }
        }
    }

    let busy_preset = match cli.busy_sensitivity.trim().to_ascii_lowercase().as_str() {
        "low" => "low",
        _ => "normal",
    };
    let busy_extra = if cli.busy_threshold_offset_db.is_finite() {
        (cli.busy_threshold_offset_db * 100.0).round() / 100.0
    } else {
        0.0
    };
    let busy_sens = busy_sensitivity_settings(busy_preset, busy_extra)
        .unwrap_or_else(|| busy_sensitivity_settings("normal", 0.0).unwrap());
    if busy_preset != "normal" || busy_extra.abs() > 1e-6 {
        println!(
            "[ohf-modemd] BUSY sensitivity {busy_preset}: thresholds {:+.1} dB, {}-of-{} hop persistence",
            busy_sens.offset_db, busy_sens.votes_needed, busy_sens.votes_window
        );
    }

    // Build rig backend (UDP or cross-platform cpal soundcard)
    let udp_backend: Option<Arc<UdpAudioBackend>>;
    let soundcard_backend: Option<Arc<SoundcardRigBackend>>;
    let backend: Arc<dyn L2RigBackend> = if cli.backend.eq_ignore_ascii_case("udp") {
        match UdpAudioBackend::bind(&cli.udp_bind, &cli.udp_peer) {
            Ok(b) => {
                let arc = Arc::new(b);
                if let Some(f) = manual_freq {
                    arc.set_manual_freq_hz(Some(f));
                }
                arc.set_tx_gain(cli.tx_gain);
                udp_backend = Some(Arc::clone(&arc));
                soundcard_backend = None;
                arc
            }
            Err(e) => {
                eprintln!("[ohf-modemd] Failed to bind UDP backend {}: {e}", cli.udp_bind);
                if let Some(m) = managed_rigctld {
                    m.stop();
                }
                return ExitCode::FAILURE;
            }
        }
    } else {
        let tci_audio = if cli.backend.eq_ignore_ascii_case("tci") || cli.ptt.eq_ignore_ascii_case("tci-audio") {
            match ohf_rig::tci_audio::TciAudioSession::connect(&cli.tci_host, cli.tci_port, cli.tci_receiver) {
                Ok(session) => Some(session),
                Err(error) => { eprintln!("[ohf-modemd] TCI audio init failed: {error}"); return ExitCode::FAILURE; }
            }
        } else { None };
        let ptt_result = if let Some(session) = &tci_audio {
            Ok(session.clone() as Arc<dyn PttDriver>)
        } else { build_ptt(&cli, &rigctld_host) };
        let ptt = match ptt_result {
            Ok(p) => p,
            Err(e) => {
                eprintln!("[ohf-modemd] {e}");
                if let Some(m) = managed_rigctld {
                    m.stop();
                }
                return ExitCode::FAILURE;
            }
        };
        let in_dev = if !cli.audio_in.trim().is_empty() {
            Some(cli.audio_in.trim().to_owned())
        } else if !cli.source.trim().is_empty() {
            Some(cli.source.trim().to_owned())
        } else {
            None
        };
        let out_dev = if !cli.audio_out.trim().is_empty() {
            Some(cli.audio_out.trim().to_owned())
        } else if !cli.sink.trim().is_empty() {
            Some(cli.sink.trim().to_owned())
        } else {
            None
        };
        let scfg = SoundcardConfig {
            tci_audio,
            input_device: in_dev,
            output_device: out_dev,
            ptt: Some(ptt),
            ptt_lead_ms: cli.ptt_lead_ms,
            ptt_tail_ms: cli.ptt_tail_ms,
            tx_gain: cli.tx_gain,
            tx_timeout_sec: cli.tx_timeout,
            narrow_slots_hz: narrow_slots,
            manual_freq_hz: manual_freq,
            busy_sensitivity: Some(busy_sens),
        };
        match SoundcardRigBackend::open(scfg) {
            Ok(b) => {
                let arc = Arc::new(b);
                udp_backend = None;
                soundcard_backend = Some(Arc::clone(&arc));
                arc
            }
            Err(e) => {
                eprintln!("[ohf-modemd] Audio backend init failed: {e}");
                if let Some(m) = managed_rigctld {
                    m.stop();
                }
                return ExitCode::FAILURE;
            }
        }
    };

    let profiles_root = ProjectDirs::from("org", "open-hf-2800", "open-hf-2800")
        .map(|p| p.data_local_dir().join("profiles"));
    let bandplan_profile = match resolve_profile_arg(&cli.profile, profiles_root.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[ohf-modemd] Invalid --profile {:?}: {e}", cli.profile);
            if let Some(m) = managed_rigctld {
                m.stop();
            }
            return ExitCode::from(2);
        }
    };
    println!(
        "[ohf-modemd] Bandplan profile: {} ({}, rev {}, enforce_bandplan={})",
        bandplan_profile.id, bandplan_profile.name, bandplan_profile.revision, cli.enforce_bandplan
    );

    // One-shot CLI `--calibrate-tx` mode
    if cli.calibrate_tx {
        if cli.unattended {
            println!(
                "[ohf-modemd] REFUSED: --calibrate-tx is a manual attended dummy-load procedure and cannot run with --unattended."
            );
            return ExitCode::from(2);
        }
        let cal_gear = if cli.narrow_only {
            GearId::N1
        } else {
            GearId::G4
        };
        let dec = evaluate_tx_policy_with_profile(
            &bandplan_profile,
            cli.enforce_bandplan,
            TxPolicyInput {
                unattended: false,
                narrow_locked: cli.narrow_only,
                dial_hz: backend.get_dial_freq_hz(),
                has_live_cat: backend.has_live_cat_freq(),
                gear: cal_gear,
                carrier_hz: USB_CARRIER_HZ as f64,
                tx_kind: "dgram",
                stream_id: None,
                is_interrogation_reply: false,
            },
        );
        if !dec.allowed {
            println!("[ohf-modemd] REFUSED --calibrate-tx: {}", dec.reason);
            return ExitCode::from(2);
        }
        let phy = HarqPhyModem::default();
        let msg_len = if cli.narrow_only { 96 } else { 900 };
        let unit = format!(
            "DE {} OPEN-HF-2800 TX ALC CALIBRATION BURST (SET 0-1 BAR ALC) 73! ",
            cli.callsign.trim().to_ascii_uppercase()
        );
        let mut msg = Vec::with_capacity(msg_len);
        while msg.len() < msg_len {
            let rem = msg_len - msg.len();
            let b = unit.as_bytes();
            msg.extend_from_slice(&b[..rem.min(b.len())]);
        }
        match phy.encode_harq_burst(
            &msg,
            cal_gear,
            &cli.callsign.trim().to_ascii_uppercase(),
            1,
            0,
            USB_CARRIER_HZ as f64,
            -1.5,
        ) {
            Ok(tx) => {
                println!(
                    "[ohf-modemd] Sending {:.2}s {} calibration burst (tx_gain={:.2})...",
                    tx.duration_sec,
                    cal_gear.as_str(),
                    cli.tx_gain
                );
                backend.transmit(&tx.baseband_iq, &tx.usb_audio);
                println!(
                    "[ohf-modemd] Calibration burst complete. Keep OS mixer near 100% and adjust rig USB MOD / RF POWER for 0-1 bar ALC."
                );
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("[ohf-modemd] Failed to encode calibration burst: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    // Optional UTC JSONL field-trial logger
    let log_dir_str = if !cli.log_dir.trim().is_empty() {
        cli.log_dir.trim().to_owned()
    } else if cli.save_failed_wavs {
        "./ohf_logs".to_owned()
    } else {
        String::new()
    };
    let logger: Option<Arc<FieldTrialLogger>> = if !log_dir_str.is_empty() {
        match FieldTrialLogger::new(
            &log_dir_str,
            &cli.callsign,
            cli.save_failed_wavs,
            cli.max_failed_wavs,
        ) {
            Ok(l) => {
                let l = Arc::new(l);
                let mut fields = JsonMap::new();
                fields.insert("version".into(), json!(build_version()));
                fields.insert("daemon_core".into(), json!("native-rust"));
                fields.insert("backend".into(), json!(cli.backend));
                fields.insert("ptt".into(), json!(cli.ptt));
                fields.insert(
                    "audio_in".into(),
                    json!(if !cli.audio_in.is_empty() {
                        &cli.audio_in
                    } else {
                        &cli.source
                    }),
                );
                fields.insert(
                    "audio_out".into(),
                    json!(if !cli.audio_out.is_empty() {
                        &cli.audio_out
                    } else {
                        &cli.sink
                    }),
                );
                fields.insert("tx_gain".into(), json!(cli.tx_gain));
                fields.insert("initial_gear".into(), json!(cli.initial_gear));
                fields.insert("min_gear".into(), json!(cli.min_gear));
                fields.insert("max_gear".into(), json!(cli.max_gear));
                fields.insert("ack_timeout".into(), json!(cli.ack_timeout));
                fields.insert("tx_timeout".into(), json!(cli.tx_timeout));
                fields.insert("save_failed_wavs".into(), json!(cli.save_failed_wavs));
                fields.insert("max_failed_wavs".into(), json!(cli.max_failed_wavs));
                fields.insert(
                    "tx_expire_sec".into(),
                    if cli.tx_expire_sec > 0.0 {
                        json!(cli.tx_expire_sec)
                    } else {
                        JsonValue::Null
                    },
                );
                fields.insert("narrow_only".into(), json!(cli.narrow_only));
                fields.insert("profile_id".into(), json!(bandplan_profile.id));
                fields.insert("profile_revision".into(), json!(bandplan_profile.revision));
                fields.insert("enforce_bandplan".into(), json!(cli.enforce_bandplan));
                fields.insert("busy_sensitivity".into(), json!(busy_preset));
                fields.insert("busy_threshold_offset_db".into(), json!(busy_extra));
                let psk_enabled_flag = cli.pskreporter && !cli.no_pskreporter;
                fields.insert("pskreporter_enabled".into(), json!(psk_enabled_flag));
                if psk_enabled_flag {
                    // Log the target the reporter really uses (blank host -> default collector).
                    let (psk_host, psk_port) =
                        psk_effective_target(&cli.pskreporter_host, cli.pskreporter_port);
                    fields.insert("pskreporter_host".into(), json!(psk_host));
                    fields.insert("pskreporter_port".into(), json!(psk_port));
                    fields.insert(
                        "pskreporter_include_hdr_only".into(),
                        json!(cli.pskreporter_include_hdr_only),
                    );
                }
                // No CAT rig identity here: the first CAT poll hasn't run yet, so it would always be
                // null. `tx_check_*` and `shutdown` events carry it.
                l.log_startup(fields);
                if let Some(ref sc) = soundcard_backend {
                    let l_warn = Arc::clone(&l);
                    sc.set_audio_warning(Some(Arc::new(move |kind, info| {
                        l_warn.log_event(kind, info);
                    })));
                }
                Some(l)
            }
            Err(e) => {
                eprintln!("[ohf-modemd] Failed to initialize logger in {log_dir_str}: {e}");
                None
            }
        }
    } else {
        None
    };

    // Startup 0.5 s live RX audio check (also catches attenuated upstream rail clipping)
    if let Some(probe) = backend.probe_rx_audio(Duration::from_millis(500)) {
        let pk = probe.peak;
        let rm = probe.rms;
        let upstream_clip = probe.rail_clip.filter(|r| r.clipped);
        let rx_status = if pk < 0.0002 {
            println!(
                "[ohf-modemd] WARNING: RX audio appears SILENT (peak={pk:.4}, rms={rm:.4})! Check rig USB AF Output or --audio-in."
            );
            "silent"
        } else if pk > 0.95 {
            println!(
                "[ohf-modemd] WARNING: RX audio CLIPPING (peak={pk:.3}, rms={rm:.3})! Lower rig USB AF output level or OS capture volume."
            );
            "clipping"
        } else if let Some(rc) = upstream_clip {
            println!(
                "[ohf-modemd] WARNING: RX audio appears HARD-CLIPPED upstream (peak={pk:.4}, rms={rm:.4}, rail_samples={}, near_rail={}, ratio={:.1}x)! Lower rig USB AF Output or virtual-cable input, then bring OS Recording level closer to 0 dB.",
                rc.rail_samples, rc.near_rail_samples, rc.density_ratio
            );
            "clipping_upstream"
        } else {
            println!(
                "[ohf-modemd] RX Audio Check: peak={pk:.3} rms={rm:.3} (OK — live audio detected)"
            );
            "ok"
        };
        if let Some(ref l) = logger {
            let mut fields = JsonMap::new();
            fields.insert("status".into(), json!(rx_status));
            fields.insert("peak".into(), json!((pk * 10000.0).round() / 10000.0));
            fields.insert("rms".into(), json!((rm * 10000.0).round() / 10000.0));
            if let Some(rc) = probe.rail_clip {
                fields.insert("rail_samples".into(), json!(rc.rail_samples));
                fields.insert("near_rail_samples".into(), json!(rc.near_rail_samples));
                if rc.skipped_tonal {
                    fields.insert("rail_check".into(), json!("skipped_tonal"));
                }
                if rc.density_ratio.is_finite() {
                    fields.insert(
                        "rail_ratio".into(),
                        json!((rc.density_ratio * 10.0).round() / 10.0),
                    );
                }
            }
            l.log_event("rx_audio_check", fields);
        }
    }

    let cw_id_enabled = !cli.no_cw_id;
    let mut ecfg = EngineConfig::new(&cli.callsign);
    ecfg.initial_gear = GearId::from_str_id(&cli.initial_gear).unwrap_or(GearId::G2);
    ecfg.min_gear = GearId::from_str_id(&cli.min_gear).unwrap_or(GearId::G0);
    ecfg.max_gear = GearId::from_str_id(&cli.max_gear).unwrap_or(GearId::G7);
    ecfg.ack_timeout_sec = cli.ack_timeout;
    ecfg.max_link_timeouts = cli.max_link_timeouts;
    ecfg.narrow_only = cli.narrow_only;
    ecfg.narrow_locked = Some(cli.narrow_only);
    ecfg.unattended = cli.unattended;
    ecfg.monitor_dgrams = cli.monitor;
    ecfg.ignore_busy = cli.ignore_busy;
    ecfg.auto_ack_anycast_dgrams = cli.auto_ack_anycast;
    ecfg.tx_expire_sec = cli.tx_expire_sec;
    ecfg.cw_id_enabled = cw_id_enabled;
    ecfg.cw_id_wpm = cli.cw_id_wpm;
    ecfg.cw_id_tone_hz = cli.cw_id_tone_hz;
    let norm_auto_bands = match ohf_l2::normalize_auto_bands(&cli.auto_bands) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[ohf-modemd] Invalid --auto-bands: {e}");
            if let Some(m) = managed_rigctld {
                m.stop();
            }
            return ExitCode::from(2);
        }
    };
    ecfg.bandplan_profile = bandplan_profile;
    ecfg.enforce_bandplan = cli.enforce_bandplan;
    ecfg.qsy_config.auto_accept_same_band = !cli.no_qsy_auto_same_band;
    ecfg.qsy_config.auto_bands = norm_auto_bands;

    let engine = match OpenHFLinkEngine::new(ecfg, Arc::clone(&backend), None, logger.clone()) {
        Ok(e) => Arc::new(e),
        Err(e) => {
            eprintln!("[ohf-modemd] Failed to initialize L2 engine: {e}");
            if let Some(m) = managed_rigctld {
                m.stop();
            }
            return ExitCode::FAILURE;
        }
    };
    let _ = engine.set_busy_settings(Some(busy_preset), Some(busy_extra), "startup");

    for tg in &cli.talkgroups {
        let trimmed = tg.trim();
        if trimmed.is_empty() {
            continue;
        }
        match engine.join_talkgroup(trimmed) {
            Ok(norm) => println!("[ohf-modemd] Joined talkgroup {norm}"),
            Err(e) => eprintln!("[ohf-modemd] Ignoring invalid --talkgroup {trimmed:?}: {e}"),
        }
    }
    if cli.relay {
        match engine.set_relay_enabled(true) {
            Ok(_) => println!("[ohf-modemd] Attended 1-hop skip-zone relay ENABLED"),
            Err(e) => eprintln!("[ohf-modemd] Could not enable --relay: {e}"),
        }
    }

    if cli.ignore_busy {
        println!(
            "[ohf-modemd] --ignore-busy ACTIVE: the busy detector will not hold back TX. Listen before transmitting!"
        );
    }
    if cli.unattended {
        let cat_ok = backend.has_live_cat_freq();
        let dial_f = backend.get_dial_freq_hz();
        if !cat_ok || dial_f.is_none() {
            println!(
                "[ohf-modemd] --unattended ACTIVE: live CAT dial frequency is currently UNKNOWN — all RF transmissions will be BLOCKED until CAT reports an authorized frequency (§ 97.221 / § 97.203)."
            );
        } else if let Some(df) = dial_f {
            println!(
                "[ohf-modemd] --unattended ACTIVE: live CAT dial={:.4} MHz (enforcing § 97.221(b)/(c)(2), § 97.203(d), and § 97.305(c) centrally).",
                df / 1e6
            );
        }
    }

    let bcn_caps = parse_beacon_caps(&cli.beacon_caps);
    if !cli.grid.trim().is_empty() || cli.beacon_interval > 0.0 {
        engine.configure_beacon(
            cli.grid.trim(),
            cli.pwr_dbm,
            cli.beacon_interval,
            bcn_caps,
            true,
            USB_CARRIER_HZ as f64,
        );
    }

    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_reason: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let request_stop: Arc<dyn Fn(&str) + Send + Sync> = {
        let sf = Arc::clone(&stop_flag);
        let sr = Arc::clone(&stop_reason);
        Arc::new(move |reason: &str| {
            let mut g = sr.lock().unwrap();
            if g.is_empty() {
                *g = reason.to_owned();
            }
            sf.store(true, Ordering::SeqCst);
        })
    };
    // Install the signal handler before announcing readiness, so a stop request can never arrive unhandled.
    // `ctrlc` is built with its `termination` feature: SIGINT, SIGTERM and SIGHUP on Unix all take the clean
    // shutdown path below (engine stop, PTT off), not an immediate exit that could leave the radio keyed.
    {
        #[cfg(unix)]
        let sighup_was_ignored = sighup_is_ignored();
        let req_stop_sig = Arc::clone(&request_stop);
        if let Err(e) = ctrlc::set_handler(move || {
            req_stop_sig("signal SIGINT/SIGTERM/SIGHUP");
        }) {
            eprintln!("[ohf-modemd] WARNING: could not install signal handler ({e}); use the SHUTDOWN command to stop cleanly");
        }
        // `ctrlc` replaces every disposition: keep SIGHUP ignored when started under `nohup`.
        #[cfg(unix)]
        if sighup_was_ignored {
            ignore_sighup();
        }
    }

    // Optional OHFT binary telemetry server (:7351)
    let telemetry: Option<Arc<OhftTelemetryServer>> = if cli.telemetry_port >= 0 {
        let be_flags = Arc::clone(&backend);
        let eng_flags = Arc::clone(&engine);
        let flags_fn = Arc::new(move || -> u8 {
            let mut f = 0u8;
            if be_flags.is_tx_active() {
                f |= state_flags::PTT;
            }
            if be_flags.is_channel_busy() {
                f |= state_flags::BUSY;
            }
            if be_flags.is_burst_active() {
                f |= state_flags::RX_SYNC;
            }
            if eng_flags.is_narrow_only() {
                f |= state_flags::NARROW_ONLY;
            }
            if eng_flags.is_calibrating_tx() {
                f |= state_flags::TX_CALIBRATE;
            }
            f
        });
        match OhftTelemetryServer::start(
            &cli.host,
            cli.telemetry_port as u16,
            cli.waterfall_fps,
            Some(flags_fn),
        ) {
            Ok(srv) => Some(Arc::new(srv)),
            Err(e) => {
                eprintln!("[ohf-modemd] Failed to bind OHFT telemetry server: {e}");
                if let Some(m) = managed_rigctld {
                    m.stop();
                }
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };

    if let Some(ref telem) = telemetry {
        let t_burst = Arc::clone(telem);
        let local_cs = engine.local_callsign();
        engine.update_callbacks(|cbs| {
            cbs.on_burst_telemetry = Some(Arc::new(move |rx, spot| {
                let gear_s = spot
                    .get("gear")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("G2")
                    .to_ascii_uppercase();
                let g_idx = GearId::from_str_id(&gear_s).map_or(2, |g| g as u8);
                let carrier_hz = spot
                    .get("carrier_hz")
                    .and_then(JsonValue::as_f64)
                    .unwrap_or(1500.0) as f32;
                let snr_db = spot.get("snr_db").and_then(JsonValue::as_f64).unwrap_or(0.0) as f32;
                let evm_db = spot.get("evm_db").and_then(JsonValue::as_f64).unwrap_or(0.0) as f32;
                if !rx.eq_symbols.is_empty() {
                    t_burst.emit_constellation(
                        g_idx,
                        rx.rv,
                        carrier_hz,
                        snr_db,
                        evm_db,
                        &rx.eq_symbols,
                    );
                }
                let is_narrow = rx
                    .header
                    .as_ref()
                    .map_or_else(|| spot.get("mode").and_then(JsonValue::as_str) == Some("OHF500"), |h| h.narrow_mode);
                let is_bcn = rx
                    .header
                    .as_ref()
                    .map_or_else(|| spot.get("ftype").and_then(JsonValue::as_str) == Some("BEACON"), |h| h.is_beacon);
                let mut tflags = tag_flags::CRC_OK;
                if is_narrow {
                    tflags |= tag_flags::NARROW;
                }
                if is_bcn {
                    tflags |= tag_flags::BEACON;
                }
                let dst = spot.get("dst").and_then(JsonValue::as_str).unwrap_or("");
                if dst.eq_ignore_ascii_case(&local_cs) {
                    tflags |= tag_flags::TO_US;
                }
                let grid = spot.get("tx_grid").and_then(JsonValue::as_str).unwrap_or("");
                let lbl = if grid.is_empty() {
                    format!("{gear_s} {snr_db:+.0}dB")
                } else {
                    format!("{gear_s} {snr_db:+.0}dB {grid}")
                };
                let src = spot.get("src").and_then(JsonValue::as_str).unwrap_or("");
                t_burst.emit_waterfall_tag(
                    if is_narrow { 1.5 } else { 0.8 },
                    carrier_hz,
                    if is_narrow { 450.0 } else { 2600.0 },
                    snr_db,
                    g_idx,
                    tflags,
                    src,
                    &lbl,
                );
            }));
        });
    }

    engine.update_callbacks(|cbs| {
        cbs.on_trace = Some(Arc::new(|line| println!("{line}")));
    });

    let rx_dir = (!cli.rx_dir.trim().is_empty()).then(|| PathBuf::from(cli.rx_dir.trim()));
    let api = Arc::new(match L2ApiServer::start(
        Arc::clone(&engine),
        &cli.host,
        cli.api_port,
        rx_dir.clone(),
        telemetry.clone(),
        Some(Arc::clone(&request_stop)),
    ) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("[ohf-modemd] Failed to bind L2 API server: {e}");
            if let Some(m) = managed_rigctld {
                m.stop();
            }
            return ExitCode::FAILURE;
        }
    });

    // Parallel Deep-SNR OHFD30/60/120 RX worker + durable JSONL decode logger + rolling IQ debug capture.
    let ohfd_log_dir = if !log_dir_str.is_empty() {
        PathBuf::from(&log_dir_str)
    } else {
        PathBuf::from("ohf_logs")
    };
    let ohfd_enabled = cli.ohfd && !cli.no_ohfd;
    let igate_slot: Arc<std::sync::Mutex<Option<Arc<ohf_igate::OhfIgate>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let ohfd_service: Option<Arc<ohfd::OhfdService>> = {
        let eng_dial = Arc::clone(&engine);
        let api_ev = Arc::clone(&api);
        let telem_ev = telemetry.clone();
        let igate_ev = Arc::clone(&igate_slot);
        let rep_call = engine.local_callsign();
        let rep_grid = cli.grid.clone();
        // The station callsign can change live (TNC `MYCALL`), so read it per decode.
        let eng_call = Arc::clone(&engine);
        match ohfd::OhfdService::start(
            ohfd_enabled,
            cli.ohfd_center_hz as f64,
            cli.ohfd_save_captures,
            ohfd_log_dir,
            rep_call.clone(),
            rep_grid.clone(),
            Arc::new(move || eng_dial.get_status().dial_freq_hz),
            Arc::new(move |evt| {
                if let ohf_proto::ServerEvent::OhfdRx {
                    ts_utc,
                    frame_start_utc,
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
                } = &evt
                {
                    if let Some(ref t) = telem_ev {
                        let bw = match tier.as_str() {
                            "OHFD30" => 50.0,
                            "OHFD60" => 25.0,
                            _ => 12.5,
                        };
                        let lbl = format!(
                            "{tier} {snr_2500_db:+.0}dB {}",
                            grid.as_deref().unwrap_or("NO_FIX")
                        );
                        t.emit_waterfall_tag(
                            4.0,
                            *carrier_hz + 0.5 * bw,
                            bw,
                            *snr_2500_db,
                            0,
                            ohf_proto::tag_flags::BEACON
                                | ohf_proto::tag_flags::CRC_OK
                                | ohf_proto::tag_flags::NARROW,
                            full_callsign,
                            &lbl,
                        );
                    }
                    if let Some(ref ig) = *igate_ev.lock().unwrap() {
                        ig.submit_ohfd(ohf_igate::OhfdDecodeEvent {
                            ts_utc: ts_utc.clone(),
                            frame_start_utc: frame_start_utc.clone(),
                            reporter_callsign: eng_call.local_callsign(),
                            reporter_grid: rep_grid.clone(),
                            mode: tier.clone(),
                            rf_freq_hz: *rf_freq_hz,
                            carrier_hz: *carrier_hz as f64,
                            snr_2500_db: *snr_2500_db as f64,
                            drift_hz_per_min: *drift_hz_per_min as f64,
                            decoder_stage: decoder_stage.clone(),
                            full_callsign: full_callsign.clone(),
                            grid: grid.clone(),
                            power_dbm: *power_dbm,
                            seq: *seq,
                            schema: *schema,
                            payload: payload.clone(),
                            raw_hex: raw_hex.clone(),
                        });
                    }
                }
                api_ev.broadcast_server_event(&evt);
            }),
            logger.clone(),
        ) {
            Ok(svc) => {
                let svc = Arc::new(svc);
                let (tx_fn, abort_fn): (api_srv::OhfdTxFn, api_srv::OhfdAbortFn) =
                    if let Some(ref sc) = soundcard_backend {
                        let sc_tx = Arc::clone(sc);
                        let sc_ab = Arc::clone(sc);
                        (
                            Arc::new(move |audio: &[f64], abort: &AtomicBool| {
                                sc_tx.transmit_long_beacon(audio, abort)
                            }),
                            // Beacon-scoped: never aborts an engine frame (PR #100 review).
                            Arc::new(move || sc_ab.abort_long_beacon()),
                        )
                    } else if let Some(ref ub) = udp_backend {
                        let ub_tx = Arc::clone(ub);
                        (
                            Arc::new(move |audio: &[f64], abort: &AtomicBool| {
                                ub_tx.transmit_long_beacon(audio, abort)
                            }),
                            // The UDP beacon polls its abort flag during its air time.
                            Arc::new(|| {}),
                        )
                    } else {
                        (Arc::new(|_audio: &[f64], _abort: &AtomicBool| false), Arc::new(|| {}))
                    };
                engine.set_ohfd_guard_band_hz(ohfd::ohfd_guard_band_hz(
                    ohfd_enabled,
                    cli.ohfd_center_hz as f64,
                ));
                let eng_pause = Arc::clone(&engine);
                // Polled per audio block once the scan cooldown elapses: use the cheap accessor,
                // not a full `get_status()` snapshot.
                svc.set_pause_scans_fn(Some(Arc::new(move || eng_pause.ohfd_scans_should_pause())));
                api.set_ohfd(Arc::clone(&svc), tx_fn, abort_fn);
                Some(svc)
            }
            Err(e) => {
                eprintln!("[ohf-modemd] Failed to start OHFD deep-SNR service: {e}");
                None
            }
        }
    };

    if telemetry.is_some() || ohfd_service.is_some() {
        let t_tap = telemetry.clone();
        let o_tap = ohfd_service.clone();
        let tap_cb: ohf_rig::AudioTapFn = Arc::new(move |samples: &[f64], is_tx: bool| {
            if let Some(ref t) = t_tap {
                t.push_audio(samples, is_tx);
            }
            if let Some(ref o) = o_tap {
                o.push_audio(samples, is_tx);
            }
        });
        if let Some(ref sc) = soundcard_backend {
            sc.set_audio_tap(Some(Arc::clone(&tap_cb)));
        }
        if let Some(ref ub) = udp_backend {
            ub.set_audio_tap(Some(tap_cb));
        }
    }

    let tnc = if cli.tnc_ctrl_port > 0 {
        let vara_ver = (!cli.tnc_vara_version.trim().is_empty())
            .then_some(cli.tnc_vara_version.as_str());
        match WinlinkTncShim::start_with_version(
            Arc::clone(&engine),
            &cli.host,
            cli.tnc_ctrl_port,
            cli.tnc_data_port,
            vara_ver,
        ) {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!(
                    "[ohf-modemd] WARNING: Could not bind Winlink TNC shim on {}:{}/{} ({e}); continuing with Winlink TNC disabled.",
                    cli.host, cli.tnc_ctrl_port, cli.tnc_data_port
                );
                if let Some(ref l) = logger {
                    let mut m = JsonMap::new();
                    m.insert("host".into(), json!(cli.host));
                    m.insert("ctrl_port".into(), json!(cli.tnc_ctrl_port));
                    m.insert("data_port".into(), json!(cli.tnc_data_port));
                    m.insert("error".into(), json!(e.to_string()));
                    l.log_event("winlink_bind_failed", m);
                }
                None
            }
        }
    } else {
        None
    };

    let kiss = if cli.kiss_port > 0 {
        match KissTncServer::start(Arc::clone(&engine), &cli.host, cli.kiss_port) {
            Ok(k) => Some(k),
            Err(e) => {
                eprintln!("[ohf-modemd] Failed to bind KISS TNC server: {e}");
                if let Some(m) = managed_rigctld {
                    m.stop();
                }
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };

    let pskreporter: Option<Arc<PskReporter>> = if cli.pskreporter && !cli.no_pskreporter {
        if udp_backend_blocks_live_reporting(
            &cli.backend,
            &cli.pskreporter_host,
            cli.pskreporter_port,
        ) {
            eprintln!(
                "[ohf-modemd] PSKReporter: skipped because --backend udp is a simulated link; live reporting to report.pskreporter.info is disabled (use a loopback or custom test host to test)"
            );
            if let Some(ref l) = logger {
                let mut m = JsonMap::new();
                let (psk_host, psk_port) =
                    psk_effective_target(&cli.pskreporter_host, cli.pskreporter_port);
                m.insert("status".into(), json!("skipped_udp"));
                m.insert("host".into(), json!(psk_host));
                m.insert("port".into(), json!(psk_port));
                l.log_event("pskreporter", m);
            }
            None
        } else {
            let psk_cfg = PskReporterConfig {
                enabled: true,
                host: cli.pskreporter_host.clone(),
                port: cli.pskreporter_port,
                mode: cli.pskreporter_mode.clone(),
                receiver_callsign: engine.local_callsign(),
                receiver_locator: cli.grid.trim().to_owned(),
                decoder_software: format!("open-hf-2800 {}", build_version()),
                antenna: cli.pskreporter_antenna.trim().to_owned(),
                rig: cli.pskreporter_rig.trim().to_owned(),
                include_hdr_only: cli.pskreporter_include_hdr_only,
            };
            let event_sink: Option<PskEventSink> = logger.as_ref().map(|l| {
                let l_psk = Arc::clone(l);
                Arc::new(move |fields| l_psk.log_event("pskreporter", fields)) as PskEventSink
            });
            PskReporter::start_with_event_sink(psk_cfg, event_sink).map(Arc::new)
        }
    } else {
        None
    };

    // Report whether the daemon was *started* with PSKReporter enabled (excluding simulated UDP
    // live-host skips, which never start a reporter on restart either), not whether a reporter is
    // currently unpaused: a paused reporter (missing grid or invalid callsign) is not fixed by
    // restarting, so clients must not see it as a saved-vs-running mismatch.
    let psk_enabled_effective = cli.pskreporter
        && !cli.no_pskreporter
        && !udp_backend_blocks_live_reporting(
            &cli.backend,
            &cli.pskreporter_host,
            cli.pskreporter_port,
        );
    api.set_pskreporter_active(psk_enabled_effective);
    if let Some(ref psk) = pskreporter {
        attach_pskreporter_callbacks(&engine, &backend, psk);
    }

    let igate: Option<Arc<ohf_igate::OhfIgate>> = {
        let aprs_on = cli.aprs_igate && !cli.no_aprs_igate;
        let sondehub_on = cli.sondehub && !cli.no_sondehub;
        let psk_ohfd_on = cli.pskreporter_ohfd && !cli.no_pskreporter_ohfd;
        let pass_opt = if !cli.aprs_passcode.trim().is_empty() {
            Some(cli.aprs_passcode.trim().to_owned())
        } else {
            std::env::var("OHF_APRS_PASSCODE")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        let mut notices = Vec::new();
        if aprs_on && pass_opt.is_none() {
            notices.push("APRS-IS iGate paused: set OHF_APRS_PASSCODE (or --aprs-passcode) for ohf-modemd");
        }
        if psk_ohfd_on && pskreporter.is_none() {
            notices.push("PSKReporter OHFD paused: --pskreporter-ohfd requires --pskreporter");
        }
        api.set_igate_daemon_status(
            aprs_on.then_some(pass_opt.is_some()),
            (!notices.is_empty()).then(|| notices.join("; ")),
        );
        for n in &notices {
            eprintln!("[ohf-modemd] {n}");
        }
        let psk_fwd: Option<ohf_igate::PskForwardFn> = pskreporter.as_ref().map(|p| {
            let p_c = Arc::clone(p);
            Arc::new(move |ev: &ohf_igate::OhfdDecodeEvent| {
                let spot = json!({
                    "src": ev.full_callsign,
                    "rf_freq_hz": ev.rf_freq_hz,
                    "snr_db": ev.snr_2500_db,
                    "tx_grid": ev.grid,
                    "mode": ev.mode,
                });
                p_c.submit_ohfd_spot_json(&spot)
            }) as ohf_igate::PskForwardFn
        });
        let ig_sink: Option<ohf_igate::IgateEventSink> = logger.as_ref().map(|l| {
            let l_ig = Arc::clone(l);
            Arc::new(move |fields| l_ig.log_event("igate", fields)) as ohf_igate::IgateEventSink
        });
        let ig_cfg = ohf_igate::IgateConfig {
            local_callsign: engine.local_callsign(),
            local_grid: cli.grid.trim().to_owned(),
            software_version: build_version(),
            aprs_enabled: aprs_on,
            aprs_host: cli.aprs_host.clone(),
            aprs_port: cli.aprs_port,
            aprs_passcode: pass_opt,
            sondehub_enabled: sondehub_on,
            sondehub_url: cli.sondehub_url.clone(),
            pskreporter_ohfd_enabled: psk_ohfd_on,
            min_dedupe_sec: ohf_igate::DEFAULT_DEDUPE_SEC,
            simulated_udp_block: cli.backend.trim().eq_ignore_ascii_case("udp"),
            callsign_source: {
                let eng_cs = Arc::clone(&engine);
                Some(Arc::new(move || eng_cs.local_callsign()) as ohf_igate::CallsignSourceFn)
            },
        };
        ohf_igate::OhfIgate::start(ig_cfg, psk_fwd, ig_sink).map(Arc::new)
    };
    if let Some(ref ig) = igate {
        api.set_igate(Arc::clone(ig));
        *igate_slot.lock().unwrap() = Some(Arc::clone(ig));
        let ig_dg = Arc::clone(ig);
        engine.update_callbacks(|cbs| {
            let prev_dg = cbs.on_dgram_rx.take();
            cbs.on_dgram_rx = Some(Arc::new(move |src, stream_id, payload, snr_db| {
                if stream_id == (ohf_proto::StreamId::Aprs as u8) {
                    ig_dg.submit_tnc2(&src.format_call(), &payload);
                }
                if let Some(ref prev) = prev_dg {
                    prev(src, stream_id, payload, snr_db);
                }
            }));
        });
    }

    engine.start();

    let mut banner = format!(
        "[ohf-modemd] Callsign={} | Backend={} | PTT={} | Gear={}..{} | L2-API={}:{}",
        engine.local_callsign(),
        cli.backend,
        cli.ptt,
        cli.initial_gear,
        cli.max_gear,
        cli.host,
        api.bound_port()
    );
    if let Some(ref t) = telemetry {
        banner.push_str(&format!(" | OHFT={}:{}@{}Hz", cli.host, t.bound_port(), t.fps()));
    }
    if let Some(ref w) = tnc {
        banner.push_str(&format!(
            " | Winlink-TNC={}:{}/{}",
            cli.host,
            w.bound_ctrl_port(),
            w.bound_data_port()
        ));
    }
    if let Some(ref k) = kiss {
        banner.push_str(&format!(" | KISS={}:{}", cli.host, k.bound_port()));
    }
    if let Some(ref psk) = pskreporter {
        banner.push_str(&format!(" | PSKReporter={}", psk.target_summary()));
    }
    if igate.is_some() {
        banner.push_str(" | iGate=active");
    }
    if let Some(ref d) = rx_dir {
        banner.push_str(&format!(" | Inbox={}", d.display()));
    }
    if let Some(ref l) = logger {
        banner.push_str(&format!(" | Log={}", l.log_path.display()));
    }
    println!("{banner}");

    if cli.supervised {
        let ready = json!({
            "api_port": api.bound_port(),
            "telemetry_port": telemetry.as_ref().map_or(0, |t| t.bound_port()),
            "winlink_ctrl_port": tnc.as_ref().map(|w| w.bound_ctrl_port()),
            "winlink_data_port": tnc.as_ref().map(|w| w.bound_data_port()),
            "kiss_port": kiss.as_ref().map(|k| k.bound_port()),
            "pid": std::process::id(),
            "version": env!("CARGO_PKG_VERSION"),
        });
        println!("OHF_READY {ready}");
        let _ = io::stdout().flush();

        let req_stop_stdin = Arc::clone(&request_stop);
        let _ = thread::Builder::new()
            .name("ohf-supervised-stdin".into())
            .spawn(move || {
                let mut stdin = io::stdin();
                let mut buf = [0u8; 64];
                loop {
                    match stdin.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
                req_stop_stdin("GUI closed (stdin EOF)");
            });
    }

    while !stop_flag.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(100));
    }

    let reason = {
        let g = stop_reason.lock().unwrap();
        if g.is_empty() {
            "shutdown".to_owned()
        } else {
            g.clone()
        }
    };
    println!("[ohf-modemd] Shutting down ({reason})...");
    if let Some(ref l) = logger {
        let st = engine.get_status();
        let mut fields = JsonMap::new();
        fields.insert("reason".into(), json!(reason));
        fields.insert("cat_rig_model".into(), json!(st.cat_rig_model));
        fields.insert("cat_rig_name".into(), json!(st.cat_rig_name));
        fields.insert(
            "dial_freq_hz".into(),
            json!(st.dial_freq_hz.map(|f| f.round() as i64)),
        );
        fields.insert("tx_check".into(), json!(st.tx_check));
        fields.insert("frames_tx".into(), json!(st.frames_tx));
        fields.insert("frames_rx".into(), json!(st.frames_rx));
        fields.insert("harq_repairs_tx".into(), json!(st.harq_repairs_tx));
        fields.insert("harq_repairs_rx".into(), json!(st.harq_repairs_rx));
        fields.insert("bytes_tx_app".into(), json!(st.bytes_tx_app));
        fields.insert("bytes_rx_app".into(), json!(st.bytes_rx_app));
        fields.insert("bytes_tx_wire".into(), json!(st.bytes_tx_wire));
        fields.insert("narrow_only".into(), json!(st.narrow_only));
        fields.insert("profile_id".into(), json!(st.profile_id));
        fields.insert("enforce_bandplan".into(), json!(st.enforce_bandplan));
        fields.insert("status".into(), json!(st));
        l.log_event("shutdown", fields);
    }
    engine.stop();
    if let Some(ref o) = ohfd_service {
        o.close();
    }
    if let Some(ref ig) = igate {
        ig.stop();
    }
    if let Some(ref psk) = pskreporter {
        psk.stop();
    }
    api.stop();
    if let Some(ref k) = kiss {
        k.stop();
    }
    if let Some(ref w) = tnc {
        w.stop();
    }
    if let Some(ref t) = telemetry {
        t.stop();
    }
    if let Some(ref sc) = soundcard_backend {
        sc.close();
    }
    if let Some(ref ub) = udp_backend {
        ub.close();
    }
    if let Some(ref m) = managed_rigctld {
        m.stop();
    }
    if let Some(ref l) = logger {
        l.log_event("shutdown_complete", JsonMap::new());
        l.close();
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::build_version_from;
    use std::fs;

    #[test]
    fn build_version_reads_sibling_then_usr_share_then_falls_back() {
        let root = std::env::temp_dir().join(format!("ohf-buildver-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let bin = root.join("usr").join("bin");
        let share = root.join("usr").join("share").join("open-hf-2800");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&share).unwrap();

        assert_eq!(build_version_from(None), env!("CARGO_PKG_VERSION"));
        assert_eq!(build_version_from(Some(&bin)), env!("CARGO_PKG_VERSION"));

        // System package layout: /usr/bin/ohf-modemd + /usr/share/open-hf-2800/BUILD-VERSION.txt
        fs::write(share.join("BUILD-VERSION.txt"), "0.5.0-beta.1-dev.abc1234\n").unwrap();
        assert_eq!(build_version_from(Some(&bin)), "0.5.0-beta.1-dev.abc1234");

        // A label next to the executable (bundles) wins; a blank one is ignored.
        fs::write(bin.join("BUILD-VERSION.txt"), "  \n").unwrap();
        assert_eq!(build_version_from(Some(&bin)), "0.5.0-beta.1-dev.abc1234");
        fs::write(bin.join("BUILD-VERSION.txt"), "0.5.0-beta.1\n").unwrap();
        assert_eq!(build_version_from(Some(&bin)), "0.5.0-beta.1");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn narrow_slots_arg_reports_entries_the_detector_would_drop_issue_69() {
        use crate::parse_narrow_slots_arg;
        assert_eq!(parse_narrow_slots_arg(""), (vec![], vec![]));
        assert_eq!(parse_narrow_slots_arg("Default").0, vec![600.0, 1150.0, 1700.0, 2250.0]);
        let (kept, dropped) = parse_narrow_slots_arg("600, 1150,1150.5,1700,3250,abc,100");
        assert_eq!(kept, vec![600.0, 1150.0, 1700.0]);
        assert_eq!(dropped, vec!["1150.5", "3250", "abc", "100"]);
        let nine: Vec<String> = (0..9).map(|i| (300 + i * 250).to_string()).collect();
        let (kept, dropped) = parse_narrow_slots_arg(&nine.join(","));
        assert_eq!(kept.len(), 8);
        assert_eq!(dropped, vec!["2300"]);
    }

    #[test]
    fn list_audio_shows_no_index_for_pipewire_devices() {
        let mut d = ohf_proto::AudioDeviceInfo {
            id: "FTdx10, PipeWire".into(),
            name: "FTdx10".into(),
            is_default: false,
            sample_rates: vec![48_000],
            hostapi: Some("PipeWire".into()),
            index: None,
        };
        // A bare "0" would select cpal device 0, not this node: never print one.
        assert_eq!(crate::list_audio_line(&d), "  [--] \"FTdx10, PipeWire\" (default=false, sr=48000 Hz)");
        d.id = "USB Audio CODEC, ALSA".into();
        d.index = Some(3);
        assert_eq!(crate::list_audio_line(&d), "  [ 3] \"USB Audio CODEC, ALSA\" (default=false, sr=48000 Hz)");
    }

    #[test]
    fn cli_pskreporter_flags_default_off_and_respect_overrides() {
        use clap::Parser;
        use super::Cli;

        let default_cli = Cli::try_parse_from(["ohf-modemd"]).unwrap();
        assert!(!default_cli.pskreporter, "pskreporter must default to off");
        assert!(!default_cli.no_pskreporter);
        assert_eq!(default_cli.pskreporter_host, "report.pskreporter.info");
        assert_eq!(default_cli.pskreporter_port, 4739);
        assert_eq!(default_cli.pskreporter_mode, "");
        assert!(default_cli.pskreporter_antenna.is_empty());
        assert!(default_cli.pskreporter_rig.is_empty());
        assert!(!default_cli.pskreporter_include_hdr_only);

        let on_cli = Cli::try_parse_from([
            "ohf-modemd",
            "--pskreporter",
            "--pskreporter-host",
            "127.0.0.1",
            "--pskreporter-port",
            "14739",
            "--pskreporter-mode",
            "OHF2800",
            "--pskreporter-antenna",
            "EFHW 40-10",
            "--pskreporter-rig",
            "Flex 6400",
            "--pskreporter-include-hdr-only",
        ])
        .unwrap();
        assert!(on_cli.pskreporter && !on_cli.no_pskreporter);
        assert_eq!(on_cli.pskreporter_host, "127.0.0.1");
        assert_eq!(on_cli.pskreporter_port, 14739);
        assert_eq!(on_cli.pskreporter_mode, "OHF2800");
        assert_eq!(on_cli.pskreporter_antenna, "EFHW 40-10");
        assert_eq!(on_cli.pskreporter_rig, "Flex 6400");
        assert!(on_cli.pskreporter_include_hdr_only);

        let overridden_off =
            Cli::try_parse_from(["ohf-modemd", "--pskreporter", "--no-pskreporter"]).unwrap();
        assert!(!(overridden_off.pskreporter && !overridden_off.no_pskreporter));

        let overridden_on =
            Cli::try_parse_from(["ohf-modemd", "--no-pskreporter", "--pskreporter"]).unwrap();
        assert!(overridden_on.pskreporter && !overridden_on.no_pskreporter);

        // Hyphen-leading antenna/rig values work cleanly when passed via `--flag=value`.
        let hyphen_cli = Cli::try_parse_from([
            "ohf-modemd",
            "--pskreporter",
            "--pskreporter-antenna=-3 dB loop",
            "--pskreporter-rig=--custom rig",
        ])
        .unwrap();
        assert_eq!(hyphen_cli.pskreporter_antenna, "-3 dB loop");
        assert_eq!(hyphen_cli.pskreporter_rig, "--custom rig");
    }

    #[test]
    fn cli_igate_flags_default_off_and_respect_overrides() {
        use super::Cli;
        use clap::Parser;
        let def = Cli::try_parse_from(["ohf-modemd"]).unwrap();
        assert!(!def.aprs_igate && !def.no_aprs_igate);
        assert!(!def.sondehub && !def.no_sondehub);
        assert!(!def.pskreporter_ohfd && !def.no_pskreporter_ohfd);
        assert_eq!(def.aprs_host, "rotate.aprs2.net");
        assert_eq!(def.aprs_port, 14580);
        assert!(def.aprs_passcode.is_empty());

        let on = Cli::try_parse_from([
            "ohf-modemd",
            "--aprs-igate",
            "--aprs-host",
            "127.0.0.1",
            "--aprs-port",
            "14581",
            "--sondehub",
            "--pskreporter-ohfd",
        ])
        .unwrap();
        assert!(on.aprs_igate && !on.no_aprs_igate);
        assert!(on.sondehub && !on.no_sondehub);
        assert!(on.pskreporter_ohfd && !on.no_pskreporter_ohfd);
        assert_eq!(on.aprs_host, "127.0.0.1");
        assert_eq!(on.aprs_port, 14581);

        let off = Cli::try_parse_from(["ohf-modemd", "--aprs-igate", "--no-aprs-igate"]).unwrap();
        assert!(!(off.aprs_igate && !off.no_aprs_igate));

        let ro = Cli::try_parse_from(["ohf-modemd", "--aprs-passcode", "-1"]).unwrap();
        assert_eq!(ro.aprs_passcode, "-1");
    }

    #[test]
    fn cli_max_failed_wavs_default_and_overrides() {
        use super::Cli;
        use clap::Parser;
        use ohf_l2::DEFAULT_MAX_FAILED_WAVS;

        let def = Cli::try_parse_from(["ohf-modemd"]).unwrap();
        assert!(!def.save_failed_wavs);
        assert_eq!(def.max_failed_wavs, DEFAULT_MAX_FAILED_WAVS);
        assert_eq!(def.max_failed_wavs, 100);

        let custom = Cli::try_parse_from([
            "ohf-modemd",
            "--save-failed-wavs",
            "--max-failed-wavs",
            "50",
        ])
        .unwrap();
        assert!(custom.save_failed_wavs);
        assert_eq!(custom.max_failed_wavs, 50);

        let unlimited = Cli::try_parse_from([
            "ohf-modemd",
            "--save-failed-wavs",
            "--max-failed-wavs",
            "0",
        ])
        .unwrap();
        assert!(unlimited.save_failed_wavs);
        assert_eq!(unlimited.max_failed_wavs, 0);
    }

    #[test]
    fn pskreporter_callback_chains_existing_on_spot_rx() {
        use std::sync::{Arc, Mutex};
        use std::thread;
        use std::time::{Duration, Instant};
        use ohf_l2::{EngineConfig, L2RigBackend, OpenHFLinkEngine, SimChannelHub};
        use serde_json::{json, Value as JsonValue};

        let hub = SimChannelHub::new();
        let sim = hub.attach("K5PO");
        let backend: Arc<dyn L2RigBackend> = sim;
        let engine = OpenHFLinkEngine::new(
            EngineConfig::new("K5PO"),
            Arc::clone(&backend),
            None,
            None,
        )
        .unwrap();

        let forwarded: Arc<Mutex<Vec<JsonValue>>> = Arc::new(Mutex::new(Vec::new()));
        let fwd_c = Arc::clone(&forwarded);
        engine.update_callbacks(|cbs| {
            cbs.on_spot_rx = Some(Arc::new(move |spot| {
                fwd_c.lock().unwrap().push(spot);
            }));
        });

        let (psk, sent) = crate::pskreporter::tests_support::start_mock_reporter();
        let psk = Arc::new(psk);
        super::attach_pskreporter_callbacks(&engine, &backend, &psk);

        // Invoke the chained on_spot_rx callback directly (offline, zero network)
        let spot = json!({
            "rx_call": "K5PO",
            "src": "NT7S",
            "rf_freq_hz": 14_145_000.0,
            "snr_db": 8.0,
            "tx_grid": "CN85",
        });
        let mut cb = None;
        engine.update_callbacks(|cbs| {
            cb = cbs.on_spot_rx.clone();
        });
        cb.unwrap()(spot.clone());

        assert_eq!(
            forwarded.lock().unwrap().as_slice(),
            &[spot],
            "existing SPOT_RX callback must still receive the spot"
        );
        let has_nt7s_sender_pkt = || {
            sent.lock().unwrap().iter().any(|(_, _, b)| {
                crate::pskreporter::tests_support::packet_has_sender_data(b)
                    && b.windows(4).any(|w| w == b"NT7S")
            })
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while !has_nt7s_sender_pkt() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        psk.stop();
        assert!(
            has_nt7s_sender_pkt(),
            "PSKReporter worker should have encoded a sender data record for NT7S"
        );
    }

    #[test]
    fn pskreporter_include_hdr_only_wires_burst_telemetry_without_double_spotting() {
        use std::sync::{Arc, Mutex};
        use ohf_l2::{EngineConfig, L2RigBackend, OpenHFLinkEngine, SimChannelHub};
        use ohf_phy::HarqRxResult;
        use serde_json::{json, Value as JsonValue};

        let hub = SimChannelHub::new();
        let sim = hub.attach("K5PO");
        let backend: Arc<dyn L2RigBackend> = sim;
        let engine = OpenHFLinkEngine::new(
            EngineConfig::new("K5PO"),
            Arc::clone(&backend),
            None,
            None,
        )
        .unwrap();

        let forwarded_telem: Arc<Mutex<Vec<JsonValue>>> = Arc::new(Mutex::new(Vec::new()));
        let fwd_c = Arc::clone(&forwarded_telem);
        engine.update_callbacks(|cbs| {
            cbs.on_burst_telemetry = Some(Arc::new(move |_rx, spot| {
                fwd_c.lock().unwrap().push(spot);
            }));
        });

        let (psk, sent) =
            crate::pskreporter::tests_support::start_mock_reporter_with_hdr_only(true);
        let psk = Arc::new(psk);
        super::attach_pskreporter_callbacks(&engine, &backend, &psk);

        let mut cb = None;
        engine.update_callbacks(|cbs| {
            cb = cbs.on_burst_telemetry.clone();
        });
        let cb = cb.expect("on_burst_telemetry must be wired when include_hdr_only=true");

        let rx_dummy = HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: false,
            header: None,
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 1,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: 2.0,
            evm_db: -10.0,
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

        // Non-HDR_ONLY bursts must still reach the existing telemetry handler, but NOT be submitted
        // via on_burst_telemetry (they go through on_spot_rx instead).
        let data_burst = json!({
            "ftype": "DATA",
            "src": "W7AW",
            "rf_freq_hz": 14_145_000.0,
            "snr_db": 8.0,
        });
        // HDR_ONLY bursts must reach both the existing telemetry handler AND PSKReporter.
        let hdr_burst = json!({
            "ftype": "HDR_ONLY",
            "src": "K7HDR",
            "rf_freq_hz": 14_145_000.0,
            "snr_db": 1.0,
        });
        cb(rx_dummy.clone(), data_burst.clone());
        cb(rx_dummy, hdr_burst.clone());

        assert_eq!(
            forwarded_telem.lock().unwrap().as_slice(),
            &[data_burst, hdr_burst],
            "existing on_burst_telemetry handler must still receive every burst"
        );

        let has_call = |call: &[u8]| {
            sent.lock().unwrap().iter().any(|(_, _, b)| {
                crate::pskreporter::tests_support::packet_has_sender_data(b)
                    && b.windows(call.len()).any(|w| w == call)
            })
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !has_call(b"K7HDR") && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        psk.stop();

        assert!(has_call(b"K7HDR"), "HDR_ONLY burst should be reported");
        assert!(
            !has_call(b"W7AW"),
            "DATA burst must not be double-submitted via on_burst_telemetry"
        );
    }
}
