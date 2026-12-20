//! One-click privacy-safe diagnostics bundle (`.zip`) & issue-link builders for bug/trial reporting.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use chrono::Utc;
use directories::ProjectDirs;
use serde::Serialize;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::coaching::summarize_channel_health;
use crate::state::AppState;

const MAX_JSONL_LOGS: usize = 2;
const MAX_FAILED_WAVS: usize = 5;
const MAX_SINGLE_WAV_BYTES: u64 = 2_500_000;
/// Default email recipient for testers without a GitHub account.
pub const DEFAULT_REPORT_EMAIL: &str = "milldrum@gmail.com";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportKind {
    Bug,
    Enhancement,
    TrialReport,
}

impl ReportKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Bug => "Bug Report",
            Self::Enhancement => "Enhancement Request",
            Self::TrialReport => "On-Air Trial Report",
        }
    }

    pub fn github_template(self) -> &'static str {
        match self {
            Self::Bug => "bug_report.yml",
            Self::Enhancement => "feature_request.yml",
            Self::TrialReport => "trial_report.yml",
        }
    }

    pub fn subject_prefix(self) -> &'static str {
        match self {
            Self::Bug => "[Bug]",
            Self::Enhancement => "[Enhancement]",
            Self::TrialReport => "[Field Trial]",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DiagnosticReportInput {
    pub kind: ReportKind,
    pub rig_model: String,
    pub band_power: String,
    pub summary: String,
    pub include_failed_wavs: bool,
}

impl Default for DiagnosticReportInput {
    fn default() -> Self {
        Self {
            kind: ReportKind::Bug,
            rig_model: String::new(),
            band_power: String::new(),
            summary: String::new(),
            include_failed_wavs: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExportedBundle {
    pub zip_path: PathBuf,
    pub zip_bytes: u64,
    pub jsonl_count: usize,
    pub wav_count: usize,
}

pub fn reports_dir() -> PathBuf {
    if let Some(dirs) = ProjectDirs::from("org", "open-hf-2800", "open-hf-2800") {
        dirs.data_local_dir().join("reports")
    } else {
        PathBuf::from("ohf_reports")
    }
}

fn sanitize_filename_token(s: &str) -> String {
    let cleaned: String = s
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if cleaned.is_empty() {
        "N0CALL".into()
    } else {
        cleaned
    }
}

fn newest_files(dir: &Path, ext: &str, max_count: usize, max_bytes: Option<u64>) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let matches_ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case(ext))
            .unwrap_or(false);
        if !matches_ext {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if let Some(limit) = max_bytes {
            if meta.len() > limit {
                continue;
            }
        }
        let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        items.push((mtime, path));
    }
    items.sort_by_key(|a| std::cmp::Reverse(a.0));
    items.into_iter().take(max_count).map(|(_, p)| p).collect()
}

pub fn export_diagnostics_bundle(
    state: &AppState,
    daemon_logs: &VecDeque<String>,
    input: &DiagnosticReportInput,
) -> Result<ExportedBundle, std::io::Error> {
    let out_dir = reports_dir();
    export_diagnostics_bundle_to(&out_dir, state, daemon_logs, input)
}

pub fn export_diagnostics_bundle_to(
    out_dir: &Path,
    state: &AppState,
    daemon_logs: &VecDeque<String>,
    input: &DiagnosticReportInput,
) -> Result<ExportedBundle, std::io::Error> {
    let snap = capture_diagnostics_snapshot(state, daemon_logs, input);
    write_diagnostics_bundle(out_dir, &snap, input)
}

/// Everything a diagnostics bundle needs from live state, captured cheaply so the caller can
/// release the `AppState` / daemon-log locks before the (slow) zip write with session logs
/// and WAVs. Pair with [`write_diagnostics_bundle`].
#[derive(Debug, Clone)]
pub struct DiagnosticsSnapshot {
    generated: chrono::DateTime<Utc>,
    call_tok: String,
    report: serde_json::Value,
    daemon_logs: Vec<String>,
    log_dir: String,
}

/// The rig name CAT reports, only while the CAT link is live (a name from a dead link, or one
/// a driver derived from settings, would mislabel the report).
fn live_cat_rig_name(state: &AppState) -> Option<&str> {
    let ls = state.link_status.as_ref()?;
    if ls.cat_live != Some(true) {
        return None;
    }
    ls.cat_rig_name.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// Effective rig name for diagnostics: user-supplied `rig_model` if non-empty,
/// otherwise the live CAT-detected `cat_rig_name`.
fn effective_rig_model(state: &AppState, input: &DiagnosticReportInput) -> String {
    let manual = input.rig_model.trim();
    if !manual.is_empty() {
        return manual.to_owned();
    }
    live_cat_rig_name(state).map(ToOwned::to_owned).unwrap_or_default()
}

/// Capture a [`DiagnosticsSnapshot`] while holding the state and log locks.
pub fn capture_diagnostics_snapshot(
    state: &AppState,
    daemon_logs: &VecDeque<String>,
    input: &DiagnosticReportInput,
) -> DiagnosticsSnapshot {
    let now = Utc::now();
    // Structured report.json (privacy-safe: no tokens/credentials, no arbitrary user paths)
    let coaching_snap = state.coaching.snapshot(Instant::now());
    let channel_health = state.link_status.as_ref().map(summarize_channel_health);
    let efficiency_line = state
        .coaching
        .latest_efficiency(Instant::now())
        .map(|e| e.one_line_summary());
    let cat_rig_model = state
        .link_status
        .as_ref()
        .filter(|s| s.cat_live == Some(true))
        .and_then(|s| s.cat_rig_model);
    let cat_rig_name = live_cat_rig_name(state).map(ToOwned::to_owned);
    let rig_model = effective_rig_model(state, input);
    let tx_check = state.link_status.as_ref().map(|s| &s.tx_check);
    let report = serde_json::json!({
        "schema_version": 1,
        "generated_utc": now.to_rfc3339(),
        "app_version": env!("CARGO_PKG_VERSION"),
        "daemon_core": crate::supervisor::detected_daemon_core(&state.config),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "profile": state.profile_name,
        "report_kind": input.kind,
        "rig_model": rig_model,
        "cat_rig_model": cat_rig_model,
        "cat_rig_name": cat_rig_name,
        "band_power": input.band_power.trim(),
        "summary": input.summary.trim(),
        "station": {
            "callsign": state.config.callsign,
            "grid": state.config.grid,
            "daemon_mode": state.config.daemon_mode,
            "audio_backend": state.config.audio_backend,
            "ptt_kind": state.config.ptt_kind,
            "tx_gain": state.config.tx_gain,
            "tx_gain_by_band": state.config.tx_gain_by_band,
            "narrow_only": state.config.narrow_only,
            "narrow_slots_enabled": state.config.narrow_slots_enabled,
            "cw_id_enabled": state.config.cw_id_enabled,
            "bandplan_profile_id": state.config.bandplan_profile_id,
            "bandplan_profile_source": state.active_bandplan().source.badge(),
            "bandplan_profile_revision": state.active_bandplan().profile.revision,
            "enforce_bandplan": state.config.enforce_bandplan,
            "waterfall_fps": state.config.waterfall_fps,
            "winlink_enabled": state.config.winlink_enabled,
            "ohfd_enabled": state.config.ohfd_enabled,
            "ohfd_center_hz": state.config.ohfd_center_hz,
            "ohfd_tx_backoff_db": state.config.ohfd_tx_backoff_db_clamped(),
            "ohfd_tx_power_mode": state.config.ohfd_tx_power_mode,
            "ohfd_tx_power_dbm": state.config.effective_ohfd_tx_power_dbm(),
            "aprs_igate_enabled": state.config.aprs_igate_enabled,
            "sondehub_enabled": state.config.sondehub_enabled,
            "pskreporter_ohfd_enabled": state.config.pskreporter_ohfd_enabled,
        },
        "igate": {
            "active": state.link_status.as_ref().and_then(|s| s.igate_active),
            "aprs_host": state.config.aprs_host,
            "aprs_port": state.config.aprs_port,
            "aprs_sent": state.link_status.as_ref().map(|s| s.igate_aprs_sent).unwrap_or(0),
            "sondehub_sent": state.link_status.as_ref().map(|s| s.igate_sondehub_sent).unwrap_or(0),
            "psk_forwarded": state.link_status.as_ref().map(|s| s.igate_psk_forwarded).unwrap_or(0),
            "last_error": state.link_status.as_ref().and_then(|s| s.igate_last_error.clone()),
        },
        "ohfd": {
            "enabled": state.link_status.as_ref().and_then(|s| s.ohfd_enabled),
            "center_hz": state.link_status.as_ref().and_then(|s| s.ohfd_center_hz),
            "rx_count": state.link_status.as_ref().map(|s| s.ohfd_rx_count).unwrap_or(0),
            "tx_count": state.link_status.as_ref().map(|s| s.ohfd_tx_count).unwrap_or(0),
            "tx_active": state.link_status.as_ref().map(|s| s.ohfd_tx_active).unwrap_or(false),
            "last_scan_ms": state.link_status.as_ref().and_then(|s| s.ohfd_last_scan_ms),
            "last_error": state.link_status.as_ref().and_then(|s| s.ohfd_last_error.clone()),
            "log_path": state.link_status.as_ref().and_then(|s| s.ohfd_log_path.clone()),
            "recent_rx_in_session": state.ohfd_rx_log.len(),
        },
        "tx_check": tx_check,
        "link_status": state.link_status,
        "channel_health": channel_health,
        "coaching": coaching_snap,
        "session_efficiency_summary": efficiency_line,
        "heard_count": state.heard.len(),
        "transfers_count": state.transfers.len(),
        "measured_waterfall_fps": state.waterfall.measured_fps,
        "gpu_adapter": state.gpu_adapter_info,
        "gpu_is_software": state.gpu_is_software,
    });
    DiagnosticsSnapshot {
        generated: now,
        call_tok: sanitize_filename_token(&state.config.callsign),
        report,
        daemon_logs: daemon_logs.iter().cloned().collect(),
        log_dir: state.config.log_dir.trim().to_owned(),
    }
}

/// Write a diagnostics `.zip` from a snapshot; needs no locks.
pub fn write_diagnostics_bundle(
    out_dir: &Path,
    snap: &DiagnosticsSnapshot,
    input: &DiagnosticReportInput,
) -> Result<ExportedBundle, std::io::Error> {
    fs::create_dir_all(out_dir)?;
    let zip_name = format!(
        "ohf-report-{}-{}.zip",
        snap.call_tok,
        snap.generated.format("%Y%m%d_%H%M%SZ")
    );
    let zip_path = out_dir.join(zip_name);

    let file = File::create(&zip_path)?;
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    // 1. report.json
    let report_json = serde_json::to_vec_pretty(&snap.report)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    zip.start_file("report.json", opts)
        .map_err(std::io::Error::other)?;
    zip.write_all(&report_json)?;

    // 2. Live daemon stdout/stderr tail
    if !snap.daemon_logs.is_empty() {
        zip.start_file("daemon.log", opts)
            .map_err(std::io::Error::other)?;
        for line in &snap.daemon_logs {
            zip.write_all(line.as_bytes())?;
            zip.write_all(b"\n")?;
        }
    }

    // 3. Recent UTC JSONL session logs & optional failed burst WAVs
    let mut jsonl_count = 0usize;
    let mut wav_count = 0usize;
    if !snap.log_dir.is_empty() {
        let log_dir = Path::new(&snap.log_dir);
        let mut added_logs = std::collections::HashSet::<String>::new();
        for log_p in newest_files(log_dir, "jsonl", MAX_JSONL_LOGS, Some(5_000_000)) {
            if let Ok(bytes) = fs::read(&log_p) {
                let fname = log_p
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "session.jsonl".into());
                if added_logs.insert(fname.clone()) {
                    zip.start_file(format!("logs/{fname}"), opts)
                        .map_err(std::io::Error::other)?;
                    zip.write_all(&bytes)?;
                    jsonl_count += 1;
                }
            }
        }
        // Always include the newest OHFD decode JSONL files even if session logs filled MAX_JSONL_LOGS.
        // Filter by `ohfd_decodes_` prefix BEFORE truncating to 2 so >10 newer session logs never crowd them out.
        let mut ohfd_candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
        if let Ok(rd) = fs::read_dir(log_dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                let is_ohfd = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.starts_with("ohfd_decodes_") && n.ends_with(".jsonl"));
                if !is_ohfd {
                    continue;
                }
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if !meta.is_file() || meta.len() > 5_000_000 {
                    continue;
                }
                let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                ohfd_candidates.push((mtime, p));
            }
        }
        ohfd_candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
        let mut ohfd_logs_added = 0usize;
        for (_, log_p) in ohfd_candidates {
            if ohfd_logs_added >= 2 {
                break;
            }
            let fname = log_p
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !added_logs.insert(fname.clone()) {
                continue;
            }
            if let Ok(bytes) = fs::read(&log_p) {
                zip.start_file(format!("logs/{fname}"), opts)
                    .map_err(std::io::Error::other)?;
                zip.write_all(&bytes)?;
                jsonl_count += 1;
                ohfd_logs_added += 1;
            }
        }
        if input.include_failed_wavs {
            let wav_dir = log_dir.join("failed_bursts");
            for wav_p in newest_files(&wav_dir, "wav", MAX_FAILED_WAVS, Some(MAX_SINGLE_WAV_BYTES))
            {
                if let Ok(bytes) = fs::read(&wav_p) {
                    let fname = wav_p
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "failed.wav".into());
                    zip.start_file(format!("failed_bursts/{fname}"), opts)
                        .map_err(std::io::Error::other)?;
                    zip.write_all(&bytes)?;
                    wav_count += 1;
                }
            }
            // Include rolling 800 Hz OHFD IQ captures + metadata for bit-exact reproduction
            let ohfd_dbg_dir = log_dir.join("ohfd_debug");
            for ext in ["cf32", "json"] {
                for dbg_p in newest_files(&ohfd_dbg_dir, ext, 2, Some(2_000_000)) {
                    if let Ok(bytes) = fs::read(&dbg_p) {
                        let fname = dbg_p
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| format!("ohfd_capture.{ext}"));
                        zip.start_file(format!("ohfd_debug/{fname}"), opts)
                            .map_err(std::io::Error::other)?;
                        zip.write_all(&bytes)?;
                    }
                }
            }
        }
    }

    zip.finish().map_err(std::io::Error::other)?;
    let zip_bytes = fs::metadata(&zip_path)?.len();
    Ok(ExportedBundle {
        zip_path,
        zip_bytes,
        jsonl_count,
        wav_count,
    })
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

