//! Slash-command parser and dispatcher for `ohf-tui`.

use std::path::PathBuf;
use std::sync::Arc;

use chrono::Utc;
use ohf_app::{
    capture_diagnostics_snapshot, parse_qsy_input_hz, reports_dir, write_diagnostics_bundle,
    AppController, DiagnosticReportInput, ExportedBundle,
    QsoLogEntry, ReportKind, UpdateState,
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
        "/help" | "/?" => CommandOutcome::SwitchTab(4),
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

        "/cq" => {
            if let Some(err) = missing_callsign_error(ctrl) {
                return err;
            }
            let msg_body = line["/cq".len()..].trim();
            let (call, grid, gear) = {
                let st = ctrl.state.lock().unwrap();
                (
                    st.config.callsign.trim().to_ascii_uppercase(),
                    st.config.grid.trim().to_owned(),
                    if st.config.narrow_only {
                        "N1".to_owned()
                    } else {
                        st.config.initial_gear.clone()
                    },
                )
            };
            let text = if msg_body.is_empty() {
                if grid.is_empty() {
                    format!("CQ CQ DE {call} OPEN-HF-2800")
                } else {
                    format!("CQ CQ DE {call} {grid} OPEN-HF-2800")
                }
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
                    let (call, grid, def_int, def_to, stop_reply, gear) = {
                        let st = ctrl.state.lock().unwrap();
                        (
                            st.config.callsign.trim().to_ascii_uppercase(),
                            st.config.grid.trim().to_owned(),
                            st.config.auto_cq_interval_sec.max(15),
                            st.config.auto_cq_timeout_min.max(1),
                            st.config.auto_cq_stop_on_reply,
                            if st.config.narrow_only {
                                "N1".to_owned()
                            } else {
                                st.config.initial_gear.clone()
                            },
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
                    } else if grid.is_empty() {
                        format!("CQ CQ DE {call} OPEN-HF-2800")
                    } else {
                        format!("CQ CQ DE {call} {grid} OPEN-HF-2800")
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
                    "Usage: /qsy <freq|band|+kHz|-kHz> (e.g. /qsy 14.115, /qsy 40m, /qsy +5)".into(),
                );
            }
            let cur_hz = {
                let st = ctrl.state.lock().unwrap();
                st.link_status
                    .as_ref()
                    .and_then(|ls| ls.dial_freq_hz)
                    .or_else(|| {
                        if st.config.manual_freq_hz > 0.0 {
                            Some(st.config.manual_freq_hz)
                        } else {
                            None
                        }
                    })
            };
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

        "/beacon" => {
            ctrl.send_beacon_now();
            CommandOutcome::Notice("Beacon TX requested.".into())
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
                return CommandOutcome::Error("Usage: /tx-gain <0.05..1.50>".into());
            };
            match val.parse::<f32>() {
                Ok(g) if g.is_finite() && (0.05..=1.5).contains(&g) => {
                    ctrl.set_tx_gain(g);
                    CommandOutcome::Notice(format!("TX gain set to {g:.2}."))
                }
                _ => CommandOutcome::Error("TX gain must be between 0.05 and 1.50".into()),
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
                let sub = if st.config.narrow_only {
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
        assert_eq!(parse_qsy_or_offset_hz("20m", None), Some(14_115_000.0));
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
            CommandOutcome::SwitchTab(4)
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
}
