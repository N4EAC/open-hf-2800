//! Slash-command parser and dispatcher for `ohf-tui`.

use std::path::PathBuf;
use std::sync::Arc;

use chrono::Utc;
use ohf_app::{
    capture_diagnostics_snapshot, format_rapid_qso_cq, parse_qsy_input_for_profile,
    parse_qsy_input_hz, reports_dir, write_diagnostics_bundle, AppController,
    DiagnosticReportInput, ExportedBundle, QsoLogEntry, ReportKind, TransferDir, UpdateState,
    DEFAULT_RAPID_QSO_CQ,
};

/// Result of executing a command-line entry in `ohf-tui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandOutcome {
    /// Informational message to surface in the notice bar / chat log.
    Notice(String),
    /// Error message (bad arguments, invalid frequency, etc.).
    Error(String),
    /// Switch active tab (`0..=4`).
    SwitchTab(usize),
    /// Operator asked to quit cleanly.
    Quit,
    /// No local feedback needed (e.g. normal chat text already appended to chat).
    Silent,
}

/// Parse a frequency argument supporting band names, absolute Hz/kHz/MHz, and
/// relative `+kHz` / `-kHz` offsets against the current dial frequency.
pub fn parse_qsy_or_offset_hz(arg: &str, current_freq_hz: Option<f64>) -> Option<f64> {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('+') || trimmed.starts_with('-') {
        let base = current_freq_hz.filter(|f| f.is_finite() && *f > 0.0)?;
        let low = trimmed.to_ascii_lowercase();
        let (num_s, mult) = if let Some(s) = low.strip_suffix("mhz") {
            (s, 1e6)
        } else if let Some(s) = low.strip_suffix("khz") {
            (s, 1e3)
        } else if let Some(s) = low.strip_suffix("hz") {
            (s, 1.0)
        } else {
            // Bare `+5` or `-3` defaults to kHz (standard ham QSY convention).
            (low.as_str(), 1e3)
        };
        let delta: f64 = num_s.parse().ok()?;
        if !delta.is_finite() {
            return None;
        }
        let target = base + delta * mult;
        return if (100_000.0..=1_500_000_000.0).contains(&target) {
            Some(target)
        } else {
            None
        };
    }
    parse_qsy_input_hz(trimmed)
}

/// Calling CQ identifies the station, so refuse it until a real callsign is configured
/// (blank or the `N0CALL` placeholder a fresh profile starts with).
fn missing_callsign_error(ctrl: &AppController) -> Option<CommandOutcome> {
    let unset = {
        let st = ctrl.state.lock().unwrap();
        let call = st.config.callsign.trim();
        call.is_empty() || call.eq_ignore_ascii_case("N0CALL")
    };
    unset.then(|| {
        CommandOutcome::Error(
            "Set your callsign first (Setup tab, Callsign) — CQ must identify your station.".into(),
        )
    })
}

/// Export a diagnostics bundle without holding the state or daemon-log locks during the zip
/// write (session logs and WAVs can take seconds), so telemetry threads never stall on it.
pub fn export_diagnostics_unlocked(
    ctrl: &AppController,
    input: &DiagnosticReportInput,
) -> std::io::Result<ExportedBundle> {
    let snap = {
        let st = ctrl.state.lock().unwrap();
        let logs = ctrl.daemon_logs.lock().unwrap();
        capture_diagnostics_snapshot(&st, &logs, input)
    };
    write_diagnostics_bundle(&reports_dir(), &snap, input)
}

fn parse_on_off(tok: Option<&str>, current: bool) -> Result<bool, String> {
    match tok.map(|s| s.to_ascii_lowercase()).as_deref() {
        None => Ok(!current),
        Some("on" | "1" | "true" | "yes") => Ok(true),
        Some("off" | "0" | "false" | "no") => Ok(false),
        Some(other) => Err(format!("Expected on|off, got '{other}'")),
    }
}