pub fn format_plain_summary(
    state: &AppState,
    input: &DiagnosticReportInput,
    zip_path: Option<&Path>,
) -> String {
    let tx_evm = state
        .link_status
        .as_ref()
        .and_then(|s| s.tx_check.best_evm_db)
        .map(|e| format!("{e:.1} dB"))
        .unwrap_or_else(|| "none".into());
    let dial = state
        .link_status
        .as_ref()
        .and_then(|s| s.dial_freq_hz)
        .map(|f| format!("{:.4} MHz", f / 1e6))
        .unwrap_or_else(|| "unknown".into());
    let gpu = state
        .gpu_adapter_info
        .as_deref()
        .unwrap_or("unknown");
    let rig_display = match (input.rig_model.trim(), live_cat_rig_name(state)) {
        (m, Some(c)) if !m.is_empty() && !m.eq_ignore_ascii_case(c) => format!("{m} [CAT: {c}]"),
        (m, _) if !m.is_empty() => m.to_owned(),
        (_, Some(c)) => format!("{c} (CAT)"),
        _ => "(specify)".to_owned(),
    };
    let bp = state.active_bandplan();
    let mut s = format!(
        "Callsign: {}\nVersion: ohf-gui {} ({}/{})\nGraphics: {}\nRig: {}\nBand/Power: {} (CAT: {})\nProfile: {} ({}, rev {}) | EnforceBandplan: {}\nPTT: {} | NarrowOnly: {} | tx_check EVM: {}\n\nDetails:\n{}\n",
        state.config.callsign,
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        gpu,
        rig_display,
        if input.band_power.trim().is_empty() { "(specify)" } else { input.band_power.trim() },
        dial,
        bp.profile.id,
        bp.source.badge(),
        bp.profile.revision,
        state.config.enforce_bandplan,
        state.config.ptt_kind.label(),
        state.config.narrow_only,
        tx_evm,
        input.summary.trim(),
    );
    if let Some(eff) = state.coaching.latest_efficiency(Instant::now()) {
        s.push_str(&format!("\n{}\n", eff.one_line_summary()));
    }
    if let Some(p) = zip_path {
        s.push_str(&format!("\nDiagnostics bundle to attach: {}\n", p.display()));
    }
    s
}

pub fn build_github_issue_url(state: &AppState, input: &DiagnosticReportInput) -> String {
    let tmpl = input.kind.github_template();
    let ver = format!(
        "ohf-gui {} ({}/{})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let rig_label = effective_rig_model(state, input);
    let rig = format!(
        "{} ({})",
        rig_label,
        state.config.ptt_kind.label()
    );
    let tx_evm = state
        .link_status
        .as_ref()
        .and_then(|s| s.tx_check.best_evm_db)
        .map(|e| format!("tx_check {e:.1} dB"))
        .unwrap_or_default();
    let band_mode = format!("{} {}", input.band_power.trim(), tx_evm).trim().to_owned();
    let summary = input.summary.trim();
    let call_tok = state.config.callsign.trim().to_ascii_uppercase();
    let call_prefix = if call_tok.is_empty() || call_tok == "N0CALL" {
        String::new()
    } else {
        format!("{call_tok} — ")
    };
    let short_ver = format!("ohf-gui {}", env!("CARGO_PKG_VERSION"));
    let summary_snip: String = summary
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .take(64)
        .collect();
    let issue_title = match input.kind {
        ReportKind::Bug => {
            if !summary_snip.is_empty() {
                format!("[Bug]: {summary_snip} ({short_ver})")
            } else {
                format!("[Bug]: {call_prefix}{short_ver}")
            }
        }
        ReportKind::Enhancement => {
            if !summary_snip.is_empty() {
                format!("[Enhancement]: {summary_snip}")
            } else {
                format!("[Enhancement]: {call_prefix}{short_ver}")
            }
        }
        ReportKind::TrialReport => {
            if !rig_label.is_empty() {
                format!("[Field Trial]: {call_prefix}{rig_label} ({short_ver})")
            } else {
                format!("[Field Trial]: {call_prefix}{short_ver}")
            }
        }
    };

    match input.kind {
        // .github/ISSUE_TEMPLATE/bug_report.yml: summary, rig, os, version, band_mode, repro
        ReportKind::Bug => format!(
            "https://github.com/NT7S/open-hf-2800/issues/new?template={}&title={}&version={}&rig={}&band_mode={}&summary={}",
            percent_encode(tmpl),
            percent_encode(&issue_title),
            percent_encode(&ver),
            percent_encode(rig.trim()),
            percent_encode(&band_mode),
            percent_encode(summary),
        ),
        // .github/ISSUE_TEMPLATE/feature_request.yml: area, problem, proposal
        ReportKind::Enhancement => format!(
            "https://github.com/NT7S/open-hf-2800/issues/new?template={}&title={}&problem={}",
            percent_encode(tmpl),
            percent_encode(&issue_title),
            percent_encode(summary),
        ),
        // .github/ISSUE_TEMPLATE/trial_report.yml: rig, path, metrics, os, notes
        ReportKind::TrialReport => {
            // The template's `rig` field is "Transceiver, Power & Antenna", so the report form's
            // "Band & power" text goes there too (not only into `path`, "Band, Path & Peer").
            let trial_rig = match input.band_power.trim() {
                "" => rig.trim().to_owned(),
                bp => format!("{}, {bp}", rig.trim()),
            };
            let notes = if summary.is_empty() {
                ver.clone()
            } else {
                format!("{summary}\n\n({ver})")
            };
            format!(
                "https://github.com/NT7S/open-hf-2800/issues/new?template={}&title={}&rig={}&path={}&metrics={}&notes={}",
                percent_encode(tmpl),
                percent_encode(&issue_title),
                percent_encode(&trial_rig),
                percent_encode(input.band_power.trim()),
                percent_encode(&tx_evm),
                percent_encode(&notes),
            )
        }
    }
}

pub fn build_mailto_url(
    recipient: &str,
    state: &AppState,
    input: &DiagnosticReportInput,
    zip_path: Option<&Path>,
) -> String {
    let to = if recipient.trim().is_empty() {
        DEFAULT_REPORT_EMAIL
    } else {
        recipient.trim()
    };
    let subj = format!(
        "[open-hf-2800]{} ({})",
        input.kind.subject_prefix(),
        state.config.callsign
    );
    let body = format_plain_summary(state, input, zip_path);
    format!(
        "mailto:{}?subject={}&body={}",
        to,
        percent_encode(&subj),
        percent_encode(&body),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ClientConfig;
    use std::io::Read;

    #[test]
    fn diagnostics_bundle_includes_ohfd_report_jsonl_and_debug_iq() {
        let base = std::env::temp_dir().join(format!(
            "ohf_diag_ohfd_{}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let log_dir = base.join("logs");
        let dbg_dir = log_dir.join("ohfd_debug");
        let out_dir = base.join("reports");
        fs::create_dir_all(&dbg_dir).unwrap();
        fs::write(
            log_dir.join("ohfd_decodes_2026-12-18.jsonl"),
            "{\"mode\":\"OHFD30\",\"full_callsign\":\"NT7S-7\"}\n",
        )
        .unwrap();
        // Add 12 newer session logs so ohfd_decodes_*.jsonl falls past the top-10 cutoff
        // if the prefix filter ran too late.
        std::thread::sleep(std::time::Duration::from_millis(20));
        for i in 0..12 {
            fs::write(
                log_dir.join(format!("session_{i:02}.jsonl")),
                "{\"ev\":\"noop\"}\n",
            )
            .unwrap();
        }
        fs::write(dbg_dir.join("ohfd_window_800hz_test.cf32"), vec![0u8; 64]).unwrap();
        fs::write(
            dbg_dir.join("ohfd_window_800hz_test.json"),
            "{\"center_hz\":2600.0}\n",
        )
        .unwrap();

        let mut st = AppState::new(ClientConfig::default(), None);
        st.config.callsign = "NT7S".into();
        st.config.ohfd_enabled = true;
        st.config.ohfd_center_hz = 2600.0;
        st.config.log_dir = log_dir.display().to_string();

        let input = DiagnosticReportInput {
            include_failed_wavs: true,
            ..Default::default()
        };
        let logs = VecDeque::new();
        let snap = capture_diagnostics_snapshot(&st, &logs, &input);
        let bundle = write_diagnostics_bundle(&out_dir, &snap, &input).unwrap();

        let file = fs::File::open(&bundle.zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let mut names = Vec::new();
        let mut report_json = String::new();
        for i in 0..archive.len() {
            let mut f = archive.by_index(i).unwrap();
            let name = f.name().to_owned();
            if name == "report.json" {
                f.read_to_string(&mut report_json).unwrap();
            }
            names.push(name);
        }
        let report: serde_json::Value = serde_json::from_str(&report_json).unwrap();
        assert_eq!(report["station"]["ohfd_enabled"], true);
        assert_eq!(report["station"]["ohfd_center_hz"], 2600.0);
        assert!(report.get("ohfd").is_some(), "report.json missing ohfd section");
        assert!(
            names.iter().any(|n| n == "logs/ohfd_decodes_2026-12-18.jsonl"),
            "zip missing OHFD jsonl log: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "ohfd_debug/ohfd_window_800hz_test.cf32"),
            "zip missing OHFD debug cf32: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "ohfd_debug/ohfd_window_800hz_test.json"),
            "zip missing OHFD debug json: {names:?}"
        );
        let _ = fs::remove_dir_all(&base);
    }
}