/// Execute either a slash command (`/connect`, `/qsy`, `/file`, ...) or plain chat text.
pub fn execute_input_line(
    raw: &str,
    ctrl: &Arc<AppController>,
    active_slot_hz: f32,
) -> CommandOutcome {
    let line = raw.trim();
    if line.is_empty() {
        return CommandOutcome::Silent;
    }
    if !line.starts_with('/') {
        ctrl.send_chat(line);
        return CommandOutcome::Silent;
    }

    let mut parts = line.split_whitespace();
    let cmd = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest: Vec<&str> = parts.collect();

    match cmd.as_str() {
        "/help" | "/?" => CommandOutcome::SwitchTab(5),
        "/quit" | "/q" | "/exit" => CommandOutcome::Quit,

        "/connect" | "/c" => {
            let Some(peer_raw) = rest.first() else {
                return CommandOutcome::Error("Usage: /connect <CALLSIGN> [GEAR] [CARRIER_HZ]".into());
            };
            let peer = peer_raw.trim().to_ascii_uppercase();
            let gear = rest
                .get(1)
                .map(|g| g.trim().to_ascii_uppercase())
                .filter(|g| !g.is_empty());
            let carrier_hz = if let Some(hz_s) = rest.get(2) {
                match hz_s.parse::<f32>() {
                    Ok(v) if (300.0..=3000.0).contains(&v) => Some(v),
                    _ => {
                        return CommandOutcome::Error(format!(
                            "Invalid carrier Hz '{hz_s}' (expected 300..3000)"
                        ));
                    }
                }
            } else {
                Some(active_slot_hz)
            };
            ctrl.connect_peer(peer.clone(), gear.clone(), carrier_hz);
            CommandOutcome::Notice(format!(
                "Connecting to {peer}{}...",
                gear.map(|g| format!(" ({g})")).unwrap_or_default()
            ))
        }

        "/disconnect" | "/d" => {
            ctrl.disconnect_peer();
            CommandOutcome::Notice("Disconnect requested.".into())
        }

        "/abort" => {
            ctrl.stop_auto_cq("Operator aborted");
            ctrl.abort_link();
            CommandOutcome::Notice("ABORT sent — TX halted and Auto-CQ stopped.".into())
        }

        "/file" => {
            let path_str = line["/file".len()..].trim();
            if path_str.is_empty() {
                return CommandOutcome::Error("Usage: /file <path-to-file>".into());
            }
            let path = PathBuf::from(path_str);
            if !path.is_file() {
                return CommandOutcome::Error(format!("File not found: {}", path.display()));
            }
            ctrl.send_file(&path);
            CommandOutcome::Notice(format!("Queued file transfer: {}", path.display()))
        }

        "/fileabort" | "/abort-file" => {
            let side_arg = rest.first().map(|s| s.to_ascii_lowercase());
            let dir = match side_arg.as_deref() {
                Some("tx" | "out" | "outgoing" | "send") => TransferDir::Outgoing,
                Some("rx" | "in" | "incoming" | "recv") => TransferDir::Incoming,
                None => {
                    let st = ctrl.state.lock().unwrap();
                    if st
                        .transfers
                        .iter()
                        .rev()
                        .any(|t| !t.done && t.dir == TransferDir::Outgoing)
                    {
                        TransferDir::Outgoing
                    } else if st
                        .transfers
                        .iter()
                        .rev()
                        .any(|t| !t.done && t.dir == TransferDir::Incoming)
                    {
                        TransferDir::Incoming
                    } else {
                        return CommandOutcome::Notice(
                            "No active file transfer to abort (specify /fileabort tx or /fileabort rx to force).".into(),
                        );
                    }
                }
                Some(other) => {
                    return CommandOutcome::Error(format!(
                        "Usage: /fileabort [tx|rx] (got '{other}')"
                    ));
                }
            };
            let label = match dir {
                TransferDir::Outgoing => "outgoing (TX)",
                TransferDir::Incoming => "incoming (RX)",
            };
            ctrl.abort_file_transfer(dir);
            CommandOutcome::Notice(format!("Requested abort of {label} file transfer..."))
        }

        "/cqmsg" => {
            let new_tmpl = line["/cqmsg".len()..].trim();
            if new_tmpl.is_empty() {
                let (tmpl, expanded) = {
                    let st = ctrl.state.lock().unwrap();
                    let t = st.config.rapid_qso_cq.clone();
                    let ex = format_rapid_qso_cq(&t, &st.config.callsign, &st.config.grid);
                    (t, ex)
                };
                return CommandOutcome::Notice(format!(
                    "CQ message template: \"{tmpl}\" -> \"{expanded}\" (use /cqmsg <TEXT> or /cqmsg default)"
                ));
            }
            let updated = if new_tmpl.eq_ignore_ascii_case("default")
                || new_tmpl.eq_ignore_ascii_case("reset")
            {
                DEFAULT_RAPID_QSO_CQ.to_owned()
            } else {
                new_tmpl.to_owned()
            };
            let expanded = {
                let mut st = ctrl.state.lock().unwrap();
                st.config.rapid_qso_cq = updated.clone();
                format_rapid_qso_cq(&st.config.rapid_qso_cq, &st.config.callsign, &st.config.grid)
            };
            ctrl.save_config();
            CommandOutcome::Notice(format!(
                "Saved CQ message template: \"{updated}\" -> \"{expanded}\""
            ))
        }

        "/cq" => {
            if let Some(err) = missing_callsign_error(ctrl) {
                return err;
            }
            let msg_body = line["/cq".len()..].trim();
            let (call, grid, cq_tmpl, gear) = {
                let st = ctrl.state.lock().unwrap();
                (
                    st.config.callsign.trim().to_ascii_uppercase(),
                    st.config.grid.trim().to_owned(),
                    st.config.rapid_qso_cq.clone(),
                    ohf_app::rapid_qso_gear(
                        st.effective_narrow_only(),
                        active_slot_hz,
                        &st.config.initial_gear,
                    ),
                )
            };
            let text = if msg_body.is_empty() {
                format_rapid_qso_cq(&cq_tmpl, &call, &grid)
            } else {
                msg_body.to_owned()
            };
            ctrl.send_dgram("CQ", &text, 1, Some(gear.clone()), Some(active_slot_hz));
            CommandOutcome::Notice(format!(
                "Sent CQ on {:.0} Hz ({gear}): {text}",
                active_slot_hz
            ))
        }

        "/autocq" => {
            let sub = rest.first().map(|s| s.to_ascii_lowercase());
            match sub.as_deref() {
                Some("stop" | "off") => {
                    ctrl.stop_auto_cq("Stopped by operator");
                    CommandOutcome::Notice("Auto-CQ stopped.".into())
                }
                Some("start" | "on") | None => {
                    if let Some(err) = missing_callsign_error(ctrl) {
                        return err;
                    }
                    let (call, grid, cq_tmpl, def_int, def_to, stop_reply, gear) = {
                        let st = ctrl.state.lock().unwrap();
                        (
                            st.config.callsign.trim().to_ascii_uppercase(),
                            st.config.grid.trim().to_owned(),
                            st.config.rapid_qso_cq.clone(),
                            st.config.auto_cq_interval_sec.max(15),
                            st.config.auto_cq_timeout_min.max(1),
                            st.config.auto_cq_stop_on_reply,
                            ohf_app::rapid_qso_gear(
                                st.effective_narrow_only(),
                                active_slot_hz,
                                &st.config.initial_gear,
                            ),
                        )
                    };
                    let start_idx = if matches!(sub.as_deref(), Some("start" | "on")) {
                        1
                    } else {
                        0
                    };
                    let interval = rest
                        .get(start_idx)
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(def_int)
                        .clamp(15, 600);
                    let timeout_min = rest
                        .get(start_idx + 1)
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(def_to)
                        .clamp(1, 60);
                    let custom_msg = if rest.len() > start_idx + 2 {
                        rest[start_idx + 2..].join(" ")
                    } else {
                        format_rapid_qso_cq(&cq_tmpl, &call, &grid)
                    };
                    ctrl.start_auto_cq(
                        custom_msg,
                        1,
                        gear,
                        active_slot_hz,
                        interval,
                        timeout_min,
                        stop_reply,
                    );
                    CommandOutcome::Notice(format!(
                        "Auto-CQ started (every {interval}s, timeout {timeout_min}m, slot {:.0} Hz).",
                        active_slot_hz
                    ))
                }
                Some(other) => CommandOutcome::Error(format!(
                    "Usage: /autocq [start [interval_s] [timeout_m] [msg] | stop] (got '{other}')"
                )),
            }
        }

        "/qsy" => {
            let arg = line["/qsy".len()..].trim();
            if arg.is_empty() {
                return CommandOutcome::Error(
                    "Usage: /qsy <freq|band|+kHz|-kHz> (e.g. /qsy 14.145, /qsy 80m, /qsy 80m n, /qsy +5)".into(),
                );
            }
            let (cur_hz, active_prof) = {
                let st = ctrl.state.lock().unwrap();
                let hz = st
                    .link_status
                    .as_ref()
                    .and_then(|ls| ls.dial_freq_hz)
                    .or_else(|| {
                        if st.config.manual_freq_hz > 0.0 {
                            Some(st.config.manual_freq_hz)
                        } else {
                            None
                        }
                    });
                (hz, st.active_bandplan().profile.clone())
            };
            if let Some((hz, Some(mode))) = parse_qsy_input_for_profile(arg, &active_prof) {
                ctrl.select_calling_preset(hz, mode);
                let tag = if mode.is_narrow() { "500 Hz" } else { "Wide" };
                return CommandOutcome::Notice(format!(
                    "QSY preset ({}): {:.4} MHz [{tag}]",
                    active_prof.id,
                    hz / 1e6
                ));
            }
            match parse_qsy_or_offset_hz(arg, cur_hz) {
                Some(hz) => {
                    ctrl.set_freq_hz(hz);
                    CommandOutcome::Notice(format!("QSY requested: {:.4} MHz", hz / 1e6))
                }
                None => CommandOutcome::Error(format!(
                    "Could not parse QSY target '{arg}' (relative +/-kHz requires a known dial frequency)."
                )),
            }
        }

        "/qsy-peer" => {
            if rest.is_empty() {
                return CommandOutcome::Error(
                    "Usage: /qsy-peer <freq|band|+kHz|-kHz> [fallback_s] [--narrow] [--confirm]".into(),
                );
            }
            let mut target_tok: Option<&str> = None;
            let mut fallback_sec: Option<u16> = None;
            let mut narrow: Option<bool> = None;
            let mut confirmed = false;
            for &tok in &rest {
                match tok.to_ascii_lowercase().as_str() {
                    "--narrow" | "-n" => narrow = Some(true),
                    "--wide" | "-w" => narrow = Some(false),
                    "--confirm" | "-y" => confirmed = true,
                    "n" | "narrow" if target_tok.is_some() && narrow.is_none() => {
                        narrow = Some(true);
                    }
                    "w" | "wide" if target_tok.is_some() && narrow.is_none() => {
                        narrow = Some(false);
                    }
                    _ => {
                        if target_tok.is_none() {
                            target_tok = Some(tok);
                        } else if fallback_sec.is_none() {
                            match tok.parse::<u16>() {
                                Ok(s) if (6..=60).contains(&s) => fallback_sec = Some(s),
                                _ => {
                                    return CommandOutcome::Error(format!(
                                        "Invalid fallback_sec '{tok}' (use 6..=60 seconds)."
                                    ));
                                }
                            }
                        } else {
                            return CommandOutcome::Error(format!(
                                "Unexpected argument '{tok}'. Usage: /qsy-peer <target> [fallback_s] [--narrow] [--confirm]"
                            ));
                        }
                    }
                }
            }
            let Some(t) = target_tok else {
                return CommandOutcome::Error(
                    "Usage: /qsy-peer <freq|band|+kHz|-kHz> [fallback_s] [--narrow] [--confirm]".into(),
                );
            };
            let (cur_hz, active_prof, auto_bands) = {
                let st = ctrl.state.lock().unwrap();
                let hz = st.link_status.as_ref().and_then(|ls| ls.dial_freq_hz);
                let ab = st
                    .link_status
                    .as_ref()
                    .map(|ls| ls.qsy_auto_bands.clone())
                    .unwrap_or_else(|| st.config.qsy_auto_bands.clone());
                (hz, st.active_bandplan().profile.clone(), ab)
            };
            let resolved = if t.starts_with('+') || t.starts_with('-') {
                parse_qsy_or_offset_hz(t, cur_hz)
            } else if let Some((hz, mode_opt)) = parse_qsy_input_for_profile(t, &active_prof) {
                if narrow.is_none() {
                    if let Some(m) = mode_opt {
                        narrow = Some(m.is_narrow());
                    }
                }
                Some(hz)
            } else {
                parse_qsy_or_offset_hz(t, cur_hz)
            };
            let Some(target_hz) = resolved else {
                return CommandOutcome::Error(format!(
                    "Could not parse QSY target '{t}' (relative +/-kHz requires live CAT dial frequency)."
                ));
            };
            if let Some(old_hz) = cur_hz {
                let old_b = ohf_app::freq_to_band(old_hz);
                let new_b = ohf_app::freq_to_band(target_hz);
                let is_xb = old_b != new_b || old_b.is_empty();
                let wl = auto_bands.iter().any(|b| b.eq_ignore_ascii_case(new_b));
                if is_xb && !wl && !confirmed {
                    return CommandOutcome::Error(format!(
                        "Cross-band QSY ({old_b} -> {new_b}, {:.4} MHz): verify antenna/ATU and rerun with '--confirm' (or add '{new_b}' to auto_bands).",
                        target_hz / 1e6
                    ));
                }
            }
            ctrl.propose_qsy(target_hz, fallback_sec, narrow, None, confirmed);
            CommandOutcome::Notice(format!(
                "Proposing coordinated QSY to {:.4} MHz{}...",
                target_hz / 1e6,
                if narrow == Some(true) { " [500 Hz]" } else { "" }
            ))
        }

        "/qsy-accept" => {
            let qid = ctrl.state.lock().unwrap().pending_qsy.as_ref().map(|p| p.qid);
            ctrl.respond_qsy(true, qid);
            CommandOutcome::Notice("Accepting incoming coordinated QSY...".into())
        }

        "/qsy-decline" => {
            let qid = ctrl.state.lock().unwrap().pending_qsy.as_ref().map(|p| p.qid);
            ctrl.respond_qsy(false, qid);
            CommandOutcome::Notice("Declining incoming coordinated QSY...".into())
        }

        "/qsy-cancel" => {
            ctrl.cancel_qsy();
            CommandOutcome::Notice("Cancelling active coordinated QSY...".into())
        }

        "/ohfd" => {
            let sub = rest.first().copied().unwrap_or("").to_ascii_lowercase();
            match sub.as_str() {
                "" | "status" | "log" => {
                    let st = ctrl.state.lock().unwrap();
                    let (en, hz, rx, tx, tx_act, scan_ms) = st
                        .link_status
                        .as_ref()
                        .map(|ls| {
                            (
                                ls.ohfd_enabled.unwrap_or(st.config.ohfd_enabled),
                                ls.ohfd_center_hz.unwrap_or(st.config.ohfd_center_hz),
                                ls.ohfd_rx_count,
                                ls.ohfd_tx_count,
                                ls.ohfd_tx_active,
                                ls.ohfd_last_scan_ms.unwrap_or(0.0),
                            )
                        })
                        .unwrap_or((
                            st.config.ohfd_enabled,
                            st.config.ohfd_center_hz,
                            0,
                            0,
                            false,
                            0.0,
                        ));
                    let backoff = st.config.ohfd_tx_backoff_db_clamped();
                    let est_w = ohf_proto::format_power_watts(st.config.estimated_ohfd_tx_watts());
                    let pwr_s = match st.config.effective_ohfd_tx_power_dbm() {
                        Some(p) => ohf_proto::format_ohfd_power_dbm(p),
                        None => "N/A".to_owned(),
                    };
                    let recent: Vec<String> = st
                        .ohfd_rx_log
                        .iter()
                        .rev()
                        .take(3)
                        .map(|r| r.short_summary())
                        .collect();
                    let drive_s = ohf_proto::format_ohfd_drive_db(backoff);
                    let mut msg = format!(
                        "OHFD {}{} @ {hz:.0} Hz | drive {drive_s} (~{est_w}) | pwr {pwr_s} | RX {rx} TX {tx} | scan {scan_ms:.0} ms",
                        if en { "ON" } else { "OFF" },
                        if tx_act { " [TX ACTIVE]" } else { "" }
                    );
                    if !recent.is_empty() {
                        msg.push_str(" | ");
                        msg.push_str(&recent.join(" ; "));
                    }
                    CommandOutcome::Notice(msg)
                }
                "on" | "1" | "true" => {
                    ctrl.set_ohfd_config_live(Some(true), None, None);
                    CommandOutcome::Notice("OHFD30/60/120 background decoder enabled.".into())
                }
                "off" | "0" | "false" => {
                    ctrl.set_ohfd_config_live(Some(false), None, None);
                    CommandOutcome::Notice("OHFD30/60/120 background decoder disabled.".into())
                }
                "freq" => {
                    let Some(val) = rest.get(1) else {
                        return CommandOutcome::Error("Usage: /ohfd freq <400..3200>".into());
                    };
                    match val.parse::<f32>() {
                        Ok(hz) if hz.is_finite() && (400.0..=3_200.0).contains(&hz) => {
                            ctrl.set_ohfd_config_live(None, Some(hz), None);
                            CommandOutcome::Notice(format!("OHFD sub-band center set to {hz:.0} Hz."))
                        }
                        _ => CommandOutcome::Error("Usage: /ohfd freq <400..3200>".into()),
                    }
                }
                "backoff" | "drive" => {
                    let Some(val) = rest.get(1) else {
                        return CommandOutcome::Error(
                            "Usage: /ohfd backoff <0..30>  (or /ohfd drive <-30..0>)".into(),
                        );
                    };
                    let low = val.trim().to_ascii_lowercase();
                    let raw = low.strip_suffix("db").unwrap_or(&low);
                    match raw.parse::<f32>() {
                        Ok(v) if v.is_finite() => {
                            let backoff = if sub == "drive" {
                                if (-ohf_proto::OHFD_MAX_TX_BACKOFF_DB..=0.0).contains(&v) {
                                    if v == 0.0 { 0.0 } else { -v }
                                } else {
                                    return CommandOutcome::Error(
                                        "Usage: /ohfd drive <-30..0> (dB attenuation)".into(),
                                    );
                                }
                            } else if (0.0..=ohf_proto::OHFD_MAX_TX_BACKOFF_DB).contains(&v) {
                                if v == 0.0 { 0.0 } else { v }
                            } else {
                                return CommandOutcome::Error(
                                    "Usage: /ohfd backoff <0..30> (dB attenuation)".into(),
                                );
                            };
                            let saved = ctrl.set_ohfd_tx_backoff_db(backoff, true);
                            let est_w = ohf_proto::format_power_watts(
                                ctrl.state.lock().unwrap().config.estimated_ohfd_tx_watts(),
                            );
                            let drive_s = ohf_proto::format_ohfd_drive_db(saved);
                            CommandOutcome::Notice(format!(
                                "OHFD TX drive set to {drive_s} (est. out ~{est_w})."
                            ))
                        }
                        _ => CommandOutcome::Error(
                            "Usage: /ohfd backoff <0..30>  (or /ohfd drive <-30..0>)".into(),
                        ),
                    }
                }
                "pwr" | "power" => {
                    let Some(val) = rest.get(1) else {
                        return CommandOutcome::Error(
                            "Usage: /ohfd pwr <auto|na|-30..60>".into(),
                        );
                    };
                    let low = val.trim().to_ascii_lowercase();
                    match low.as_str() {
                        "auto" => {
                            ctrl.set_ohfd_tx_power_setting(ohf_app::OhfdTxPowerMode::Auto, None);
                            let p = ctrl.state.lock().unwrap().config.auto_ohfd_tx_power_dbm();
                            CommandOutcome::Notice(format!(
                                "OHFD payload power set to Auto ({}).",
                                ohf_proto::format_ohfd_power_dbm(p)
                            ))
                        }
                        "na" | "n/a" | "none" | "omit" => {
                            ctrl.set_ohfd_tx_power_setting(ohf_app::OhfdTxPowerMode::Omit, None);
                            CommandOutcome::Notice("OHFD payload power set to N/A (omitted).".into())
                        }
                        _ => {
                            let num = low.trim_end_matches("dbm");
                            match num.parse::<i8>() {
                                Ok(dbm) if (-30..=60).contains(&dbm) => {
                                    let q = ohf_proto::quantize_ohfd_power_dbm(dbm);
                                    ctrl.set_ohfd_tx_power_setting(
                                        ohf_app::OhfdTxPowerMode::Fixed,
                                        Some(q),
                                    );
                                    CommandOutcome::Notice(format!(
                                        "OHFD payload power set to {}.",
                                        ohf_proto::format_ohfd_power_dbm(q)
                                    ))
                                }
                                _ => CommandOutcome::Error(
                                    "Usage: /ohfd pwr <auto|na|-30..60>".into(),
                                ),
                            }
                        }
                    }
                }
                "abort" | "stop" => {
                    ctrl.abort_ohfd_tx();
                    CommandOutcome::Notice("Requested OHFD TX abort...".into())
                }
                "tx" => {
                    let (tier, note_start) = match rest.get(1).map(|s| s.to_ascii_uppercase()).as_deref() {
                        Some("OHFD30" | "D30" | "30") => ("OHFD30", 2),
                        Some("OHFD60" | "D60" | "60") => ("OHFD60", 2),
                        Some("OHFD120" | "D120" | "120") => ("OHFD120", 2),
                        _ => ("OHFD30", 1),
                    };
                    let note = if rest.len() > note_start {
                        Some(rest[note_start..].join(" "))
                    } else {
                        None
                    };
                    ctrl.send_ohfd_beacon(tier, note.as_deref());
                    CommandOutcome::Notice(format!("Queued {tier} beacon transmission..."))
                }
                "dump" => {
                    ctrl.dump_ohfd_capture();
                    CommandOutcome::Notice("Requested rolling 800 Hz OHFD IQ capture dump...".into())
                }
                _ => CommandOutcome::Error(
                    "Usage: /ohfd [status|on|off|freq <Hz>|backoff <0..30>|pwr <auto|na|-30..60>|tx [tier] [text]|abort|dump]".into(),
                ),
            }
        }

        "/igate" => {
            let sub = rest.first().copied().unwrap_or("").to_ascii_lowercase();
            match sub.as_str() {
                "" | "status" => {
                    let st = ctrl.state.lock().unwrap();
                    let (active, aprs_n, sh_n, psk_n, err) = st
                        .link_status
                        .as_ref()
                        .map(|ls| {
                            (
                                ls.igate_active.unwrap_or(false),
                                ls.igate_aprs_sent,
                                ls.igate_sondehub_sent,
                                ls.igate_psk_forwarded,
                                ls.igate_last_error.clone(),
                            )
                        })
                        .unwrap_or((false, 0, 0, 0, None));
                    let (pass_txt, _) = ohf_app::config::aprs_passcode_status(
                        st.link_status.as_ref().and_then(|ls| ls.igate_aprs_passcode_set),
                        st.config.aprs_igate_enabled,
                    );
                    let mut msg = format!(
                        "iGate {} | APRS {} ({aprs_n}) SH {} ({sh_n}) PSK-OHFD {} ({psk_n}) | APRS passcode: {pass_txt}",
                        if active { "ON" } else { "OFF" },
                        if st.config.aprs_igate_enabled { "on" } else { "off" },
                        if st.config.sondehub_enabled { "on" } else { "off" },
                        if st.config.pskreporter_ohfd_enabled { "on" } else { "off" },
                    );
                    if st.config.pskreporter_ohfd_enabled && !st.config.pskreporter_enabled {
                        msg.push_str(" | WARN: enable PSKReporter spotting too");
                    }
                    if let Some(e) = err {
                        msg.push_str(&format!(" | err: {e}"));
                    }
                    CommandOutcome::Notice(msg)
                }
                "aprs" | "sondehub" | "psk" => {
                    let mut st = ctrl.state.lock().unwrap();
                    let cur = match sub.as_str() {
                        "aprs" => st.config.aprs_igate_enabled,
                        "sondehub" => st.config.sondehub_enabled,
                        _ => st.config.pskreporter_ohfd_enabled,
                    };
                    let next = match parse_on_off(rest.get(1).copied(), cur) {
                        Ok(v) => v,
                        Err(e) => return CommandOutcome::Error(e),
                    };
                    match sub.as_str() {
                        "aprs" => st.config.aprs_igate_enabled = next,
                        "sondehub" => st.config.sondehub_enabled = next,
                        _ => st.config.pskreporter_ohfd_enabled = next,
                    }
                    drop(st);
                    CommandOutcome::Notice(format!(
                        "iGate {sub} set to {} — Save & Reconnect in Setup (5) to apply.",
                        if next { "ON" } else { "OFF" }
                    ))
                }
                _ => CommandOutcome::Error(
                    "Usage: /igate [status|aprs on|off|sondehub on|off|psk on|off]".into(),
                ),
            }
        }

        "/narrow" => {
            let arg = rest.first().copied().unwrap_or("").to_ascii_lowercase();
            match arg.as_str() {
                "on" | "1" | "true" => {
                    ctrl.set_narrow_only_live(true);
                    CommandOutcome::Notice("Switching session to 500 Hz Narrow Only...".into())
                }
                "off" | "0" | "false" | "wide" => {
                    ctrl.set_narrow_only_live(false);
                    CommandOutcome::Notice("Switching session to Wide mode...".into())
                }
                _ => CommandOutcome::Error("Usage: /narrow on|off".into()),
            }
        }

        "/profile" => {
            let sub = rest.first().copied().unwrap_or("");
            if sub.is_empty() || sub.eq_ignore_ascii_case("list") {
                let st = ctrl.state.lock().unwrap();
                let active_id = st.active_bandplan().profile.id.clone();
                let summary: Vec<String> = st
                    .bandplan_registry
                    .list()
                    .into_iter()
                    .map(|e| {
                        let mark = if e.profile.id == active_id { "*" } else { "" };
                        format!("{mark}{}[{}]", e.profile.id, e.source.badge())
                    })
                    .collect();
                return CommandOutcome::Notice(format!(
                    "Profiles (*active): {} | /profile <id|sync|import <path>|duplicate <id>|enforce on|off>",
                    summary.join(", ")
                ));
            }
            match sub.to_ascii_lowercase().as_str() {
                "sync" | "update" => {
                    ctrl.check_verified_profiles();
                    CommandOutcome::Notice("Checking verified bandplan profile catalog...".into())
                }
                "reload" => {
                    ctrl.reload_bandplan_profiles();
                    CommandOutcome::Notice("Reloaded bandplan profiles from disk.".into())
                }
                "import" => {
                    let tail = line
                        .splitn(3, char::is_whitespace)
                        .nth(2)
                        .unwrap_or("")
                        .trim();
                    let (overwrite, path_s) = if let Some(after) = tail.strip_prefix("--force") {
                        if after.is_empty() || after.starts_with(char::is_whitespace) {
                            (true, after.trim())
                        } else {
                            (false, tail)
                        }
                    } else if let Some(before) = tail.strip_suffix("--force") {
                        if before.is_empty() || before.ends_with(char::is_whitespace) {
                            (true, before.trim())
                        } else {
                            (false, tail)
                        }
                    } else {
                        (false, tail)
                    };
                    if path_s.is_empty() {
                        return CommandOutcome::Error(
                            "Usage: /profile import [--force] <path.toml>".into(),
                        );
                    }
                    match ctrl.import_profile_file(&PathBuf::from(path_s), overwrite) {
                        Ok((p, dest)) => CommandOutcome::Notice(format!(
                            "Imported {} ({}) -> {}",
                            p.name,
                            p.id,
                            dest.display()
                        )),
                        Err(ohf_proto::BandplanError::AlreadyExists(id)) => CommandOutcome::Error(
                            format!(
                                "Custom profile '{id}' already exists — rerun with '/profile import --force {path_s}' to overwrite it."
                            ),
                        ),
                        Err(e) => CommandOutcome::Error(format!("Import failed: {e}")),
                    }
                }
                "duplicate" | "clone" => {
                    let new_id = rest.get(1).copied().unwrap_or("");
                    if new_id.is_empty() {
                        return CommandOutcome::Error(
                            "Usage: /profile duplicate <new-id> [Display Name]".into(),
                        );
                    }
                    let new_name = if rest.len() > 2 {
                        rest[2..].join(" ")
                    } else {
                        String::new()
                    };
                    match ctrl.duplicate_active_profile(new_id, &new_name) {
                        Ok((p, dest)) => CommandOutcome::Notice(format!(
                            "Duplicated as {} -> {}",
                            p.id,
                            dest.display()
                        )),
                        Err(e) => CommandOutcome::Error(format!("Duplicate failed: {e}")),
                    }
                }
                "enforce" => {
                    let val = rest.get(1).copied().unwrap_or("").to_ascii_lowercase();
                    match val.as_str() {
                        "on" | "true" | "1" => {
                            ctrl.set_enforce_bandplan(true);
                            CommandOutcome::Notice("Strict bandplan enforcement enabled.".into())
                        }
                        "off" | "false" | "0" => {
                            ctrl.set_enforce_bandplan(false);
                            CommandOutcome::Notice(
                                "Bandplan enforcement set to advisory warnings.".into(),
                            )
                        }
                        _ => CommandOutcome::Error("Usage: /profile enforce on|off".into()),
                    }
                }
                other => match ctrl.set_bandplan_profile(other) {
                    Ok(name) => CommandOutcome::Notice(format!("Switched bandplan profile to {name} ({other}).")),
                    Err(e) => CommandOutcome::Error(e),
                },
            }
        }

        "/beacon" => {
            ctrl.send_beacon_now();
            CommandOutcome::Notice("Beacon TX requested.".into())
        }

        "/join" => {
            let Some(group) = rest.first() else {
                return CommandOutcome::Error("Usage: /join <#GROUP>".into());
            };
            ctrl.join_talkgroup(group);
            CommandOutcome::Notice(format!("Joining talkgroup {group}..."))
        }

        "/leave" => {
            let Some(group) = rest.first() else {
                return CommandOutcome::Error("Usage: /leave <#GROUP>".into());
            };
            ctrl.leave_talkgroup(group);
            CommandOutcome::Notice(format!("Leaving talkgroup {group}..."))
        }

        "/groups" => {
            let st = ctrl.state.lock().unwrap();
            let groups = st
                .link_status
                .as_ref()
                .map(|ls| ls.joined_talkgroups.clone())
                .unwrap_or_default();
            let rel = st
                .link_status
                .as_ref()
                .map(|ls| ls.relay_enabled)
                .unwrap_or(false);
            if groups.is_empty() {
                CommandOutcome::Notice(format!(
                    "No talkgroups joined (relay={}). Use /join #PNWNET",
                    if rel { "ON" } else { "off" }
                ))
            } else {
                CommandOutcome::Notice(format!(
                    "Joined talkgroups: {} (relay={})",
                    groups.join(", "),
                    if rel { "ON" } else { "off" }
                ))
            }
        }

        "/say" => {
            let Some(group) = rest.first() else {
                return CommandOutcome::Error("Usage: /say <#GROUP> <message>".into());
            };
            if rest.len() < 2 {
                return CommandOutcome::Error("Usage: /say <#GROUP> <message>".into());
            }
            let text = rest[1..].join(" ");
            ctrl.send_talkgroup_chat(group, &text, None, None);
            CommandOutcome::Notice(format!("Queued roundtable message to {group}."))
        }

        "/relay" => {
            let sub = rest.first().copied().unwrap_or("").to_ascii_lowercase();
            match sub.as_str() {
                "on" | "true" | "1" => {
                    ctrl.set_relay_enabled(true);
                    CommandOutcome::Notice("Requesting attended 1-hop relay ON...".into())
                }
                "off" | "false" | "0" => {
                    ctrl.set_relay_enabled(false);
                    CommandOutcome::Notice("Disabling attended 1-hop relay...".into())
                }
                "last" => {
                    let group = rest.get(1).map(|s| (*s).to_owned());
                    ctrl.relay_last_talkgroup(group);
                    CommandOutcome::Notice("Requesting manual 1-hop relay of last message...".into())
                }
                "" => {
                    let (rel, cnt) = {
                        let st = ctrl.state.lock().unwrap();
                        st.link_status
                            .as_ref()
                            .map(|ls| (ls.relay_enabled, ls.relay_tx_count))
                            .unwrap_or((false, 0))
                    };
                    CommandOutcome::Notice(format!(
                        "1-hop relay: {} ({cnt} relayed) | Usage: /relay on|off|last [#GROUP]",
                        if rel { "ON" } else { "off" }
                    ))
                }
                _ => CommandOutcome::Error("Usage: /relay [on|off|last [#GROUP]]".into()),
            }
        }

        "/bulletin" => {
            let sub = rest.first().copied().unwrap_or("list").to_ascii_lowercase();
            match sub.as_str() {
                "list" => {
                    let st = ctrl.state.lock().unwrap();
                    if st.bulletins.is_empty() {
                        CommandOutcome::Notice(
                            "No active bulletins. Usage: /bulletin send|file|list|req|fill".into(),
                        )
                    } else {
                        let items: Vec<String> = st
                            .bulletins
                            .iter()
                            .rev()
                            .take(6)
                            .map(|b| {
                                format!(
                                    "#{} {} ({} {}/{} {})",
                                    b.bid,
                                    if b.title.is_empty() { "unnamed" } else { b.title.as_str() },
                                    b.orig,
                                    b.received_blocks,
                                    b.total_blocks,
                                    b.phase
                                )
                            })
                            .collect();
                        CommandOutcome::Notice(format!("Bulletins: {}", items.join(" | ")))
                    }
                }
                "send" => {
                    // /bulletin send <#GROUP|QST> <title> | <text>
                    let tail = line
                        .splitn(3, char::is_whitespace)
                        .nth(2)
                        .unwrap_or("")
                        .trim();
                    let Some((dst_and_title, body)) = tail.split_once('|') else {
                        return CommandOutcome::Error(
                            "Usage: /bulletin send <#GROUP|QST> <title> | <message text>".into(),
                        );
                    };
                    let mut dt_parts = dst_and_title.split_whitespace();
                    let Some(dst) = dt_parts.next() else {
                        return CommandOutcome::Error(
                            "Usage: /bulletin send <#GROUP|QST> <title> | <message text>".into(),
                        );
                    };
                    let title: String = dt_parts.collect::<Vec<_>>().join(" ");
                    let body_t = body.trim();
                    if body_t.is_empty() {
                        return CommandOutcome::Error("Bulletin text after '|' must not be empty.".into());
                    }
                    let title_eff = if title.is_empty() { "bulletin.txt" } else { title.as_str() };
                    ctrl.send_bulletin(dst, title_eff, body_t.as_bytes().to_vec(), None, true, None);
                    CommandOutcome::Notice(format!("Queuing bulletin '{title_eff}' to {dst}..."))
                }
                "file" => {
                    let Some(dst) = rest.get(1) else {
                        return CommandOutcome::Error("Usage: /bulletin file <#GROUP|QST> <path>".into());
                    };
                    let path_s = rest.get(2..).map(|s| s.join(" ")).unwrap_or_default();
                    if path_s.trim().is_empty() {
                        return CommandOutcome::Error("Usage: /bulletin file <#GROUP|QST> <path>".into());
                    }
                    ctrl.send_bulletin_file(dst, &PathBuf::from(path_s.trim()), None, true, None);
                    CommandOutcome::Notice(format!("Queuing file bulletin '{}' to {dst}...", path_s.trim()))
                }
                "req" => {
                    let (Some(orig), Some(bid_s)) = (rest.get(1), rest.get(2)) else {
                        return CommandOutcome::Error(
                            "Usage: /bulletin req <ORIG> <BID> [DST]".into(),
                        );
                    };
                    let Ok(bid) = bid_s.parse::<u16>() else {
                        return CommandOutcome::Error("Bulletin BID must be an integer 1..=65535.".into());
                    };
                    // Default to the bulletin's own destination; never guess a group.
                    let dst = match rest.get(3) {
                        Some(d) => (*d).to_owned(),
                        None => match ctrl.state.lock().unwrap().bulletin_dst(orig, bid) {
                            Some(d) => d,
                            None => {
                                return CommandOutcome::Error(format!(
                                    "Destination of {orig} bid={bid} is unknown. Usage: /bulletin req <ORIG> <BID> <DST>"
                                ));
                            }
                        },
                    };
                    let dst = dst.as_str();
                    ctrl.request_bulletin_fills(orig, bid, dst, None, None);
                    CommandOutcome::Notice(format!(
                        "Requesting fills for {orig} bid={bid} -> {dst}..."
                    ))
                }
                "fill" => {
                    let Some(bid_s) = rest.get(1) else {
                        return CommandOutcome::Error("Usage: /bulletin fill <BID> [DST]".into());
                    };
                    let Ok(bid) = bid_s.parse::<u16>() else {
                        return CommandOutcome::Error("Bulletin BID must be an integer 1..=65535.".into());
                    };
                    let dst = rest.get(2).map(|s| (*s).to_owned());
                    let orig = ctrl.state.lock().unwrap().bulletin_unique_orig(bid);
                    ctrl.send_bulletin_fills(bid, orig, dst, vec![], false, None, None);
                    CommandOutcome::Notice(format!("Queuing attended fill blocks for bid={bid}..."))
                }
                _ => CommandOutcome::Error(
                    "Usage: /bulletin <list|send <#GROUP> <title> | <text>|file <#GROUP> <path>|req <ORIG> <BID> [DST]|fill <BID> [DST]>".into(),
                ),
            }
        }

        "/id" => {
            ctrl.id_now();
            CommandOutcome::Notice("CW ID TX requested.".into())
        }

        "/hold" => {
            let cur = {
                let st = ctrl.state.lock().unwrap();
                st.link_status.as_ref().map(|ls| ls.tx_hold).unwrap_or(false)
            };
            match parse_on_off(rest.first().copied(), cur) {
                Ok(next) => {
                    ctrl.set_tx_hold(next);
                    CommandOutcome::Notice(if next {
                        "TX HOLD enabled.".into()
                    } else {
                        "TX HOLD cleared.".into()
                    })
                }
                Err(e) => CommandOutcome::Error(e),
            }
        }

        "/ignore-busy" => {
            let cur = {
                let st = ctrl.state.lock().unwrap();
                st.link_status
                    .as_ref()
                    .map(|ls| ls.ignore_busy)
                    .unwrap_or(false)
            };
            match parse_on_off(rest.first().copied(), cur) {
                Ok(next) => {
                    ctrl.set_ignore_busy(next);
                    CommandOutcome::Notice(if next {
                        "BUSY override enabled (use with caution).".into()
                    } else {
                        "BUSY protection restored.".into()
                    })
                }
                Err(e) => CommandOutcome::Error(e),
            }
        }

        "/busy" => {
            let Some(sens_raw) = rest.first() else {
                return CommandOutcome::Error("Usage: /busy <normal|low> [extra_offset_db]".into());
            };
            let sens = sens_raw.to_ascii_lowercase();
            if sens != "normal" && sens != "low" {
                return CommandOutcome::Error("BUSY sensitivity must be 'normal' or 'low'".into());
            }
            let offset = if let Some(off_s) = rest.get(1) {
                match off_s.parse::<f32>() {
                    Ok(v) if (-10.0..=20.0).contains(&v) => v,
                    _ => {
                        return CommandOutcome::Error(
                            "BUSY offset dB must be a number in -10..=20".into(),
                        );
                    }
                }
            } else {
                ctrl.state.lock().unwrap().config.busy_threshold_offset_db
            };
            ctrl.set_busy_settings_live(sens.clone(), offset);
            CommandOutcome::Notice(format!("BUSY updated: {sens} ({offset:+.1} dB)"))
        }

        "/tx-expire" => {
            let Some(val) = rest.first() else {
                return CommandOutcome::Error("Usage: /tx-expire <seconds|off>".into());
            };
            let low = val.to_ascii_lowercase();
            if matches!(low.as_str(), "off" | "none" | "0") {
                ctrl.set_tx_expire_live(None);
                CommandOutcome::Notice("Pending TX auto-expire disabled.".into())
            } else if let Ok(sec) = low.parse::<f32>() {
                if sec.is_finite() && (5.0..=3600.0).contains(&sec) {
                    ctrl.set_tx_expire_live(Some(sec));
                    CommandOutcome::Notice(format!("Pending TX auto-expire set to {sec:.0} s."))
                } else {
                    CommandOutcome::Error("tx-expire must be 5..=3600 seconds or 'off'".into())
                }
            } else {
                CommandOutcome::Error("Usage: /tx-expire <seconds|off>".into())
            }
        }

        "/tx-gain" => {
            let Some(val) = rest.first() else {
                return CommandOutcome::Error("Usage: /tx-gain <0.05..5.00>".into());
            };
            match val.parse::<f32>() {
                Ok(g) if g.is_finite() && (0.05..=5.0).contains(&g) => {
                    match ctrl.set_tx_gain_for_active_band(g, true) {
                        Some(b) => CommandOutcome::Notice(format!(
                            "TX gain set to {g:.2} (saved for {b})."
                        )),
                        None => CommandOutcome::Notice(format!("TX gain set to {g:.2}.")),
                    }
                }
                _ => CommandOutcome::Error("TX gain must be between 0.05 and 5.00".into()),
            }
        }

        "/ptt-test" => {
            let ms = rest
                .first()
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(500)
                .clamp(100, 3000);
            ctrl.ptt_test(ms);
            CommandOutcome::Notice(format!("PTT test requested ({ms} ms)."))
        }

        "/cancel" => match rest.first().map(|s| s.to_ascii_lowercase()).as_deref() {
            None | Some("all") => {
                ctrl.cancel_pending_tx(None, None);
                CommandOutcome::Notice("Canceled all pending TX items.".into())
            }
            Some(seq_s) => match seq_s.parse::<u16>() {
                Ok(seq) => {
                    ctrl.cancel_pending_tx(Some(seq), None);
                    CommandOutcome::Notice(format!("Canceled pending TX seq={seq}."))
                }
                Err(_) => CommandOutcome::Error("Usage: /cancel [seq|all]".into()),
            },
        },

        "/clear-heard" => {
            ctrl.clear_heard();
            CommandOutcome::Notice("Cleared heard stations list.".into())
        }

        "/log" => {
            let Some(call_raw) = rest.first() else {
                return CommandOutcome::Error(
                    "Usage: /log <CALL> [RST_SENT] [RST_RCVD] [GRID] [COMMENT...]".into(),
                );
            };
            let call = call_raw.trim().to_ascii_uppercase();
            let (freq_hz, submode, heard_grid, heard_snr) = {
                let st = ctrl.state.lock().unwrap();
                let freq = st
                    .link_status
                    .as_ref()
                    .and_then(|ls| ls.dial_freq_hz)
                    .or_else(|| {
                        if st.config.manual_freq_hz > 0.0 {
                            Some(st.config.manual_freq_hz)
                        } else {
                            None
                        }
                    });
                let sub = if st.effective_narrow_only() {
                    "OHF500".to_owned()
                } else {
                    "OHF2800".to_owned()
                };
                let heard = st.heard.get(&call);
                (
                    freq,
                    sub,
                    heard.map(|h| h.grid.clone()).unwrap_or_default(),
                    heard.map(|h| format!("{:+.0}", h.snr_db)).unwrap_or_else(|| "+00".into()),
                )
            };
            let rst_sent = rest.get(1).copied().unwrap_or(&heard_snr).to_owned();
            let rst_rcvd = rest.get(2).copied().unwrap_or("+00").to_owned();
            let gridsquare = rest.get(3).copied().unwrap_or(&heard_grid).to_owned();
            let comment = if rest.len() > 4 {
                rest[4..].join(" ")
            } else {
                String::new()
            };
            ctrl.log_qso(QsoLogEntry {
                call: call.clone(),
                utc: Utc::now(),
                freq_hz,
                submode,
                rst_sent,
                rst_rcvd,
                gridsquare,
                comment,
            });
            CommandOutcome::Notice(format!("Logged QSO with {call} to ADIF."))
        }

        "/diag" => {
            let summary = line["/diag".len()..].trim().to_owned();
            let input = DiagnosticReportInput {
                kind: ReportKind::Bug,
                summary,
                ..DiagnosticReportInput::default()
            };
            match export_diagnostics_unlocked(ctrl, &input) {
                Ok(bundle) => CommandOutcome::Notice(format!(
                    "Diagnostics saved: {} ({} KiB, {} logs, {} WAVs)",
                    bundle.zip_path.display(),
                    bundle.zip_bytes / 1024,
                    bundle.jsonl_count,
                    bundle.wav_count
                )),
                Err(e) => CommandOutcome::Error(format!("Diagnostics export failed: {e}")),
            }
        }

        "/update" => {
            ctrl.check_for_updates(true);
            CommandOutcome::Notice("Checking GitHub Releases for updates...".into())
        }

        "/update-install" => {
            let rel_opt = {
                let st = ctrl.state.lock().unwrap();
                match &st.update_state {
                    UpdateState::Available(rel) => Some((**rel).clone()),
                    _ => None,
                }
            };
            if let Some(rel) = rel_opt {
                let tag = rel.tag_name.clone();
                ctrl.install_available_update(rel);
                CommandOutcome::Notice(format!("Downloading and verifying {tag}..."))
            } else {
                CommandOutcome::Error("No available update cached — run /update first.".into())
            }
        }

        _ => CommandOutcome::Error(format!(
            "Unknown command '{cmd}'. Type /help for available commands."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_app::ClientConfig;

    #[test]
    fn qsy_parser_handles_bands_absolute_and_relative_khz_offsets() {
        assert_eq!(parse_qsy_or_offset_hz("20m", None), Some(14_145_000.0));
        assert_eq!(parse_qsy_or_offset_hz("40m", None), Some(7_088_000.0));
        assert_eq!(parse_qsy_or_offset_hz("14.115", None), Some(14_115_000.0));
        assert_eq!(
            parse_qsy_or_offset_hz("+5", Some(14_115_000.0)),
            Some(14_120_000.0)
        );
        assert_eq!(
            parse_qsy_or_offset_hz("-3.5khz", Some(14_115_000.0)),
            Some(14_111_500.0)
        );
        assert_eq!(
            parse_qsy_or_offset_hz("+500hz", Some(14_115_000.0)),
            Some(14_115_500.0)
        );
        assert_eq!(parse_qsy_or_offset_hz("+5", None), None);
    }

    #[test]
    fn slash_commands_validate_arguments_cleanly() {
        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));
        assert_eq!(
            execute_input_line("/help", &ctrl, 1500.0),
            CommandOutcome::SwitchTab(5)
        );
        assert_eq!(
            execute_input_line("/quit", &ctrl, 1500.0),
            CommandOutcome::Quit
        );
        assert!(matches!(
            execute_input_line("/connect", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/connect W7AW G2 9999", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/qsy notafreq", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/busy invalid", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/tx-gain 9.9", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/unknown", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
    }

    #[test]
    fn cq_and_autocq_refuse_to_transmit_without_a_callsign() {
        // A fresh profile (N0CALL placeholder) and a blank callsign are both refused.
        let blank = ClientConfig {
            callsign: "  ".into(),
            ..ClientConfig::default()
        };
        let fresh = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));
        assert!(matches!(
            execute_input_line("/cq", &fresh, 1500.0),
            CommandOutcome::Error(_)
        ));
        let ctrl = Arc::new(AppController::new(blank, Arc::new(|| {})));
        for cmd in ["/cq", "/cq hello", "/autocq", "/autocq start 30 5 test"] {
            match execute_input_line(cmd, &ctrl, 1500.0) {
                CommandOutcome::Error(e) => assert!(e.contains("callsign"), "{cmd}: {e}"),
                other => panic!("{cmd} must be refused without a callsign, got {other:?}"),
            }
        }
        assert!(!ctrl.state.lock().unwrap().auto_cq.active);
        // Stopping Auto-CQ never needs a callsign.
        assert!(matches!(
            execute_input_line("/autocq stop", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
    }

    #[test]
    fn profile_and_narrow_slash_commands_drive_regional_qsy() {
        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));
        let test_prof_name = format!("_test_bandplan_{}", std::process::id());
        ctrl.state.lock().unwrap().profile_name = Some(test_prof_name.clone());

        // List profiles
        match execute_input_line("/profile", &ctrl, 1500.0) {
            CommandOutcome::Notice(m) => {
                assert!(m.contains("*us-fcc"), "expected *us-fcc in {m}");
                assert!(m.contains("uk-rsgb"), "expected uk-rsgb in {m}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }

        // Switch to uk-rsgb and check 80m Wide vs 80m N
        match execute_input_line("/profile uk-rsgb", &ctrl, 1500.0) {
            CommandOutcome::Notice(m) => assert!(m.contains("uk-rsgb")),
            other => panic!("expected Notice, got {other:?}"),
        }
        match execute_input_line("/qsy 80m", &ctrl, 1500.0) {
            CommandOutcome::Notice(m) => assert!(m.contains("3.6350"), "got {m}"),
            other => panic!("expected Notice, got {other:?}"),
        }
        match execute_input_line("/qsy 80m n", &ctrl, 1500.0) {
            CommandOutcome::Notice(m) => {
                assert!(m.contains("3.5850") && m.contains("500 Hz"), "got {m}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }
        assert!(matches!(
            execute_input_line("/profile enforce on", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(ctrl.state.lock().unwrap().config.enforce_bandplan);
        assert!(matches!(
            execute_input_line("/narrow on", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/profile nonexistent-xyz", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));

        // `/profile import` refuses to clobber an existing custom profile unless `--force` is passed.
        let tmp_dir = std::env::temp_dir().join(format!("ohf_tui_import_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        ctrl.state.lock().unwrap().bandplan_registry =
            ohf_proto::ProfileRegistry::load_from_dir(&tmp_dir);

        let mut p1 = ohf_proto::builtin_profile("uk-rsgb").unwrap();
        p1.id = "shack-custom".into();
        p1.summary = "First version".into();
        let src1 = tmp_dir.join("v1.toml");
        std::fs::write(&src1, p1.to_toml_pretty().unwrap()).unwrap();

        let mut p2 = p1.clone();
        p2.summary = "Second version".into();
        let src2 = tmp_dir.join("v2.toml");
        std::fs::write(&src2, p2.to_toml_pretty().unwrap()).unwrap();

        assert!(matches!(
            execute_input_line(&format!("/profile import {}", src1.display()), &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert_eq!(
            ctrl.state
                .lock()
                .unwrap()
                .bandplan_registry
                .get("shack-custom")
                .unwrap()
                .profile
                .summary,
            "First version"
        );

        match execute_input_line(&format!("/profile import {}", src2.display()), &ctrl, 1500.0) {
            CommandOutcome::Error(e) => {
                assert!(e.contains("already exists") && e.contains("--force"), "got: {e}");
            }
            other => panic!("expected overwrite refusal Error, got {other:?}"),
        }
        assert_eq!(
            ctrl.state
                .lock()
                .unwrap()
                .bandplan_registry
                .get("shack-custom")
                .unwrap()
                .profile
                .summary,
            "First version"
        );

        assert!(matches!(
            execute_input_line(
                &format!("/profile import --force {}", src2.display()),
                &ctrl,
                1500.0
            ),
            CommandOutcome::Notice(_)
        ));
        assert_eq!(
            ctrl.state
                .lock()
                .unwrap()
                .bandplan_registry
                .get("shack-custom")
                .unwrap()
                .profile
                .summary,
            "Second version"
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
        let _ = std::fs::remove_file(ClientConfig::config_path_for(Some(&test_prof_name)));
    }

    #[test]
    fn roundtable_and_bulletin_slash_commands_validate_arguments() {
        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));

        assert!(matches!(
            execute_input_line("/join", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/join #PNWNET", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/leave", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/groups", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/say #PNWNET", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/say #PNWNET Hello net!", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/relay bogus", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/relay", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/bulletin list", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/bulletin send #PNWNET missing-pipe", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/bulletin send #PNWNET net.txt | Check-in open", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/bulletin req NT7S notanumber", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/bulletin fill notanumber", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
    }

    #[test]
    fn bulletin_req_defaults_to_the_bulletins_own_destination() {
        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));

        // Unknown bulletin and no DST: refuse instead of transmitting to a made-up group.
        match execute_input_line("/bulletin req NT7S 4242", &ctrl, 1500.0) {
            CommandOutcome::Error(e) => assert!(e.contains("unknown"), "{e}"),
            other => panic!("expected Error, got {other:?}"),
        }

        // A bulletin heard on #EMCOMM: the fill request goes to #EMCOMM.
        ctrl.state
            .lock()
            .unwrap()
            .apply_event(ohf_proto::ServerEvent::BulletinRx {
                phase: "progress".into(),
                bid: 4242,
                orig: "NT7S".into(),
                dst: "#EMCOMM".into(),
                title: "NET.TXT".into(),
                total_blocks: 4,
                received_blocks: 3,
                missing_blocks: vec![1],
                want_header: false,
                total_bytes: 400,
                sha256_hex: None,
                sha_ok: None,
                data_b64: None,
                requester: None,
                snr_db: None,
                error: None,
            });
        match execute_input_line("/bulletin req nt7s 4242", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => {
                assert!(n.contains("#EMCOMM"), "{n}");
                assert!(!n.contains("#PNWNET"), "{n}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }
    }

    #[test]
    fn coordinated_qsy_slash_commands_validate_and_guard_cross_band() {
        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));
        let ls: ohf_proto::LinkStatus = serde_json::from_value(serde_json::json!({
            "callsign": "NT7S",
            "state": "CONNECTED",
            "peer": "W7PEER",
            "session_id": 1,
            "last_disconnect_reason": null,
            "tx_gear": "G4",
            "tx_bps": 3600,
            "narrow_only": false,
            "narrow_locked": false,
            "unattended": false,
            "regulatory_blocks": 0,
            "channel_busy": false,
            "ignore_busy": false,
            "session_carrier_hz": 1500.0,
            "narrow_slots_hz": [600.0, 1150.0, 1700.0, 2250.0],
            "monitor_dgrams": true,
            "dial_freq_hz": 14_115_000.0,
            "cat_live": true,
            "rx_snr_db": 16.0,
            "rx_evm_db": -18.0,
            "tx_check": { "state": "OK", "reports": 1, "best_evm_db": -22.0 },
            "rx_cfo_hz": 0.0,
            "hum_freq_hz": 0.0,
            "delay_spread_ms": 0.0,
            "doppler_coherence": 1.0,
            "tx_queue_bytes": 0,
            "pending_dgrams": 0,
            "pending_beacons": 0,
            "heard_count": 1,
            "in_flight_seq": null,
            "in_flight_rv": null,
            "frames_tx": 1,
            "frames_rx": 1,
            "harq_repairs_tx": 0,
            "harq_repairs_rx": 0,
            "bytes_tx_app": 0,
            "bytes_rx_app": 0,
            "bytes_tx_wire": 0,
            "id_due_in_sec": 500.0,
            "qsy_auto_bands": []
        }))
        .unwrap();
        ctrl.state.lock().unwrap().link_status = Some(ls);

        assert!(matches!(
            execute_input_line("/qsy-peer", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        assert!(matches!(
            execute_input_line("/qsy-peer +5 999", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        match execute_input_line("/qsy-peer +5 12", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => assert!(n.contains("14.1200 MHz"), "got: {n}"),
            other => panic!("expected Notice with 14.1200 MHz, got {other:?}"),
        }
        match execute_input_line("/qsy-peer 40m", &ctrl, 1500.0) {
            CommandOutcome::Error(e) => {
                assert!(e.contains("Cross-band") && e.contains("--confirm"), "got: {e}");
            }
            other => panic!("expected cross-band confirmation error, got {other:?}"),
        }
        assert!(matches!(
            execute_input_line("/qsy-peer 40m --confirm", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        match execute_input_line("/qsy-peer 80m n --confirm", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => assert!(n.contains("[500 Hz]"), "got: {n}"),
            other => panic!("expected narrow Notice for '/qsy-peer 80m n --confirm', got {other:?}"),
        }
        assert!(matches!(
            execute_input_line("/qsy-accept", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/qsy-decline", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert!(matches!(
            execute_input_line("/qsy-cancel", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
    }

    #[test]
    fn cq_uses_narrow_gear_when_live_session_narrow_only_is_active_issue_70() {
        let cfg = ohf_app::ClientConfig {
            callsign: "M9IAN".into(),
            narrow_only: false, // Setup permanent narrow lock is OFF
            initial_gear: "G2".into(),
            ..Default::default()
        };
        let ctrl = Arc::new(AppController::new(cfg, Arc::new(|| {})));

        // Simulate daemon switched to live narrow_only via a 500 Hz preset (`40m n`)
        let ls: ohf_proto::LinkStatus = serde_json::from_value(serde_json::json!({
            "callsign": "M9IAN",
            "state": "IDLE",
            "peer": null,
            "session_id": 0,
            "tx_gear": "N1",
            "tx_bps": 240,
            "narrow_only": true,
            "narrow_locked": false,
            "unattended": false,
            "regulatory_blocks": 0,
            "channel_busy": false,
            "ignore_busy": false,
            "session_carrier_hz": 1500.0,
            "narrow_slots_hz": [],
            "monitor_dgrams": false,
            "dial_freq_hz": 7_044_000.0,
            "rx_snr_db": null,
            "rx_evm_db": null,
            "tx_check": { "state": "none", "reports": 0 },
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
            "id_due_in_sec": 600.0
        }))
        .unwrap();
        ctrl.state.lock().unwrap().link_status = Some(ls);

        match execute_input_line("/cq", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => {
                assert!(n.contains("(N1)"), "expected /cq to use narrow gear N1, got: {n}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }

        // Off-center 500 Hz slot (e.g. S2 @ 1150 Hz) must also use rugged N1 even in Wide mode.
        ctrl.state.lock().unwrap().link_status = None;
        match execute_input_line("/cq", &ctrl, 1150.0) {
            CommandOutcome::Notice(n) => {
                assert!(
                    n.contains("(N1)") && n.contains("1150 Hz"),
                    "expected /cq on narrow slot 1150 Hz to use N1, got: {n}"
                );
            }
            other => panic!("expected Notice, got {other:?}"),
        }
    }

    #[test]
    fn cq_uses_rapid_qso_cq_default_and_cqmsg_and_fileabort_commands() {
        let prof = format!("test-tui-cqmsg-{}", std::process::id());
        let cfg_path = ohf_app::ClientConfig::config_path_for(Some(&prof));
        let _ = std::fs::remove_file(&cfg_path);

        let cfg = ohf_app::ClientConfig {
            callsign: "NT7S".into(),
            grid: "CN85kc".into(),
            ..Default::default()
        };
        let ctrl = Arc::new(AppController::with_profile(
            cfg,
            Some(prof.clone()),
            Arc::new(|| {}),
        ));

        // Default /cq uses CQ DE {CALL} {GRID} (never CQ POTA)
        match execute_input_line("/cq", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => {
                assert!(n.contains("CQ DE NT7S CN85kc"), "got: {n}");
                assert!(!n.contains("POTA"), "default CQ must not say POTA: {n}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }

        // /cqmsg updates template and /cq immediately picks it up
        match execute_input_line("/cqmsg CQ POTA US-1234 DE {CALL} {GRID}", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => {
                assert!(n.contains("CQ POTA US-1234 DE NT7S CN85kc"), "got: {n}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }
        match execute_input_line("/cq", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => {
                assert!(n.contains("CQ POTA US-1234 DE NT7S CN85kc"), "got: {n}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }
        // /cqmsg default restores default
        assert!(matches!(
            execute_input_line("/cqmsg default", &ctrl, 1500.0),
            CommandOutcome::Notice(_)
        ));
        assert_eq!(
            ctrl.state.lock().unwrap().config.rapid_qso_cq,
            ohf_app::DEFAULT_RAPID_QSO_CQ
        );

        // /fileabort validates args and picks active transfer direction automatically
        assert!(matches!(
            execute_input_line("/fileabort bogus", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        match execute_input_line("/fileabort", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => assert!(n.contains("No active file transfer"), "got: {n}"),
            other => panic!("expected Notice, got {other:?}"),
        }
        ctrl.state.lock().unwrap().transfers.push(ohf_app::FileTransferItem {
            id: 1,
            dir: TransferDir::Incoming,
            name: "in.bin".into(),
            size: 1000,
            bytes_done: 200,
            peer: "K5PO".into(),
            sha256: String::new(),
            sha_ok: None,
            path: None,
            done: false,
            error: None,
        });
        match execute_input_line("/fileabort", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => assert!(n.contains("incoming (RX)"), "got: {n}"),
            other => panic!("expected Notice, got {other:?}"),
        }

        // /ohfd backoff, drive, pwr, and abort commands
        ctrl.state.lock().unwrap().config.pwr_dbm = 50; // 100 W
        match execute_input_line("/ohfd backoff 13", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => {
                assert!(n.contains("-13 dB") && n.contains("5 W"), "got: {n}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }
        match execute_input_line("/ohfd drive -10DB", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => {
                assert!(n.contains("-10 dB") && n.contains("10 W"), "got: {n}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }
        match execute_input_line("/ohfd drive 0", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => {
                assert!(n.contains(" 0 dB") && !n.contains("-0 dB"), "got: {n}");
            }
            other => panic!("expected Notice, got {other:?}"),
        }
        assert!(
            !ctrl.state.lock().unwrap().config.ohfd_tx_backoff_db.is_sign_negative(),
            "drive 0 must not store -0.0"
        );
        let _ = execute_input_line("/ohfd drive -10", &ctrl, 1500.0);
        assert!(matches!(
            execute_input_line("/ohfd backoff 45", &ctrl, 1500.0),
            CommandOutcome::Error(_)
        ));
        match execute_input_line("/ohfd pwr 37", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => assert!(n.contains("37 dBm (5 W)"), "got: {n}"),
            other => panic!("expected Notice, got {other:?}"),
        }
        assert_eq!(
            ctrl.state.lock().unwrap().config.effective_ohfd_tx_power_dbm(),
            Some(37)
        );
        match execute_input_line("/ohfd pwr na", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => assert!(n.contains("N/A"), "got: {n}"),
            other => panic!("expected Notice, got {other:?}"),
        }
        assert_eq!(
            ctrl.state.lock().unwrap().config.effective_ohfd_tx_power_dbm(),
            None
        );
        match execute_input_line("/ohfd pwr auto", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => assert!(n.contains("40 dBm (10 W)"), "got: {n}"),
            other => panic!("expected Notice, got {other:?}"),
        }
        match execute_input_line("/ohfd abort", &ctrl, 1500.0) {
            CommandOutcome::Notice(n) => assert!(n.contains("abort"), "got: {n}"),
            other => panic!("expected Notice, got {other:?}"),
        }

        let _ = std::fs::remove_file(&cfg_path);
    }
}
