//! Layer 2 Control & Events JSON-lines TCP server (`:7350`).
//!
//! Direct Rust port of `modem/open_hf_l2/api_server.py`, maintaining 100% IPC parity with
//! `ohf-gui`, `ohf-app`, and Phase 3 CLI/script clients.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use directories::ProjectDirs;
use ohf_l2::{AutoFileReceiver, FileRxEvent, OpenHFLinkEngine, FILE_STREAM_ID};
use ohf_proto::{
    resolve_profile_id, BandplanProfile, GearId, LinkStatus, DEFAULT_NARROW_SLOTS_HZ,
};
use ohf_rig::{format_busy_levels, list_serial_ports, parse_freq_input_hz, probe_audio_devices};
use serde_json::{json, Map as JsonMap, Value as JsonValue};

use crate::telemetry_srv::OhftTelemetryServer;

struct ClientEntry {
    id: u64,
    writer: TcpStream,
}

pub type ShutdownCb = Arc<dyn Fn(&str) + Send + Sync>;
/// Returns `true` if the TX backend actually keyed and emitted the OHFD audio frame. The flag is
/// the beacon's own abort request, which the backend must honour up to the moment it keys.
pub type OhfdTxFn = Arc<dyn Fn(&[f64], &AtomicBool) -> bool + Send + Sync>;
/// Stops the OHFD beacon currently on air. Must only ever affect an OHFD beacon, never an engine
/// (L2) frame that owns the transmitter.
pub type OhfdAbortFn = Arc<dyn Fn() + Send + Sync>;

struct ApiInner {
    engine: Arc<OpenHFLinkEngine>,
    telemetry: Option<Arc<OhftTelemetryServer>>,
    on_shutdown: Option<ShutdownCb>,
    file_receiver: Option<Mutex<AutoFileReceiver>>,
    running: AtomicBool,
    next_client_id: AtomicU64,
    clients: Mutex<Vec<ClientEntry>>,
    cal_owner_id: Mutex<Option<u64>>,
    status_cache: Mutex<(Option<String>, Instant)>,
    busy_watch: Mutex<(Option<bool>, Instant)>,
    pskreporter_active: AtomicBool,
    ohfd: Mutex<Option<Arc<crate::ohfd::OhfdService>>>,
    ohfd_tx_fn: Mutex<Option<OhfdTxFn>>,
    ohfd_abort_fn: Mutex<Option<OhfdAbortFn>>,
    igate: Mutex<Option<Arc<ohf_igate::OhfIgate>>>,
    /// `(aprs passcode present, startup notice)` reported by the daemon for the iGate.
    igate_daemon_status: Mutex<(Option<bool>, Option<String>)>,
}

impl ApiInner {
    fn decorate_status(&self, mut st: LinkStatus) -> LinkStatus {
        st.pskreporter_active = Some(self.pskreporter_active.load(Ordering::Relaxed));
        if let Some(ref svc) = *self.ohfd.lock().unwrap() {
            let snap = svc.status();
            st.ohfd_enabled = Some(snap.enabled);
            st.ohfd_center_hz = Some(snap.center_hz);
            st.ohfd_rx_count = snap.rx_count;
            st.ohfd_tx_count = snap.tx_count;
            st.ohfd_tx_active = snap.tx_active;
            st.ohfd_tx_backoff_supported = true;
            st.ohfd_last_scan_ms = snap.last_scan_ms;
            st.ohfd_last_error = snap.last_error;
            st.ohfd_log_path = snap.log_path;
        }
        let (pass_set, notice) = self.igate_daemon_status.lock().unwrap().clone();
        st.igate_aprs_passcode_set = pass_set;
        if let Some(ref ig) = *self.igate.lock().unwrap() {
            let snap = ig.stats();
            st.igate_active = Some(true);
            st.igate_aprs_sent = snap.aprs_sent;
            st.igate_sondehub_sent = snap.sondehub_sent;
            st.igate_psk_forwarded = snap.psk_forwarded;
            st.igate_last_error = snap.last_error.or(notice);
        } else {
            st.igate_active = Some(false);
            st.igate_last_error = notice;
        }
        st
    }
    fn broadcast(&self, msg: &JsonValue) {
        let Ok(mut raw) = serde_json::to_string(msg) else {
            return;
        };
        raw.push('\n');
        let bytes = raw.as_bytes();
        let mut clients = self.clients.lock().unwrap();
        clients.retain_mut(|c| c.writer.write_all(bytes).is_ok());
    }

    fn status_to_event(st: &LinkStatus) -> JsonValue {
        let mut obj = serde_json::to_value(st)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        obj.insert("event".into(), json!("LINK_STATUS"));
        JsonValue::Object(obj)
    }

    fn status_change_fingerprint(st: &LinkStatus) -> String {
        let pending_key: Vec<(String, u16, String, Option<i64>, i64)> = st
            .tx_pending
            .iter()
            .map(|i| {
                (
                    i.kind.clone(),
                    i.seq,
                    i.state.clone(),
                    i.expires_in_sec.map(|v| v as i64),
                    if i.state == "waiting" {
                        i.held_sec as i64
                    } else {
                        0
                    },
                )
            })
            .collect();
        let hist_tail: Vec<(u16, &str, &str)> = st
            .tx_history
            .iter()
            .rev()
            .take(3)
            .map(|h| (h.seq, h.state.as_str(), h.utc.as_str()))
            .collect();
        format!(
            "{:?}|{}|{}|{}|{}|{:?}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{:?}|{:?}|{}|{:?}|{:?}|{}|{}|{:?}|{}|{}|{}|{}|{}|{}|{:?}|{:?}|{:?}|{:?}|{}|{}|{}|{}|{:?}|{}|{}|{:?}|{}|{}|{}|{:?}|{:?}|{}|{:?}|{:?}|{}|{}|{}|{:?}",
            st.dial_freq_hz,
            st.channel_busy,
            st.ignore_busy,
            st.monitor_dgrams,
            st.state,
            st.peer,
            st.tx_gear,
            st.tx_bps,
            st.frames_tx,
            st.frames_rx,
            st.pending_dgrams,
            st.pending_beacons,
            st.tx_queue_bytes,
            st.heard_count,
            st.regulatory_blocks,
            st.narrow_only,
            st.narrow_locked,
            st.beacon_enabled,
            st.tx_check.state,
            st.tx_check.reports,
            st.cat_live,
            st.cat_rig_model,
            st.tx_waiting_busy,
            st.tx_waiting_sec.map(|v| v as i64),
            pending_key,
            st.tx_hold,
            st.calibrating_tx,
            st.tx_gain,
            st.cw_id_enabled,
            st.cw_id_tx_count,
            st.rx_audio_drops,
            st.rx_scans_shed,
            st.rx_scans_shed_recent > 0,
            st.rx_queue_depth >= 8,
            hist_tail,
            st.busy_sensitivity,
            st.busy_threshold_offset_db,
            st.tx_expire_sec,
            st.rx_channel_seq,
            st.peer_report_seq,
            st.profile_id,
            st.enforce_bandplan,
            st.bandplan_advisory,
            st.nav_remaining_sec > 0.0,
            st.csma_backoff_sec > 0.0,
            st.joined_talkgroups,
            st.relay_enabled,
            st.relay_tx_count,
            st.qsy_state,
            st.qsy_qid,
            st.qsy_target_hz,
            st.qsy_auto_same_band,
            st.qsy_auto_bands,
            st.narrow_slots_hz,
            // OHFD fields (PR #100 review): the TX ACTIVE badge / Stop TX must update within one
            // poll, not wait for the 2 s forced refresh.
            st.ohfd_tx_active,
            st.ohfd_tx_count,
            st.ohfd_rx_count,
            st.ohfd_last_error,
        )
    }

    /// Decorated status plus its change fingerprint for the poll loop. Decorating first matters:
    /// the OHFD / iGate fields only exist after `decorate_status` (PR #100 review).
    fn poll_status_and_key(&self) -> (LinkStatus, String) {
        let st = self.decorate_status(self.engine.get_status());
        let key = Self::status_change_fingerprint(&st);
        (st, key)
    }

    fn broadcast_status(&self, status: Option<LinkStatus>) {
        let st = self.decorate_status(status.unwrap_or_else(|| self.engine.get_status()));
        let key = Self::status_change_fingerprint(&st);
        {
            let mut cache = self.status_cache.lock().unwrap();
            *cache = (Some(key), Instant::now());
        }
        self.broadcast(&Self::status_to_event(&st));
    }

    fn log_busy_snapshot(
        &self,
        busy: bool,
        levels: &ohf_l2::BusyLevelsSnapshot,
        reason: &str,
        period: Option<JsonValue>,
    ) {
        let mut fields = JsonMap::new();
        fields.insert("reason".into(), json!(reason));
        fields.insert("channel_busy".into(), json!(busy));
        fields.insert("ignore_busy".into(), json!(self.engine.is_ignore_busy()));
        for (k, v) in &levels.fields {
            fields.insert(k.clone(), v.clone());
        }
        if let Some(p) = period {
            fields.insert("period".into(), p);
        }
        self.engine.log_event("busy_snapshot", fields);
    }

    fn watch_busy(&self) {
        let backend = self.engine.backend();
        let busy = backend.is_channel_busy();
        let mut bw = self.busy_watch.lock().unwrap();
        let prev = bw.0;
        let last_snap = bw.1;
        bw.0 = Some(busy);
        let periodic_due = last_snap.elapsed() >= Duration::from_secs(30);
        if periodic_due {
            bw.1 = Instant::now();
        }
        drop(bw);

        if let Some(p) = prev {
            if p != busy {
                let levels = backend.busy_levels();
                let label = if busy { "BUSY" } else { "clear" };
                self.engine.trace_line(&format!(
                    "[BUSY] Channel {label}{}",
                    format_busy_levels(&levels)
                ));
                self.log_busy_snapshot(busy, &levels, "busy_change", None);
            }
        }
        if periodic_due {
            let levels = backend.busy_levels();
            let period = backend.take_busy_period_stats();
            self.log_busy_snapshot(busy, &levels, "periodic", period);
        }
    }

    fn emit_file_rx_events(&self, events: Vec<FileRxEvent>) {
        for ev in events {
            match ev.phase.as_str() {
                "start" => {
                    println!(
                        "[ohf-daemon] Incoming file: {} ({} B)...",
                        ev.name,
                        ev.size.unwrap_or(0)
                    );
                }
                "error" => {
                    println!(
                        "[ohf-daemon] File RX error: {}",
                        ev.error.as_deref().unwrap_or("unknown error")
                    );
                }
                "aborted" => {
                    println!(
                        "[ohf-daemon] File RX aborted ({}): {}",
                        ev.name,
                        ev.error.as_deref().unwrap_or("aborted")
                    );
                }
                "complete" => {
                    let tag = if ev.sha_ok.unwrap_or(false) {
                        "PASS"
                    } else {
                        "FAIL"
                    };
                    println!(
                        "[ohf-daemon] Saved {} ({} B, SHA-256 {tag})",
                        ev.path.as_deref().unwrap_or("?"),
                        ev.size.unwrap_or(0)
                    );
                    let mut fields = JsonMap::new();
                    fields.insert("name".into(), json!(ev.name));
                    fields.insert("size".into(), json!(ev.size));
                    fields.insert("sha_ok".into(), json!(ev.sha_ok));
                    fields.insert("sha256".into(), json!(ev.sha256));
                    self.engine.log_event("file_rx_complete", fields);
                }
                _ => {}
            }
            let msg = json!({
                "event": "FILE_RX",
                "phase": ev.phase,
                "name": ev.name,
                "size": ev.size,
                "sha256": ev.sha256,
                "bytes_rx": ev.bytes_rx,
                "pct": ev.pct,
                "path": ev.path,
                "sha_ok": ev.sha_ok,
                "snr_db": ev.snr_db,
                "peer": ev.peer,
                "error": ev.error,
            });
            self.broadcast(&msg);
        }
    }

    fn handle_cmd(&self, line: &str, client_id: u64) -> JsonValue {
        let req: JsonValue = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return json!({"ok": false, "error": e.to_string()}),
        };
        let cmd = req
            .get("cmd")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        // Boolean fields: missing/null -> default, true/false or 0/1 accepted, anything else is an error (never
        // silently the default: for SET_IGNORE_BUSY that would turn the busy override on). Same rule as Python's
        // `_req_bool` in api_server.py.
        macro_rules! req_opt_bool {
            ($key:literal) => {
                match parse_opt_bool(&req, $key) {
                    Ok(v) => v,
                    Err(e) => return json!({"ok": false, "cmd": cmd, "error": e}),
                }
            };
        }
        macro_rules! req_bool {
            ($key:literal, $default:expr) => {
                req_opt_bool!($key).unwrap_or($default)
            };
        }
        // Strict numeric fields: missing/null -> default/None, valid JSON number in range accepted,
        // anything else (strings, booleans, arrays, objects, out-of-range integers) is an error
        // rather than silently falling back to a default or clearing state (e.g. SET_FREQ).
        macro_rules! req_opt_u64 {
            ($key:literal) => {
                match parse_opt_u64(&req, $key) {
                    Ok(v) => v,
                    Err(e) => return json!({"ok": false, "cmd": cmd, "error": e}),
                }
            };
        }
        macro_rules! req_u64 {
            ($key:literal, $default:expr) => {
                req_opt_u64!($key).unwrap_or($default)
            };
        }
        macro_rules! req_opt_u16 {
            ($key:literal) => {
                match parse_opt_u16(&req, $key) {
                    Ok(v) => v,
                    Err(e) => return json!({"ok": false, "cmd": cmd, "error": e}),
                }
            };
        }
        macro_rules! req_opt_u8 {
            ($key:literal) => {
                match parse_opt_u8(&req, $key) {
                    Ok(v) => v,
                    Err(e) => return json!({"ok": false, "cmd": cmd, "error": e}),
                }
            };
        }
        macro_rules! req_u8 {
            ($key:literal, $default:expr) => {
                req_opt_u8!($key).unwrap_or($default)
            };
        }
        macro_rules! req_opt_f64 {
            ($key:literal) => {
                match parse_opt_f64(&req, $key) {
                    Ok(v) => v,
                    Err(e) => return json!({"ok": false, "cmd": cmd, "error": e}),
                }
            };
        }
        macro_rules! req_f64 {
            ($key:literal, $default:expr) => {
                req_opt_f64!($key).unwrap_or($default)
            };
        }

        match cmd.as_str() {
            "STATUS" => {
                let mut obj = serde_json::to_value(self.decorate_status(self.engine.get_status()))
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                obj.insert("ok".into(), json!(true));
                obj.insert("event".into(), json!("LINK_STATUS"));
                JsonValue::Object(obj)
            }
            "CONNECT" => {
                let Some(peer) = req.get("peer").and_then(JsonValue::as_str) else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing 'peer'"});
                };
                let gear = req
                    .get("gear")
                    .and_then(JsonValue::as_str)
                    .and_then(GearId::from_str_id);
                let carrier_hz = req_opt_f64!("carrier_hz");
                match self.engine.connect(peer, gear, carrier_hz) {
                    Ok(()) => json!({"ok": true, "cmd": cmd}),
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e.to_string()}),
                }
            }
            "DISCONNECT" => {
                self.engine.disconnect();
                json!({"ok": true, "cmd": cmd})
            }
            "ABORT" => {
                self.engine.abort();
                self.broadcast_status(None);
                json!({"ok": true, "cmd": cmd})
            }
            "SET_CW_ID" => {
                let enabled = req_bool!("enabled", true);
                let applied = self.engine.set_cw_id_enabled(enabled);
                self.broadcast_status(None);
                json!({"ok": true, "cmd": cmd, "cw_id_enabled": applied})
            }
            "STREAM_OPEN" => {
                let stream_id = req_u8!("stream_id", 1);
                let name = req.get("name").and_then(JsonValue::as_str).unwrap_or("");
                let compressible = req_bool!("compressible", true);
                let urgent = req_bool!("urgent", false);
                let resume_offset = req_u64!("resume_offset", 0);
                self.engine
                    .open_stream(stream_id, name, compressible, urgent, resume_offset);
                json!({"ok": true, "cmd": cmd})
            }
            "STREAM_DATA" => {
                let Some(b64) = req.get("data_b64").and_then(JsonValue::as_str) else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing 'data_b64'"});
                };
                let raw = match B64.decode(b64) {
                    Ok(v) => v,
                    Err(e) => return json!({"ok": false, "cmd": cmd, "error": e.to_string()}),
                };
                let stream_id = req_u8!("stream_id", 1);
                let fin = req_bool!("fin", false);
                let urgent = req_opt_bool!("urgent");
                let compressible = req_opt_bool!("compressible");
                match self
                    .engine
                    .send_stream_data(stream_id, &raw, fin, urgent, compressible)
                {
                    Ok(q_len) => json!({"ok": true, "cmd": cmd, "tx_buf_bytes": q_len}),
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e.to_string()}),
                }
            }
            "STREAM_RESUME" => {
                let stream_id = req_u8!("stream_id", 1);
                let rx_offset = req_u64!("rx_offset", 0);
                self.engine.request_stream_resume(stream_id, rx_offset);
                json!({"ok": true, "cmd": cmd})
            }
            "STREAM_ABORT" => {
                let stream_id = req_u8!("stream_id", FILE_STREAM_ID);
                let side = match req.get("side") {
                    None | Some(JsonValue::Null) => "tx",
                    Some(JsonValue::String(s)) => s.as_str(),
                    Some(other) => {
                        return json!({"ok": false, "cmd": cmd, "error": format!("'side' must be a string, got {other}")});
                    }
                };
                match self.engine.abort_stream(stream_id, side) {
                    Ok(aborted) => {
                        self.broadcast_status(None);
                        json!({
                            "ok": true,
                            "cmd": cmd,
                            "stream_id": stream_id,
                            "side": side.trim().to_ascii_lowercase(),
                            "aborted": aborted
                        })
                    }
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e}),
                }
            }
            "DGRAM_TX" => {
                let Some(b64) = req.get("data_b64").and_then(JsonValue::as_str) else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing 'data_b64'"});
                };
                let raw = match B64.decode(b64) {
                    Ok(v) => v,
                    Err(e) => return json!({"ok": false, "cmd": cmd, "error": e.to_string()}),
                };
                let dst = req.get("dst").and_then(JsonValue::as_str).unwrap_or("CQ");
                let gear = req
                    .get("gear")
                    .and_then(JsonValue::as_str)
                    .and_then(GearId::from_str_id);
                let stream_id = req_u8!("stream_id", 0);
                let seq = req_opt_u16!("seq");
                let rv = req_u8!("rv", 0);
                let ack_req = req_bool!("ack_req", false);
                let carrier_hz = req_opt_f64!("carrier_hz");
                let backoff_ms = req_f64!("backoff_ms", 0.0);
                match self.engine.send_datagram(
                    dst, &raw, gear, stream_id, seq, rv, ack_req, carrier_hz, backoff_ms,
                ) {
                    Ok(assigned_seq) => json!({"ok": true, "cmd": cmd, "seq": assigned_seq}),
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e.to_string()}),
                }
            }
            "DGRAM_CANCEL" => {
                let n = self.engine.cancel_pending_dgrams();
                json!({"ok": true, "cmd": cmd, "cancelled": n})
            }
            "SET_MONITOR" => {
                let enabled = req_bool!("enabled", true);
                self.engine.set_monitor_dgrams(enabled);
                self.broadcast_status(None);
                json!({"ok": true, "cmd": cmd, "monitor_dgrams": enabled})
            }
            "SET_TX_HOLD" => {
                let enabled = req_bool!("enabled", true);
                let hold = self.engine.set_tx_hold(enabled);
                self.broadcast_status(None);
                json!({"ok": true, "cmd": cmd, "tx_hold": hold})
            }
            "SET_NARROW_ONLY" => {
                let enabled = req_bool!("enabled", true);
                let ok = self.engine.set_narrow_only(enabled);
                let cur = self.engine.is_narrow_only();
                self.broadcast_status(None);
                if ok {
                    json!({"ok": true, "cmd": cmd, "narrow_only": cur})
                } else {
                    json!({
                        "ok": false,
                        "cmd": cmd,
                        "narrow_only": cur,
                        "error": "Wide mode refused: --narrow-only is locked or outside unattended wide subbands"
                    })
                }
            }
            "SET_NARROW_SLOTS" => {
                let enabled_opt = req_opt_bool!("enabled");
                let slots_opt: Option<Vec<f64>> = match req.get("slots_hz") {
                    None | Some(JsonValue::Null) => None,
                    Some(JsonValue::Array(arr)) => {
                        if arr.len() > 8 {
                            return json!({
                                "ok": false,
                                "cmd": cmd,
                                "error": "'slots_hz' accepts at most 8 slot frequencies"
                            });
                        }
                        let mut out = Vec::with_capacity(arr.len());
                        for item in arr {
                            let Some(f) = item.as_f64() else {
                                return json!({
                                    "ok": false,
                                    "cmd": cmd,
                                    "error": format!("'slots_hz' elements must be numbers, got {item}")
                                });
                            };
                            if !f.is_finite() || !(250.0..=2800.0).contains(&f) {
                                return json!({
                                    "ok": false,
                                    "cmd": cmd,
                                    "error": format!("'slots_hz' frequency {f} Hz must be in 250..=2800 Hz")
                                });
                            }
                            out.push(f);
                        }
                        Some(out)
                    }
                    Some(other) => {
                        return json!({
                            "ok": false,
                            "cmd": cmd,
                            "error": format!("'slots_hz' must be an array of numbers, got {other}")
                        });
                    }
                };
                let target_slots: Vec<f64> = match (enabled_opt, slots_opt) {
                    (Some(false), Some(ref s)) if !s.is_empty() => {
                        return json!({
                            "ok": false,
                            "cmd": cmd,
                            "error": "Cannot set 'enabled': false with non-empty 'slots_hz'"
                        });
                    }
                    (Some(true), Some(ref s)) if s.is_empty() => {
                        return json!({
                            "ok": false,
                            "cmd": cmd,
                            "error": "Cannot set 'enabled': true with empty 'slots_hz'"
                        });
                    }
                    (_, Some(s)) => s,
                    (Some(true), None) => DEFAULT_NARROW_SLOTS_HZ.iter().map(|&f| f as f64).collect(),
                    (Some(false), None) => Vec::new(),
                    (None, None) => {
                        return json!({
                            "ok": false,
                            "cmd": cmd,
                            "error": "SET_NARROW_SLOTS requires 'enabled' or 'slots_hz'"
                        });
                    }
                };
                match self.engine.set_narrow_slots_hz(&target_slots) {
                    Ok(applied) => {
                        self.broadcast_status(None);
                        json!({
                            "ok": true,
                            "cmd": cmd,
                            "enabled": !applied.is_empty(),
                            "narrow_slots_hz": applied
                        })
                    }
                    Err(e) => {
                        let cur = self.engine.backend().get_narrow_slots_hz();
                        json!({
                            "ok": false,
                            "cmd": cmd,
                            "enabled": !cur.is_empty(),
                            "narrow_slots_hz": cur,
                            "error": e
                        })
                    }
                }
            }
            "SET_ENFORCE_BANDPLAN" => {
                let enabled = req_bool!("enabled", false);
                self.engine.set_enforce_bandplan(enabled);
                self.broadcast_status(None);
                json!({"ok": true, "cmd": cmd, "enforce_bandplan": enabled})
            }
            "SET_PROFILE" => {
                let enforce = req_opt_bool!("enforce_bandplan");
                let resolved = if let Some(prof_val) = req.get("profile").filter(|v| !v.is_null()) {
                    serde_json::from_value::<BandplanProfile>(prof_val.clone())
                        .map_err(|e| format!("Invalid 'profile' object: {e}"))
                } else if let Some(id_val) = req.get("profile_id").filter(|v| !v.is_null()) {
                    match id_val.as_str() {
                        Some(id_s) => {
                            let root = ProjectDirs::from("org", "open-hf-2800", "open-hf-2800")
                                .map(|p| p.data_local_dir().join("profiles"));
                            // IDs only: a path here would let any API client make the daemon
                            // read arbitrary files (and echo them back in the TOML parse error).
                            resolve_profile_id(id_s, root.as_deref()).map_err(|e| e.to_string())
                        }
                        None => Err(format!("'profile_id' must be a string, got {id_val}")),
                    }
                } else {
                    Err("SET_PROFILE requires 'profile' or 'profile_id'".to_owned())
                };
                match resolved.and_then(|p| self.engine.set_profile(p, enforce)) {
                    Ok(()) => {
                        let p = self.engine.active_profile();
                        let enf = self.engine.is_enforce_bandplan();
                        self.broadcast_status(None);
                        json!({
                            "ok": true,
                            "cmd": cmd,
                            "profile_id": p.id,
                            "profile_name": p.name,
                            "enforce_bandplan": enf,
                        })
                    }
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e}),
                }
            }
            "JOIN_TALKGROUP" => {
                let Some(group) = req.get("group").and_then(JsonValue::as_str) else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing 'group' string"});
                };
                match self.engine.join_talkgroup(group) {
                    Ok(norm) => {
                        let groups = self.engine.joined_talkgroups();
                        self.broadcast_status(None);
                        json!({"ok": true, "cmd": cmd, "group": norm, "joined_talkgroups": groups})
                    }
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e.to_string()}),
                }
            }
            "LEAVE_TALKGROUP" => {
                let Some(group) = req.get("group").and_then(JsonValue::as_str) else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing 'group' string"});
                };
                match self.engine.leave_talkgroup(group) {
                    Ok(norm) => {
                        let groups = self.engine.joined_talkgroups();
                        self.broadcast_status(None);
                        json!({"ok": true, "cmd": cmd, "group": norm, "removed": true, "joined_talkgroups": groups})
                    }
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e.to_string()}),
                }
            }
            "SET_RELAY" => {
                let enabled = req_bool!("enabled", false);
                match self.engine.set_relay_enabled(enabled) {
                    Ok(cur) => {
                        self.broadcast_status(None);
                        json!({"ok": true, "cmd": cmd, "relay_enabled": cur})
                    }
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e}),
                }
            }
            "RELAY_LAST" => {
                let group = match req.get("group") {
                    None | Some(JsonValue::Null) => None,
                    Some(JsonValue::String(s)) => Some(s.as_str()),
                    Some(other) => {
                        return json!({
                            "ok": false,
                            "cmd": cmd,
                            "error": format!("'group' must be a string, got {other}")
                        });
                    }
                };
                match self.engine.relay_last_talkgroup(group) {
                    Ok(seq) => {
                        self.broadcast_status(None);
                        json!({"ok": true, "cmd": cmd, "seq": seq})
                    }
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e}),
                }
            }
            "BULLETIN_SEND" => {
                let Some(dst) = req.get("dst").and_then(JsonValue::as_str) else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing 'dst' string"});
                };
                let Some(b64) = req.get("data_b64").and_then(JsonValue::as_str) else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing 'data_b64' string"});
                };
                let raw = match B64.decode(b64) {
                    Ok(v) => v,
                    Err(e) => return json!({"ok": false, "cmd": cmd, "error": e.to_string()}),
                };
                let title = match req.get("title") {
                    None | Some(JsonValue::Null) => "",
                    Some(JsonValue::String(s)) => s.as_str(),
                    Some(other) => {
                        return json!({"ok": false, "cmd": cmd, "error": format!("'title' must be a string, got {other}")});
                    }
                };
                let gear = match req.get("gear") {
                    None | Some(JsonValue::Null) => None,
                    Some(JsonValue::String(s)) => match GearId::from_str_id(s) {
                        Some(g) => Some(g),
                        None => {
                            return json!({"ok": false, "cmd": cmd, "error": format!("Unknown 'gear': {s}")});
                        }
                    },
                    Some(other) => {
                        return json!({"ok": false, "cmd": cmd, "error": format!("'gear' must be a string, got {other}")});
                    }
                };
                let compress = req_bool!("compress", true);
                let carrier_hz = req_opt_f64!("carrier_hz");
                match self
                    .engine
                    .send_bulletin(dst, title, &raw, gear, carrier_hz, compress)
                {
                    Ok((bid, total_blocks)) => {
                        self.broadcast_status(None);
                        json!({"ok": true, "cmd": cmd, "bid": bid, "total_blocks": total_blocks})
                    }
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e}),
                }
            }
            "BULLETIN_REQ_FILLS" => {
                let Some(bid) = req_opt_u16!("bid") else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing 'bid' u16"});
                };
                let Some(orig) = req.get("orig").and_then(JsonValue::as_str) else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing 'orig' string"});
                };
                let Some(dst) = req.get("dst").and_then(JsonValue::as_str) else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing 'dst' string"});
                };
                let gear = match req.get("gear") {
                    None | Some(JsonValue::Null) => None,
                    Some(JsonValue::String(s)) => match GearId::from_str_id(s) {
                        Some(g) => Some(g),
                        None => {
                            return json!({"ok": false, "cmd": cmd, "error": format!("Unknown 'gear': {s}")});
                        }
                    },
                    Some(other) => {
                        return json!({"ok": false, "cmd": cmd, "error": format!("'gear' must be a string, got {other}")});
                    }
                };
                let carrier_hz = req_opt_f64!("carrier_hz");
                match self
                    .engine
                    .request_bulletin_fills(orig, bid, dst, gear, carrier_hz)
                {
                    Ok(seq) => {
                        self.broadcast_status(None);
                        json!({"ok": true, "cmd": cmd, "seq": seq})
                    }
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e}),
                }
            }
            "BULLETIN_SEND_FILLS" => {
                let Some(bid) = req_opt_u16!("bid") else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing 'bid' u16"});
                };
                let dst = match req.get("dst") {
                    None | Some(JsonValue::Null) => None,
                    Some(JsonValue::String(s)) => Some(s.as_str()),
                    Some(other) => {
                        return json!({"ok": false, "cmd": cmd, "error": format!("'dst' must be a string, got {other}")});
                    }
                };
                let gear = match req.get("gear") {
                    None | Some(JsonValue::Null) => None,
                    Some(JsonValue::String(s)) => match GearId::from_str_id(s) {
                        Some(g) => Some(g),
                        None => {
                            return json!({"ok": false, "cmd": cmd, "error": format!("Unknown 'gear': {s}")});
                        }
                    },
                    Some(other) => {
                        return json!({"ok": false, "cmd": cmd, "error": format!("'gear' must be a string, got {other}")});
                    }
                };
                let carrier_hz = req_opt_f64!("carrier_hz");
                let orig = match req.get("orig") {
                    None | Some(JsonValue::Null) => None,
                    Some(JsonValue::String(s)) => Some(s.as_str()),
                    Some(other) => {
                        return json!({"ok": false, "cmd": cmd, "error": format!("'orig' must be a string, got {other}")});
                    }
                };
                let include_header = req_bool!("include_header", false);
                let mut blocks: Vec<u16> = Vec::new();
                if let Some(bv) = req.get("blocks").filter(|v| !v.is_null()) {
                    let Some(arr) = bv.as_array() else {
                        return json!({"ok": false, "cmd": cmd, "error": format!("'blocks' must be an array of integers, got {bv}")});
                    };
                    for item in arr {
                        let Some(u) = item.as_u64().and_then(|n| u16::try_from(n).ok()) else {
                            return json!({"ok": false, "cmd": cmd, "error": format!("'blocks' element must be u16, got {item}")});
                        };
                        blocks.push(u);
                    }
                }
                match self.engine.send_bulletin_fills(
                    bid,
                    orig,
                    dst,
                    &blocks,
                    include_header,
                    gear,
                    carrier_hz,
                ) {
                    Ok(queued) => {
                        self.broadcast_status(None);
                        json!({"ok": true, "cmd": cmd, "queued": queued})
                    }
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e}),
                }
            }
            "TX_CANCEL" => {
                let seq = req_opt_u16!("seq");
                let kind = req.get("kind").and_then(JsonValue::as_str);
                let n = self.engine.cancel_pending_tx(seq, kind);
                self.broadcast_status(None);
                json!({"ok": true, "cmd": cmd, "cancelled": n})
            }
            "SET_BUSY_SETTINGS" => {
                let sens = match req.get("sensitivity") {
                    None | Some(JsonValue::Null) => None,
                    Some(JsonValue::String(s)) => Some(s.as_str()),
                    Some(other) => {
                        return json!({
                            "ok": false,
                            "cmd": cmd,
                            "error": format!("'sensitivity' must be a string, got {other}")
                        });
                    }
                };
                let extra = req_opt_f64!("extra_offset_db");
                let res = self.engine.set_busy_settings(sens, extra, "api");
                let (cur_preset, cur_offset) = self.engine.busy_settings();
                self.broadcast_status(None);
                let mut obj = JsonMap::new();
                obj.insert("cmd".into(), json!(cmd));
                obj.insert("busy_sensitivity".into(), json!(cur_preset));
                obj.insert("busy_threshold_offset_db".into(), json!(cur_offset));
                match res {
                    Ok(_) => {
                        obj.insert("ok".into(), json!(true));
                    }
                    Err(e) => {
                        obj.insert("ok".into(), json!(false));
                        obj.insert("error".into(), json!(e));
                    }
                }
                JsonValue::Object(obj)
            }
            "SET_TX_EXPIRE" => {
                let secs = req_opt_f64!("tx_expire_sec");
                let applied = self.engine.set_tx_expire(secs, "api");
                self.broadcast_status(None);
                json!({"ok": true, "cmd": cmd, "tx_expire_sec": applied})
            }
            "SET_IGNORE_BUSY" => {
                let enabled = req_bool!("enabled", true);
                let ok = self.engine.set_ignore_busy(enabled);
                self.broadcast_status(None);
                let mut obj = JsonMap::new();
                obj.insert("ok".into(), json!(ok));
                obj.insert("cmd".into(), json!(cmd));
                obj.insert("ignore_busy".into(), json!(self.engine.is_ignore_busy()));
                if !ok {
                    obj.insert(
                        "error".into(),
                        json!("Busy override is not available in --unattended mode"),
                    );
                }
                JsonValue::Object(obj)
            }
            "GET_HEARD" => {
                let max_age = req_opt_f64!("max_age_sec");
                json!({"ok": true, "cmd": cmd, "heard": self.engine.get_heard(max_age)})
            }
            "BEACON_TX" => {
                let grid = req.get("grid").and_then(JsonValue::as_str);
                let pwr_dbm = req_opt_u8!("pwr_dbm");
                let caps = req_opt_u8!("caps");
                let narrow = req_opt_bool!("narrow");
                let carrier_hz = req_opt_f64!("carrier_hz");
                let bseq = self
                    .engine
                    .send_beacon_now(grid, pwr_dbm, caps, narrow, carrier_hz);
                json!({"ok": true, "cmd": cmd, "beacon_seq": bseq})
            }
            "BEACON_CONFIG" => {
                let grid = req.get("grid").and_then(JsonValue::as_str).unwrap_or("");
                let pwr_dbm = req_u8!("pwr_dbm", 37);
                let interval_sec = req_f64!("interval_sec", 0.0);
                let caps = req_u8!("caps", 0);
                let narrow = req_bool!("narrow", true);
                let carrier_hz = req_f64!("carrier_hz", 1500.0);
                let cfg = self.engine.configure_beacon(
                    grid,
                    pwr_dbm,
                    interval_sec,
                    caps,
                    narrow,
                    carrier_hz,
                );
                self.broadcast_status(None);
                json!({
                    "ok": true,
                    "cmd": cmd,
                    "config": {
                        "enabled": cfg.enabled,
                        "grid": cfg.grid,
                        "pwr_dbm": cfg.pwr_dbm,
                        "caps": cfg.caps,
                        "interval_sec": cfg.interval_sec,
                        "narrow": cfg.narrow_mode,
                        "carrier_hz": cfg.carrier_hz,
                    }
                })
            }
            "SET_FREQ" | "QSY" => {
                let raw_hz = req_opt_f64!("freq_hz");
                let raw_mhz = req_opt_f64!("freq_mhz");
                let raw_txt = match req.get("freq") {
                    None | Some(JsonValue::Null) => None,
                    Some(JsonValue::String(s)) => Some(s.clone()),
                    Some(JsonValue::Number(n)) => Some(n.to_string()),
                    Some(other) => {
                        return json!({
                            "ok": false,
                            "cmd": cmd,
                            "error": format!("'freq' must be a frequency string or number, got {other}")
                        });
                    }
                };
                if cmd == "SET_FREQ" && raw_hz.is_none() && raw_mhz.is_none() && raw_txt.is_none() {
                    self.engine.backend().set_manual_freq_hz(None);
                    let st = self.engine.get_status();
                    let dial = st.dial_freq_hz;
                    self.broadcast_status(Some(st));
                    return json!({"ok": true, "cmd": cmd, "freq_hz": dial, "source": "cleared"});
                }
                let f_hz = if let Some(hz) = raw_hz {
                    hz
                } else if let Some(mhz) = raw_mhz {
                    mhz * 1e6
                } else if let Some(ref txt) = raw_txt {
                    match parse_freq_input_hz(txt) {
                        Ok(hz) => hz,
                        Err(e) => return json!({"ok": false, "cmd": cmd, "error": e}),
                    }
                } else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing freq_hz, freq_mhz, or freq"});
                };
                let (ok, detail, actual_hz) = self.engine.set_dial_freq_hz(f_hz);
                let st = self.engine.get_status();
                self.broadcast_status(Some(st));
                if ok {
                    json!({"ok": true, "cmd": cmd, "freq_hz": actual_hz, "source": detail})
                } else {
                    json!({"ok": false, "cmd": cmd, "error": detail, "freq_hz": actual_hz})
                }
            }
            "QSY_PROPOSE" => {
                let Some(freq_hz) = req_opt_f64!("freq_hz") else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing numeric 'freq_hz'"});
                };
                let fallback_sec = req_opt_u16!("fallback_sec");
                let narrow = req_opt_bool!("narrow");
                let reason = match req.get("reason") {
                    None | Some(JsonValue::Null) => None,
                    Some(JsonValue::String(s)) => Some(s.as_str()),
                    Some(other) => {
                        return json!({
                            "ok": false,
                            "cmd": cmd,
                            "error": format!("'reason' must be a string, got {other}")
                        });
                    }
                };
                let confirmed = req_bool!("confirmed", false);
                match self
                    .engine
                    .propose_qsy_detailed(freq_hz, fallback_sec, narrow, reason, confirmed)
                {
                    Ok(qid) => {
                        self.broadcast_status(None);
                        json!({"ok": true, "cmd": cmd, "qid": qid, "freq_hz": freq_hz})
                    }
                    // `needs_confirm`: resend with `"confirmed": true` after asking the operator.
                    Err(e) => json!({
                        "ok": false,
                        "cmd": cmd,
                        "error": e.message,
                        "needs_confirm": e.needs_confirm,
                    }),
                }
            }
            "QSY_RESPOND" => {
                let Some(accept) = req_opt_bool!("accept") else {
                    return json!({"ok": false, "cmd": cmd, "error": "Missing boolean 'accept'"});
                };
                let qid = req_opt_u16!("qid");
                match self.engine.respond_qsy(accept, qid) {
                    Ok(()) => {
                        self.broadcast_status(None);
                        json!({"ok": true, "cmd": cmd, "accept": accept})
                    }
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e}),
                }
            }
            "QSY_CANCEL" => match self.engine.cancel_qsy() {
                Ok(()) => {
                    self.broadcast_status(None);
                    json!({"ok": true, "cmd": cmd})
                }
                Err(e) => json!({"ok": false, "cmd": cmd, "error": e}),
            },
            "SET_QSY_CONFIG" => {
                let auto_same = req_opt_bool!("auto_accept_same_band");
                let auto_bands = match req.get("auto_bands") {
                    None | Some(JsonValue::Null) => None,
                    Some(JsonValue::Array(arr)) => {
                        let mut out = Vec::with_capacity(arr.len());
                        for item in arr {
                            let Some(s) = item.as_str() else {
                                return json!({
                                    "ok": false,
                                    "cmd": cmd,
                                    "error": format!("'auto_bands' elements must be strings, got {item}")
                                });
                            };
                            out.push(s.to_owned());
                        }
                        Some(out)
                    }
                    Some(other) => {
                        return json!({
                            "ok": false,
                            "cmd": cmd,
                            "error": format!("'auto_bands' must be an array of band strings, got {other}")
                        });
                    }
                };
                match self.engine.set_qsy_config(auto_same, auto_bands) {
                    Ok(cfg) => {
                        self.broadcast_status(None);
                        json!({
                            "ok": true,
                            "cmd": cmd,
                            "auto_accept_same_band": cfg.auto_accept_same_band,
                            "auto_bands": cfg.auto_bands,
                        })
                    }
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e}),
                }
            }
            "ID_NOW" => {
                let text = req.get("text").and_then(JsonValue::as_str).unwrap_or("");
                let cw = req_bool!("cw", false);
                if cw {
                    self.engine.send_cw_id_now(text);
                } else {
                    self.engine.send_station_id(text);
                }
                json!({"ok": true, "cmd": cmd})
            }
            "LIST_AUDIO" => match probe_audio_devices() {
                Ok((inputs, outputs)) => {
                    json!({"ok": true, "cmd": cmd, "inputs": inputs, "outputs": outputs})
                }
                Err(e) => json!({
                    "ok": false,
                    "cmd": cmd,
                    "error": format!("Audio device probe failed: {e}"),
                    "inputs": [],
                    "outputs": [],
                }),
            },
            "LIST_SERIAL" => {
                let ports = list_serial_ports();
                json!({"ok": true, "cmd": cmd, "ports": ports})
            }
            "SET_WATERFALL_FPS" => {
                let fps = req_u64!("fps", 60).clamp(15, 240) as u16;
                let applied = match &self.telemetry {
                    Some(t) => t.set_fps(fps),
                    None => fps,
                };
                json!({"ok": true, "cmd": cmd, "fps": applied})
            }
            "PTT_TEST" => {
                if self.engine.is_unattended() {
                    return json!({"ok": false, "cmd": cmd, "error": "PTT_TEST is disabled in --unattended mode"});
                }
                if self.engine.is_tx_hold() {
                    return json!({"ok": false, "cmd": cmd, "error": "PTT_TEST is blocked while TX Hold is enabled"});
                }
                if self.engine.backend().is_tx_active() {
                    return json!({"ok": false, "cmd": cmd, "error": "Transmitter is already active"});
                }
                let dur_ms = req_u64!("duration_ms", 500).clamp(100, 1000) as u16;
                let ok = self.engine.backend().test_ptt(dur_ms);
                if ok {
                    json!({"ok": true, "cmd": cmd, "duration_ms": dur_ms})
                } else {
                    json!({
                        "ok": false,
                        "cmd": cmd,
                        "duration_ms": dur_ms,
                        "error": "PTT driver did not acknowledge key-up (check CAT/CI-V baud, address, or serial port)"
                    })
                }
            }
            "SET_TX_GAIN" => {
                let Some(gain) = req_opt_f64!("gain") else {
                    return json!({"ok": false, "cmd": cmd, "error": "SET_TX_GAIN requires 'gain'"});
                };
                let applied = self.engine.set_tx_gain(gain);
                self.broadcast_status(None);
                let rounded = (applied * 1000.0).round() / 1000.0;
                json!({"ok": true, "cmd": cmd, "gain": rounded})
            }
            "CALIBRATE_TX" => {
                if self.engine.is_unattended() {
                    return json!({"ok": false, "cmd": cmd, "error": "CALIBRATE_TX is disabled in --unattended mode"});
                }
                let mode = req
                    .get("mode")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("burst_g4")
                    .to_ascii_lowercase();
                if mode == "stop" {
                    *self.cal_owner_id.lock().unwrap() = None;
                    self.engine.stop_calibrate_tx();
                    self.broadcast_status(None);
                    return json!({"ok": true, "cmd": cmd, "mode": "stop"});
                }
                let dur = req_opt_f64!("duration_sec");
                let gain = req_opt_f64!("gain");
                match self.engine.start_calibrate_tx(&mode, dur, gain) {
                    Ok(info) => {
                        *self.cal_owner_id.lock().unwrap() = Some(client_id);
                        let mut obj = info.as_object().cloned().unwrap_or_default();
                        obj.insert("ok".into(), json!(true));
                        obj.insert("cmd".into(), json!(cmd));
                        JsonValue::Object(obj)
                    }
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e}),
                }
            }
            "SET_OHFD_CONFIG" => {
                let enabled = req_opt_bool!("enabled");
                let center_hz = match req_opt_f64!("center_hz") {
                    Some(v) if v.is_finite() && (400.0..=3_200.0).contains(&v) => Some(v as f32),
                    Some(_) => {
                        return json!({"ok": false, "cmd": cmd, "error": "'center_hz' must be finite in 400..=3200"});
                    }
                    None => None,
                };
                let save_captures = req_opt_bool!("save_captures");
                let Some(svc) = self.ohfd.lock().unwrap().clone() else {
                    return json!({"ok": false, "cmd": cmd, "error": "OHFD service is not active on this daemon"});
                };
                svc.set_config(enabled, center_hz, save_captures);
                let snap = svc.status();
                self.engine.set_ohfd_guard_band_hz(
                    crate::ohfd::ohfd_guard_band_hz(snap.enabled, snap.center_hz as f64),
                );
                self.broadcast_status(None);
                json!({
                    "ok": true,
                    "cmd": cmd,
                    "enabled": snap.enabled,
                    "center_hz": snap.center_hz,
                })
            }
            "OHFD_DUMP_CAPTURE" => {
                let Some(svc) = self.ohfd.lock().unwrap().clone() else {
                    return json!({"ok": false, "cmd": cmd, "error": "OHFD service is not active on this daemon"});
                };
                match svc.dump_capture() {
                    Ok(path) => json!({
                        "ok": true,
                        "cmd": cmd,
                        "path": path.display().to_string(),
                    }),
                    Err(e) => json!({"ok": false, "cmd": cmd, "error": e}),
                }
            }
            "OHFD_TX" => {
                // Cheap early refusals; the full gate (`check_ohfd_tx_allowed`) runs once the
                // carrier is known, just before keying.
                if self.engine.is_unattended() {
                    return json!({"ok": false, "cmd": cmd, "error": "OHFD_TX refused in unattended mode"});
                }
                if self.engine.is_tx_held() {
                    return json!({"ok": false, "cmd": cmd, "error": "TX Hold is active"});
                }
                let Some(svc) = self.ohfd.lock().unwrap().clone() else {
                    return json!({"ok": false, "cmd": cmd, "error": "OHFD service is not active on this daemon"});
                };
                if svc.is_tx_running() {
                    return json!({"ok": false, "cmd": cmd, "error": "an OHFD transmission is already active"});
                }
                let Some(tx_fn) = self.ohfd_tx_fn.lock().unwrap().clone() else {
                    return json!({"ok": false, "cmd": cmd, "error": "no OHFD TX backend attached"});
                };
                let tier_s = match req.get("tier") {
                    None | Some(JsonValue::Null) => "OHFD30",
                    Some(JsonValue::String(s)) => s.as_str(),
                    Some(other) => {
                        return json!({"ok": false, "cmd": cmd, "error": format!("'tier' must be a string, got {other}")});
                    }
                };
                let tier = match crate::ohfd::parse_ohfd_tier(tier_s) {
                    Ok(t) => t,
                    Err(e) => return json!({"ok": false, "cmd": cmd, "error": e}),
                };
                // The frame's `callsign` + native `ssid` come from `BASE-SSID` (so `NT7S-7` works);
                // an explicit `ssid` field overrides the parsed one.
                let addr = match req.get("callsign") {
                    None | Some(JsonValue::Null) => self.engine.local_address(),
                    Some(JsonValue::String(s)) if s.trim().is_empty() => self.engine.local_address(),
                    Some(JsonValue::String(s)) => match ohf_l2::CallsignAddress::parse(s) {
                        Ok(a) if !a.broadcast => a,
                        _ => {
                            return json!({"ok": false, "cmd": cmd, "error": format!("invalid callsign {s:?}")});
                        }
                    },
                    Some(other) => {
                        return json!({"ok": false, "cmd": cmd, "error": format!("'callsign' must be a string, got {other}")});
                    }
                };
                let ssid = req_opt_u8!("ssid").unwrap_or(addr.ssid);
                if ssid > 15 {
                    return json!({"ok": false, "cmd": cmd, "error": "'ssid' must be 0..=15"});
                }
                let callsign = addr.callsign;
                let grid = match req.get("grid") {
                    None | Some(JsonValue::Null) => None,
                    Some(JsonValue::String(s)) => {
                        let t = s.trim();
                        (!t.is_empty()).then(|| t.to_owned())
                    }
                    Some(other) => {
                        return json!({"ok": false, "cmd": cmd, "error": format!("'grid' must be a string, got {other}")});
                    }
                };
                let power_dbm = match req.get("power_dbm") {
                    None | Some(JsonValue::Null) => None,
                    Some(JsonValue::Number(n)) => match n.as_i64() {
                        Some(v) if (-30..=60).contains(&v) => Some(v as i8),
                        _ => {
                            return json!({"ok": false, "cmd": cmd, "error": "'power_dbm' must be -30..=60"})
                        }
                    },
                    Some(other) => {
                        return json!({"ok": false, "cmd": cmd, "error": format!("'power_dbm' must be integer, got {other}")})
                    }
                };
                let seq = req_opt_u8!("seq").map(|s| s & 0x07).unwrap_or_else(|| svc.next_tx_seq());
                let schema = req_opt_u8!("schema").unwrap_or(0);
                let payload_val = match req.get("payload") {
                    None | Some(JsonValue::Null) => json!({}),
                    Some(obj @ JsonValue::Object(_)) => obj.clone(),
                    Some(other) => {
                        return json!({"ok": false, "cmd": cmd, "error": format!("'payload' must be an object, got {other}")});
                    }
                };
                let payload = match crate::ohfd::ohfd_payload_from_json(schema, &payload_val) {
                    Ok(p) => p,
                    Err(e) => return json!({"ok": false, "cmd": cmd, "error": e}),
                };
                let max_off = (90.0 - tier.bandwidth_hz()).max(-90.0);
                let offset_hz = match req_opt_f64!("offset_hz") {
                    Some(v) if v.is_finite() && (-90.0..=max_off).contains(&v) => Some(v as f32),
                    Some(_) => {
                        return json!({
                            "ok": false,
                            "cmd": cmd,
                            "error": format!("'offset_hz' must be in -90..={max_off:.1} for {}", tier.mode_name())
                        });
                    }
                    None => None,
                };
                let tx_backoff_db = match req_opt_f64!("tx_backoff_db") {
                    Some(v)
                        if v.is_finite()
                            && (0.0..=ohf_proto::OHFD_MAX_TX_BACKOFF_DB as f64).contains(&v) =>
                    {
                        v
                    }
                    Some(_) => {
                        return json!({
                            "ok": false,
                            "cmd": cmd,
                            "error": format!("'tx_backoff_db' must be in 0..={}", ohf_proto::OHFD_MAX_TX_BACKOFF_DB)
                        });
                    }
                    None => 0.0,
                };
                // §97.119: the frame may only identify as this station (or a registered alias).
                let mut identity = callsign.clone();
                if let ohf_phy::OhfdPayload::ExtendedCall { call_suffix, .. } = &payload {
                    identity.push_str(call_suffix);
                }
                if !self.engine.is_own_base_callsign(&identity) {
                    return json!({
                        "ok": false,
                        "cmd": cmd,
                        "error": format!("OHFD_TX may only identify as this station ({}), not {identity}", self.engine.local_callsign())
                    });
                }
                let frame = ohf_phy::OhfdFrame {
                    callsign,
                    ssid,
                    grid,
                    power_dbm,
                    seq,
                    payload,
                };
                let center_hz = svc.center_hz();
                let (audio, tone0_hz, dur_sec) = match crate::ohfd::OhfdService::build_tx_audio(
                    &frame,
                    tier,
                    center_hz,
                    offset_hz,
                    tx_backoff_db,
                ) {
                    Ok(t) => t,
                    Err(e) => {
                        svc.record_error(e.clone());
                        return json!({"ok": false, "cmd": cmd, "error": e});
                    }
                };
                if let Err(e) = self.engine.check_ohfd_tx_allowed(tone0_hz + 0.5 * tier.bandwidth_hz()) {
                    return json!({"ok": false, "cmd": cmd, "error": e});
                }
                let Some(abort_flag) = svc.try_begin_tx() else {
                    return json!({"ok": false, "cmd": cmd, "error": "an OHFD transmission is already active"});
                };
                let svc_bg = Arc::clone(&svc);
                match thread::Builder::new().name("ohfd-tx".into()).spawn(move || {
                    struct TxSlotGuard(Arc<crate::ohfd::OhfdService>);
                    impl Drop for TxSlotGuard {
                        fn drop(&mut self) {
                            self.0.finish_tx();
                        }
                    }
                    let _guard = TxSlotGuard(Arc::clone(&svc_bg));
                    if tx_fn(&audio, &abort_flag) {
                        svc_bg.record_tx();
                    } else if abort_flag.load(Ordering::SeqCst) {
                        svc_bg.record_error("OHFD TX aborted by operator".to_owned());
                    } else {
                        svc_bg.record_error("OHFD TX skipped (rig busy, held, or no TX backend)".to_owned());
                    }
                }) {
                    Ok(handle) => svc.set_tx_thread(handle),
                    Err(e) => {
                        svc.finish_tx();
                        let msg = format!("failed to spawn OHFD TX thread: {e}");
                        svc.record_error(msg.clone());
                        return json!({"ok": false, "cmd": cmd, "error": msg});
                    }
                }
                self.broadcast_status(None);
                json!({
                    "ok": true,
                    "cmd": cmd,
                    "tier": tier.mode_name(),
                    "tone0_hz": tone0_hz,
                    "duration_sec": dur_sec,
                    "seq": seq,
                    "power_dbm": power_dbm,
                    "tx_backoff_db": tx_backoff_db,
                })
            }
            "OHFD_ABORT" => {
                let Some(svc) = self.ohfd.lock().unwrap().clone() else {
                    return json!({"ok": false, "cmd": cmd, "error": "OHFD service is not active on this daemon"});
                };
                // Request first (atomically verifying an active slot), then stop the backend:
                // the backend re-checks the flag when it claims the transmitter, so an abort
                // landing before keying is never lost.
                if !svc.request_tx_abort() {
                    return json!({"ok": false, "cmd": cmd, "error": "no OHFD transmission is currently active"});
                }
                if let Some(abort_fn) = self.ohfd_abort_fn.lock().unwrap().clone() {
                    abort_fn();
                }
                self.broadcast_status(None);
                json!({"ok": true, "cmd": cmd, "aborted": true})
            }
            "SHUTDOWN" => {
                if let Some(ref cb) = self.on_shutdown {
                    let cb_c = Arc::clone(cb);
                    let _ = thread::spawn(move || cb_c("shutdown command"));
                }
                json!({"ok": true, "cmd": cmd})
            }
            _ => json!({"ok": false, "error": format!("Unknown cmd: {cmd}")}),
        }
    }
}

/// Strict boolean request field: `Ok(None)` if missing or null, `Ok(Some(_))` for `true`/`false` or `0`/`1`,
/// otherwise an error message naming the field.
pub fn parse_opt_bool(req: &JsonValue, key: &str) -> Result<Option<bool>, String> {
    match req.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Bool(b)) => Ok(Some(*b)),
        Some(JsonValue::Number(n)) if n.as_u64() == Some(0) => Ok(Some(false)),
        Some(JsonValue::Number(n)) if n.as_u64() == Some(1) => Ok(Some(true)),
        Some(other) => Err(format!("'{key}' must be a boolean (true/false), got {other}")),
    }
}

/// Strict unsigned integer request field: `Ok(None)` if missing or null, `Ok(Some(_))` for a non-negative JSON
/// integer, otherwise an error message naming the field.
pub fn parse_opt_u64(req: &JsonValue, key: &str) -> Result<Option<u64>, String> {
    match req.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Number(n)) => match n.as_u64() {
            Some(v) => Ok(Some(v)),
            None => Err(format!("'{key}' must be a non-negative integer, got {n}")),
        },
        Some(other) => Err(format!(
            "'{key}' must be a non-negative integer, got {other}"
        )),
    }
}

/// Strict `u16` request field (`0..=65535`).
pub fn parse_opt_u16(req: &JsonValue, key: &str) -> Result<Option<u16>, String> {
    match parse_opt_u64(req, key)? {
        None => Ok(None),
        Some(v) => u16::try_from(v)
            .map(Some)
            .map_err(|_| format!("'{key}' out of range (0..=65535), got {v}")),
    }
}

/// Strict `u8` request field (`0..=255`).
pub fn parse_opt_u8(req: &JsonValue, key: &str) -> Result<Option<u8>, String> {
    match parse_opt_u64(req, key)? {
        None => Ok(None),
        Some(v) => u8::try_from(v)
            .map(Some)
            .map_err(|_| format!("'{key}' out of range (0..=255), got {v}")),
    }
}

/// Strict finite floating-point request field: `Ok(None)` if missing or null, `Ok(Some(_))` for any finite JSON
/// number, otherwise an error message naming the field.
pub fn parse_opt_f64(req: &JsonValue, key: &str) -> Result<Option<f64>, String> {
    match req.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Number(n)) => match n.as_f64() {
            Some(v) if v.is_finite() => Ok(Some(v)),
            _ => Err(format!("'{key}' must be a finite number, got {n}")),
        },
        Some(other) => Err(format!("'{key}' must be a number, got {other}")),
    }
}

/// Longest accepted API command line. Clients send a whole file as one base64 `STREAM_DATA` line, so this must
/// cover a 16 MiB file (`MAX_FILE_SIZE_BYTES`, ~22.4 MB as base64 + JSON); shared with Python `MAX_API_LINE_BYTES`.
pub const MAX_API_LINE_BYTES: usize = 32 * 1024 * 1024;

pub struct L2ApiServer {
    inner: Arc<ApiInner>,
    bound_port: u16,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
    poll_thread: Mutex<Option<JoinHandle<()>>>,
}

impl L2ApiServer {
    pub fn start(
        engine: Arc<OpenHFLinkEngine>,
        host: &str,
        port: u16,
        rx_dir: Option<PathBuf>,
        telemetry: Option<Arc<OhftTelemetryServer>>,
        on_shutdown: Option<ShutdownCb>,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind((host, port))?;
        let bound_port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;

        let file_receiver = rx_dir.and_then(|d| match AutoFileReceiver::new(d) {
            Ok(fr) => Some(Mutex::new(fr)),
            Err(e) => {
                eprintln!("[ohf-modemd] Failed to initialize auto-receive inbox: {e}");
                None
            }
        });
        let inner = Arc::new(ApiInner {
            engine: Arc::clone(&engine),
            telemetry,
            on_shutdown,
            file_receiver,
            running: AtomicBool::new(true),
            next_client_id: AtomicU64::new(1),
            clients: Mutex::new(Vec::new()),
            cal_owner_id: Mutex::new(None),
            status_cache: Mutex::new((None, Instant::now() - Duration::from_secs(10))),
            busy_watch: Mutex::new((None, Instant::now())),
            pskreporter_active: AtomicBool::new(false),
            ohfd: Mutex::new(None),
            ohfd_tx_fn: Mutex::new(None),
            ohfd_abort_fn: Mutex::new(None),
            igate: Mutex::new(None),
            igate_daemon_status: Mutex::new((None, None)),
        });

        // Chain engine callbacks into API broadcasts
        {
            let i_stream = Arc::clone(&inner);
            let i_dgram = Arc::clone(&inner);
            let i_ack = Arc::clone(&inner);
            let i_bcn = Arc::clone(&inner);
            let i_spot = Arc::clone(&inner);
            let i_state = Arc::clone(&inner);
            let i_status = Arc::clone(&inner);
            let i_resume = Arc::clone(&inner);
            let i_abort = Arc::clone(&inner);
            let i_tg = Arc::clone(&inner);
            let i_bul = Arc::clone(&inner);
            let i_qsy = Arc::clone(&inner);

            engine.update_callbacks(|cbs| {
                let prev_stream = cbs.on_stream_data.take();
                cbs.on_stream_data = Some(Arc::new(move |stream_id, offset, data, fin| {
                    i_stream.broadcast(&json!({
                        "event": "STREAM_DATA",
                        "stream_id": stream_id,
                        "offset": offset,
                        "data_b64": B64.encode(&data),
                        "fin": fin,
                    }));
                    if stream_id == FILE_STREAM_ID {
                        if let Some(ref fr_m) = i_stream.file_receiver {
                            let peer = i_stream.engine.peer_callsign();
                            let snr = i_stream.engine.last_rx_snr_db();
                            let (events, _completed) = fr_m.lock().unwrap().feed_chunk(
                                offset as usize,
                                &data,
                                fin,
                                snr.map(|v| v as f32),
                                peer.as_deref(),
                            );
                            i_stream.emit_file_rx_events(events);
                        }
                    }
                    if let Some(ref p) = prev_stream {
                        p(stream_id, offset, data, fin);
                    }
                }));

                let prev_dgram = cbs.on_dgram_rx_meta.take();
                cbs.on_dgram_rx_meta = Some(Arc::new(move |meta| {
                    i_dgram.broadcast(&json!({
                        "event": "DGRAM_RX",
                        "src": meta.src,
                        "dst": meta.dst,
                        "addressed_to_us": meta.addressed_to_us,
                        "broadcast": meta.broadcast,
                        "stream_id": meta.stream_id,
                        "seq": meta.seq,
                        "gear": meta.gear.as_str(),
                        "rv": meta.rv,
                        "harq_combined": meta.harq_combined,
                        "ack_req": meta.ack_req,
                        "snr_db": meta.snr_db,
                        "evm_db": meta.evm_db,
                        "cfo_hz": meta.cfo_hz,
                        "carrier_hz": meta.carrier_hz,
                        "rf_freq_hz": meta.rf_freq_hz,
                        "delay_spread_ms": meta.delay_spread_ms,
                        "coherence": meta.coherence,
                        "ts_utc": meta.ts_utc,
                        "data_b64": B64.encode(&meta.payload),
                    }));
                    if let Some(ref p) = prev_dgram {
                        p(meta);
                    }
                }));

                let prev_ack = cbs.on_dgram_ack.take();
                cbs.on_dgram_ack = Some(Arc::new(move |ack| {
                    // Emit only `ack_seq` (matching Python's api_server.py): `ServerEvent::DgramAck`
                    // maps `#[serde(alias = "ack_seq")] seq`, so including both keys fails serde
                    // deserialization with `duplicate field 'seq'`.
                    i_ack.broadcast(&json!({
                        "event": "DGRAM_ACK",
                        "src": ack.src,
                        "ack_seq": ack.ack_seq,
                        "ok": ack.ok,
                        "snr_db": ack.snr_db,
                        "evm_db": ack.evm_db,
                        "rec_gear": ack.rec_gear,
                    }));
                    if let Some(ref p) = prev_ack {
                        p(ack);
                    }
                }));

                let prev_bcn = cbs.on_beacon_rx.take();
                cbs.on_beacon_rx = Some(Arc::new(move |bcn| {
                    // `bcn.spot` already carries `tx_grid` and `tx_pwr_dbm` (matching Python's
                    // api_server.py). Do NOT also insert `grid`/`pwr_dbm`: `ServerEvent::BeaconRx`
                    // uses `#[serde(alias = "tx_grid")]` / `#[serde(alias = "tx_pwr_dbm")]`, and
                    // serde rejects objects containing both a field name and its alias.
                    let mut obj = bcn.spot.as_object().cloned().unwrap_or_default();
                    obj.insert("event".into(), json!("BEACON_RX"));
                    obj.insert("beacon_seq".into(), json!(bcn.beacon_seq));
                    obj.insert("caps_names".into(), json!(bcn.caps_names));
                    i_bcn.broadcast(&JsonValue::Object(obj));
                    if let Some(ref p) = prev_bcn {
                        p(bcn);
                    }
                }));

                let prev_spot = cbs.on_spot_rx.take();
                cbs.on_spot_rx = Some(Arc::new(move |spot| {
                    let mut obj = spot.as_object().cloned().unwrap_or_default();
                    obj.insert("event".into(), json!("SPOT_RX"));
                    i_spot.broadcast(&JsonValue::Object(obj));
                    if let Some(ref p) = prev_spot {
                        p(spot);
                    }
                }));

                let prev_state = cbs.on_state_change.take();
                cbs.on_state_change = Some(Arc::new(move |state, peer| {
                    i_state.broadcast(&json!({
                        "event": "STATE",
                        "state": state,
                        "peer": peer,
                    }));
                    if state == "CONNECTED" {
                        if let Some(ref fr_m) = i_state.file_receiver {
                            let fr = fr_m.lock().unwrap();
                            if fr.can_resume_from(peer) {
                                let partial = fr.partial_bytes();
                                drop(fr);
                                i_state
                                    .engine
                                    .request_stream_resume(FILE_STREAM_ID, partial as u64);
                            }
                        }
                    }
                    if let Some(ref p) = prev_state {
                        p(state, peer);
                    }
                }));

                let prev_status = cbs.on_status_update.take();
                cbs.on_status_update = Some(Arc::new(move |status| {
                    i_status.broadcast_status(Some(status.clone()));
                    if let Some(ref p) = prev_status {
                        p(status);
                    }
                }));

                let prev_resume = cbs.on_stream_resume_req.take();
                cbs.on_stream_resume_req = Some(Arc::new(move |stream_id, rx_offset| {
                    i_resume.broadcast(&json!({
                        "event": "STREAM_RESUME_REQ",
                        "stream_id": stream_id,
                        "rx_offset": rx_offset,
                    }));
                    if let Some(ref p) = prev_resume {
                        p(stream_id, rx_offset);
                    }
                }));

                let prev_abort = cbs.on_stream_abort.take();
                cbs.on_stream_abort = Some(Arc::new(move |stream_id, side, by| {
                    if stream_id == FILE_STREAM_ID && side == "rx" {
                        if let Some(ref fr_m) = i_abort.file_receiver {
                            let peer = i_abort.engine.peer_callsign();
                            let reason = if by == "peer" {
                                "Aborted by peer"
                            } else {
                                "Aborted by operator"
                            };
                            let ev = fr_m.lock().unwrap().abort(reason, peer.as_deref());
                            if let Some(ev) = ev {
                                i_abort.emit_file_rx_events(vec![ev]);
                            }
                        }
                    }
                    i_abort.broadcast(&json!({
                        "event": "STREAM_ABORT",
                        "stream_id": stream_id,
                        "side": side,
                        "by": by,
                    }));
                    if let Some(ref p) = prev_abort {
                        p(stream_id, side, by);
                    }
                }));

                let prev_tg = cbs.on_talkgroup_rx.take();
                cbs.on_talkgroup_rx = Some(Arc::new(move |ev| {
                    i_tg.broadcast(&json!({
                        "event": "TALKGROUP_RX",
                        "group": ev.group,
                        "orig": ev.orig,
                        "via": ev.via,
                        "hop": ev.hop,
                        "seq": ev.seq,
                        "gear": ev.gear.as_str(),
                        "snr_db": ev.snr_db,
                        "carrier_hz": ev.carrier_hz,
                        "rf_freq_hz": ev.rf_freq_hz,
                        "text": ev.text,
                    }));
                    if let Some(ref p) = prev_tg {
                        p(ev);
                    }
                }));

                let prev_bul = cbs.on_bulletin_rx.take();
                cbs.on_bulletin_rx = Some(Arc::new(move |ev| {
                    i_bul.broadcast(&json!({
                        "event": "BULLETIN_RX",
                        "phase": ev.phase,
                        "bid": ev.bid,
                        "orig": ev.orig,
                        "dst": ev.dst,
                        "title": ev.title,
                        "total_blocks": ev.total_blocks,
                        "received_blocks": ev.received_blocks,
                        "missing_blocks": ev.missing_blocks,
                        "want_header": ev.want_header,
                        "total_bytes": ev.total_bytes,
                        "sha256_hex": ev.sha256_hex,
                        "sha_ok": ev.sha_ok,
                        "data_b64": ev.data_b64,
                        "requester": ev.requester,
                        "snr_db": ev.snr_db,
                        "error": ev.error,
                    }));
                    if let Some(ref p) = prev_bul {
                        p(ev);
                    }
                }));

                let prev_qsy = cbs.on_qsy_event.take();
                cbs.on_qsy_event = Some(Arc::new(move |ev| {
                    i_qsy.broadcast(&json!({
                        "event": "QSY_STATE",
                        "phase": ev.phase,
                        "qid": ev.qid,
                        "peer": ev.peer,
                        "from_hz": ev.from_hz,
                        "to_hz": ev.to_hz,
                        "from_band": ev.from_band,
                        "to_band": ev.to_band,
                        "is_cross_band": ev.is_cross_band,
                        "narrow": ev.narrow,
                        "fallback_sec": ev.fallback_sec,
                        "requires_confirm": ev.requires_confirm,
                        "advisory": ev.advisory,
                        "reason": ev.reason,
                    }));
                    if let Some(ref p) = prev_qsy {
                        p(ev);
                    }
                }));
            });
        }

        let inner_acc = Arc::clone(&inner);
        let accept_thread = thread::Builder::new()
            .name("ohf-api-accept".into())
            .spawn(move || Self::accept_loop(listener, inner_acc))?;

        let inner_poll = Arc::clone(&inner);
        let poll_thread = thread::Builder::new()
            .name("ohf-api-status".into())
            .spawn(move || Self::status_poll_loop(inner_poll))?;

        Ok(Self {
            inner,
            bound_port,
            accept_thread: Mutex::new(Some(accept_thread)),
            poll_thread: Mutex::new(Some(poll_thread)),
        })
    }

    pub fn bound_port(&self) -> u16 {
        self.bound_port
    }

    pub fn set_pskreporter_active(&self, active: bool) {
        self.inner.pskreporter_active.store(active, Ordering::Relaxed);
    }

    pub fn set_ohfd(
        &self,
        svc: Arc<crate::ohfd::OhfdService>,
        tx_fn: OhfdTxFn,
        abort_fn: OhfdAbortFn,
    ) {
        *self.inner.ohfd.lock().unwrap() = Some(svc);
        *self.inner.ohfd_tx_fn.lock().unwrap() = Some(tx_fn);
        *self.inner.ohfd_abort_fn.lock().unwrap() = Some(abort_fn);
    }

    /// Record the daemon's own iGate configuration state: whether APRS-IS upload has a passcode
    /// (`None` when APRS-IS is off) and why a requested sink is paused, for `LINK_STATUS`.
    pub fn set_igate_daemon_status(&self, aprs_passcode_set: Option<bool>, notice: Option<String>) {
        *self.inner.igate_daemon_status.lock().unwrap() = (aprs_passcode_set, notice);
    }

    pub fn set_igate(&self, ig: Arc<ohf_igate::OhfIgate>) {
        *self.inner.igate.lock().unwrap() = Some(ig);
    }

    pub fn broadcast_server_event(&self, evt: &ohf_proto::ServerEvent) {
        if let Ok(v) = serde_json::to_value(evt) {
            self.inner.broadcast(&v);
        }
    }

    fn accept_loop(listener: TcpListener, inner: Arc<ApiInner>) {
        while inner.running.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let cid = inner.next_client_id.fetch_add(1, Ordering::Relaxed);
                    // Push initial LINK_STATUS snapshot on connect
                    let snap = ApiInner::status_to_event(
                        &inner.decorate_status(inner.engine.get_status()),
                    );
                    if let Ok(mut line) = serde_json::to_string(&snap) {
                        line.push('\n');
                        let _ = stream.write_all(line.as_bytes());
                    }
                    if let Ok(writer) = stream.try_clone() {
                        inner
                            .clients
                            .lock()
                            .unwrap()
                            .push(ClientEntry { id: cid, writer });
                    }
                    let inner_c = Arc::clone(&inner);
                    let _ = thread::Builder::new()
                        .name("ohf-api-client".into())
                        .spawn(move || Self::client_loop(stream, cid, inner_c));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
    }

    fn client_loop(mut stream: TcpStream, client_id: u64, inner: Arc<ApiInner>) {
        let mut buf: Vec<u8> = Vec::new();
        // Bytes of `buf` already searched for '\n': only new data is scanned, so a long STREAM_DATA line (a whole
        // file as base64) costs O(n), not O(n^2) rescans per read.
        let mut scanned = 0usize;
        let mut tmp = vec![0u8; 64 * 1024];
        'conn: while inner.running.load(Ordering::Relaxed) {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    while let Some(rel) = buf[scanned..].iter().position(|&b| b == b'\n') {
                        let idx = scanned + rel;
                        let line = String::from_utf8_lossy(&buf[..idx]).trim().to_owned();
                        buf.drain(..=idx);
                        scanned = 0;
                        if line.is_empty() {
                            continue;
                        }
                        let resp = inner.handle_cmd(&line, client_id);
                        if let Ok(mut raw) = serde_json::to_string(&resp) {
                            raw.push('\n');
                            if stream.write_all(raw.as_bytes()).is_err() {
                                break 'conn;
                            }
                        }
                    }
                    scanned = buf.len();
                    if buf.len() > MAX_API_LINE_BYTES {
                        // No newline within the cap: refuse rather than buffer without bound, then hang up
                        // (the stream cannot be resynchronised mid-line).
                        let err = json!({
                            "ok": false,
                            "error": format!("Command line exceeds {MAX_API_LINE_BYTES}-byte limit; closing connection"),
                        });
                        let _ = stream.write_all(format!("{err}\n").as_bytes());
                        break;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }

        let stop_cal = {
            let mut clients = inner.clients.lock().unwrap();
            clients.retain(|c| c.id != client_id);
            let mut cal_owner = inner.cal_owner_id.lock().unwrap();
            if *cal_owner == Some(client_id) || clients.is_empty() {
                if *cal_owner == Some(client_id) {
                    *cal_owner = None;
                }
                true
            } else {
                false
            }
        };
        if stop_cal && inner.engine.is_calibrating_tx() {
            inner.engine.stop_calibrate_tx();
        }
    }

    fn status_poll_loop(inner: Arc<ApiInner>) {
        let mut last_poll = Instant::now() - Duration::from_secs(2);
        let mut last_busy = Instant::now() - Duration::from_secs(1);
        while inner.running.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(250));
            if !inner.running.load(Ordering::Relaxed) {
                break;
            }
            if last_busy.elapsed() >= Duration::from_millis(500) {
                last_busy = Instant::now();
                inner.watch_busy();
            }
            if last_poll.elapsed() < Duration::from_secs(1) {
                continue;
            }
            if inner.clients.lock().unwrap().is_empty() {
                continue;
            }
            last_poll = Instant::now();
            let (st, key) = inner.poll_status_and_key();
            let should_send = {
                let cache = inner.status_cache.lock().unwrap();
                cache.0.as_deref() != Some(key.as_str())
                    || cache.1.elapsed() >= Duration::from_secs(2)
            };
            if should_send {
                inner.broadcast_status(Some(st));
            }
        }
    }

    pub fn stop(&self) {
        self.inner.running.store(false, Ordering::SeqCst);
        self.inner.clients.lock().unwrap().clear();
        if let Some(h) = self.accept_thread.lock().unwrap().take() {
            let _ = h.join();
        }
        if let Some(h) = self.poll_thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}

impl Drop for L2ApiServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_l2::{EngineConfig, SimChannelHub};

    fn make_test_api(unattended: bool) -> (ApiInner, Arc<OpenHFLinkEngine>) {
        let hub = SimChannelHub::new();
        let rig = hub.attach("N0UNIT");
        let mut cfg = EngineConfig::new("N0UNIT");
        cfg.unattended = unattended;
        let engine = Arc::new(OpenHFLinkEngine::new(cfg, rig, None, None).unwrap());
        let api = ApiInner {
            engine: Arc::clone(&engine),
            telemetry: None,
            on_shutdown: None,
            file_receiver: None,
            running: AtomicBool::new(false),
            next_client_id: AtomicU64::new(1),
            clients: Mutex::new(Vec::new()),
            cal_owner_id: Mutex::new(None),
            status_cache: Mutex::new((None, Instant::now())),
            busy_watch: Mutex::new((None, Instant::now())),
            pskreporter_active: AtomicBool::new(false),
            ohfd: Mutex::new(None),
            ohfd_tx_fn: Mutex::new(None),
            ohfd_abort_fn: Mutex::new(None),
            igate: Mutex::new(None),
            igate_daemon_status: Mutex::new((None, None)),
        };
        (api, engine)
    }

    /// Attach an idle OHFD service whose TX backend only counts calls.
    fn attach_counting_ohfd(api: &ApiInner) -> (Arc<std::sync::atomic::AtomicUsize>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "ohfd_api_test_{}_{}",
            std::process::id(),
            api.next_client_id.fetch_add(1000, Ordering::SeqCst)
        ));
        let svc = crate::ohfd::OhfdService::start(
            false,
            2600.0,
            false,
            &dir,
            "N0UNIT".into(),
            String::new(),
            Arc::new(|| None),
            Arc::new(|_ev| {}),
            None,
        )
        .expect("start OHFD service");
        let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sent_c = Arc::clone(&sent);
        *api.ohfd.lock().unwrap() = Some(Arc::new(svc));
        *api.ohfd_tx_fn.lock().unwrap() = Some(Arc::new(move |_audio: &[f64], _abort: &AtomicBool| {
            sent_c.fetch_add(1, Ordering::SeqCst);
            true
        }));
        (sent, dir)
    }

    fn wait_ohfd_tx_idle(api: &ApiInner) {
        let svc = api.ohfd.lock().unwrap().clone().unwrap();
        let t0 = Instant::now();
        while svc.is_tx_running() {
            assert!(t0.elapsed() < Duration::from_secs(10), "OHFD TX thread never finished");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Deep-SNR review: OHFD_TX must only identify as this station (§97.119), must accept the
    /// station's own `BASE-SSID` form, and must not key over an active link session.
    #[test]
    fn ohfd_tx_identifies_only_as_own_station_and_requires_idle_link() {
        let (api, engine) = make_test_api(false);
        engine.set_registered_callsigns(&["N0UNIT-7", "N0ALT"]);
        let (sent, dir) = attach_counting_ohfd(&api);
        let call = |v: JsonValue| api.handle_cmd(&v.to_string(), 1);

        for foreign in ["W1AW", "W1AW-7", "CQ"] {
            let r = call(json!({"cmd": "OHFD_TX", "tier": "OHFD30", "callsign": foreign}));
            assert_eq!(r["ok"], json!(false), "must refuse {foreign}: {r}");
        }
        // ExtendedCall must not smuggle another call in via the suffix.
        let r = call(json!({"cmd": "OHFD_TX", "callsign": "N0UNIT", "schema": 5,
                             "payload": {"kind": "extended_call", "call_suffix": "XYZ"}}));
        assert_eq!(r["ok"], json!(false), "N0UNITXYZ is not this station: {r}");
        assert_eq!(sent.load(Ordering::SeqCst), 0, "nothing may be keyed for a foreign call");

        // Default (engine's own `N0UNIT-7`) and an alias both transmit, with the SSID split off.
        let r = call(json!({"cmd": "OHFD_TX", "tier": "OHFD30"}));
        assert_eq!(r["ok"], json!(true), "own BASE-SSID callsign must be accepted: {r}");
        wait_ohfd_tx_idle(&api);
        let r = call(json!({"cmd": "OHFD_TX", "tier": "OHFD30", "callsign": "n0alt-3"}));
        assert_eq!(r["ok"], json!(true), "registered alias must be accepted: {r}");
        wait_ohfd_tx_idle(&api);
        assert_eq!(sent.load(Ordering::SeqCst), 2);

        // A link session in progress: a 30-110 s beacon must not key over it.
        engine.connect("N0PEER", None, None).expect("connect");
        assert_ne!(engine.link_state(), ohf_l2::LinkState::Idle);
        let r = call(json!({"cmd": "OHFD_TX", "tier": "OHFD30"}));
        assert_eq!(r["ok"], json!(false), "must refuse during a link session: {r}");
        assert!(r["error"].as_str().unwrap_or("").contains("link session"), "{r}");
        assert_eq!(sent.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ohfd_tx_applies_tx_backoff_db_and_rejects_invalid_values() {
        let (api, engine) = make_test_api(false);
        engine.set_registered_callsigns(&["N0UNIT"]);
        let (_sent, dir) = attach_counting_ohfd(&api);
        assert!(
            api.decorate_status(engine.get_status()).ohfd_tx_backoff_supported,
            "a daemon with OHFD must advertise tx_backoff_db support so clients can rely on it"
        );
        let captured_peak = Arc::new(Mutex::new(0.0_f64));
        let cap_c = Arc::clone(&captured_peak);
        *api.ohfd_tx_fn.lock().unwrap() = Some(Arc::new(move |audio: &[f64], _abort: &AtomicBool| {
            let p = audio.iter().fold(0.0_f64, |m, &x| m.max(x.abs()));
            *cap_c.lock().unwrap() = p;
            true
        }));
        let call = |v: JsonValue| api.handle_cmd(&v.to_string(), 1);

        // Invalid tx_backoff_db values must be rejected without transmitting.
        for bad in [json!(-1.0), json!(30.5), json!("10"), json!(true)] {
            let r = call(json!({"cmd": "OHFD_TX", "tier": "OHFD30", "tx_backoff_db": bad}));
            assert_eq!(r["ok"], json!(false), "must reject {bad}: {r}");
        }
        assert_eq!(*captured_peak.lock().unwrap(), 0.0);

        // Valid 12 dB backoff scales audio by 10^(-12/20) ~= 0.2512 and echoes power_dbm + backoff.
        let r = call(json!({
            "cmd": "OHFD_TX",
            "tier": "OHFD30",
            "power_dbm": 37,
            "tx_backoff_db": 12.0
        }));
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(r["power_dbm"], json!(37));
        assert_eq!(r["tx_backoff_db"], json!(12.0));
        wait_ohfd_tx_idle(&api);
        let peak = *captured_peak.lock().unwrap();
        let expected = 10.0_f64.powf(-12.0 / 20.0);
        assert!(
            (peak - expected).abs() < 1e-3,
            "expected peak ~{expected:.4} at 12 dB backoff, got {peak:.4}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ohfd_abort_stops_active_tx_and_rejects_when_idle() {
        let (api, engine) = make_test_api(false);
        engine.set_registered_callsigns(&["N0UNIT"]);
        let (_sent, dir) = attach_counting_ohfd(&api);
        let call = |v: JsonValue| api.handle_cmd(&v.to_string(), 1);

        // Idle abort is rejected cleanly.
        let r = call(json!({"cmd": "OHFD_ABORT"}));
        assert_eq!(r["ok"], json!(false), "idle OHFD_ABORT must fail: {r}");

        // PR #100 review: model a backend that has not keyed yet when the abort arrives. The
        // abort_fn (backend stop) can do nothing then, so the beacon must learn of the abort
        // from the request flag the daemon hands to tx_fn, which it checks when it claims the
        // transmitter (here: after `release`).
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let abort_fn_called = Arc::new(AtomicBool::new(false));
        let started_tx = Arc::clone(&started);
        let release_tx = Arc::clone(&release);
        let abort_fn_c = Arc::clone(&abort_fn_called);
        *api.ohfd_tx_fn.lock().unwrap() = Some(Arc::new(move |_audio: &[f64], abort: &AtomicBool| {
            started_tx.store(true, Ordering::SeqCst);
            let t0 = Instant::now();
            while !release_tx.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(5));
            }
            // "Claim the transmitter": key only if no abort was requested.
            !abort.load(Ordering::SeqCst)
        }));
        *api.ohfd_abort_fn.lock().unwrap() = Some(Arc::new(move || {
            abort_fn_c.store(true, Ordering::SeqCst);
        }));

        let r = call(json!({"cmd": "OHFD_TX", "tier": "OHFD30"}));
        assert_eq!(r["ok"], json!(true), "{r}");
        let t0 = Instant::now();
        while !started.load(Ordering::SeqCst) {
            assert!(t0.elapsed() < Duration::from_secs(5), "tx_fn never started");
            thread::sleep(Duration::from_millis(5));
        }
        let st_active = api.decorate_status(engine.get_status());
        assert!(st_active.ohfd_tx_active, "ohfd_tx_active must be true while transmitting");
        let (_, key_active) = api.poll_status_and_key();

        // Abort mid-transmission
        let r = call(json!({"cmd": "OHFD_ABORT"}));
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(r["aborted"], json!(true));
        assert!(abort_fn_called.load(Ordering::SeqCst), "OHFD_ABORT must stop the backend");
        release.store(true, Ordering::SeqCst);
        wait_ohfd_tx_idle(&api);

        let st_after = api.decorate_status(engine.get_status());
        assert!(!st_after.ohfd_tx_active, "ohfd_tx_active must clear after abort");
        let (_, key_idle) = api.poll_status_and_key();
        assert_ne!(
            key_active, key_idle,
            "the poll loop's change fingerprint must see OHFD TX start/stop (no 2 s lag)"
        );
        assert_eq!(
            st_after.ohfd_last_error.as_deref(),
            Some("OHFD TX aborted by operator")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// PR #87 review: LINK_STATUS must carry the daemon's own APRS-IS passcode state and the
    /// reason a requested sink is paused, so clients never guess from their own environment.
    #[test]
    fn link_status_reports_daemon_igate_passcode_and_pause_reason() {
        let (api, engine) = make_test_api(false);
        let st = api.decorate_status(engine.get_status());
        assert_eq!(st.igate_aprs_passcode_set, None);
        assert_eq!(st.igate_last_error, None);
        *api.igate_daemon_status.lock().unwrap() =
            (Some(false), Some("APRS-IS iGate paused: set OHF_APRS_PASSCODE".into()));
        let st = api.decorate_status(engine.get_status());
        assert_eq!(st.igate_active, Some(false));
        assert_eq!(st.igate_aprs_passcode_set, Some(false));
        assert!(st.igate_last_error.unwrap_or_default().contains("OHF_APRS_PASSCODE"));
    }

    #[test]
    fn parse_opt_bool_accepts_bool_and_01_and_rejects_other() {
        assert_eq!(parse_opt_bool(&json!({}), "enabled"), Ok(None));
        assert_eq!(parse_opt_bool(&json!({"enabled": null}), "enabled"), Ok(None));
        assert_eq!(parse_opt_bool(&json!({"enabled": true}), "enabled"), Ok(Some(true)));
        assert_eq!(parse_opt_bool(&json!({"enabled": false}), "enabled"), Ok(Some(false)));
        assert_eq!(parse_opt_bool(&json!({"enabled": 1}), "enabled"), Ok(Some(true)));
        assert_eq!(parse_opt_bool(&json!({"enabled": 0}), "enabled"), Ok(Some(false)));
        for bad in [json!("false"), json!("true"), json!(2), json!(-1), json!(0.0), json!([]), json!({})] {
            let err = parse_opt_bool(&json!({"enabled": bad}), "enabled").unwrap_err();
            assert!(err.contains("'enabled'"), "{err}");
        }
    }

    #[test]
    fn parse_opt_numeric_helpers_enforce_types_and_ranges() {
        // u64
        assert_eq!(parse_opt_u64(&json!({}), "n"), Ok(None));
        assert_eq!(parse_opt_u64(&json!({"n": null}), "n"), Ok(None));
        assert_eq!(parse_opt_u64(&json!({"n": 0}), "n"), Ok(Some(0)));
        assert_eq!(parse_opt_u64(&json!({"n": 123_456}), "n"), Ok(Some(123_456)));
        for bad in [json!(-1), json!(1.5), json!(1.0), json!("5"), json!(true), json!([]), json!({})] {
            assert!(parse_opt_u64(&json!({"n": bad}), "n").is_err(), "u64 should reject {bad}");
        }

        // u16
        assert_eq!(parse_opt_u16(&json!({"seq": 65535}), "seq"), Ok(Some(65535)));
        let err = parse_opt_u16(&json!({"seq": 65536}), "seq").unwrap_err();
        assert!(err.contains("out of range"), "{err}");

        // u8
        assert_eq!(parse_opt_u8(&json!({"id": 255}), "id"), Ok(Some(255)));
        let err = parse_opt_u8(&json!({"id": 256}), "id").unwrap_err();
        assert!(err.contains("out of range"), "{err}");

        // f64
        assert_eq!(parse_opt_f64(&json!({}), "x"), Ok(None));
        assert_eq!(parse_opt_f64(&json!({"x": null}), "x"), Ok(None));
        assert_eq!(parse_opt_f64(&json!({"x": -3.5}), "x"), Ok(Some(-3.5)));
        assert_eq!(parse_opt_f64(&json!({"x": 42}), "x"), Ok(Some(42.0)));
        for bad in [json!("1.5"), json!(true), json!(false), json!([]), json!({})] {
            assert!(parse_opt_f64(&json!({"x": bad}), "x").is_err(), "f64 should reject {bad}");
        }
    }

    #[test]
    fn handle_cmd_rejects_non_numeric_fields_and_preserves_state() {
        let (api, engine) = make_test_api(false);
        let call = |v: JsonValue| api.handle_cmd(&v.to_string(), 1);

        // Set a valid manual dial frequency first
        let r = call(json!({"cmd": "SET_FREQ", "freq_hz": 14_115_000.0}));
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(engine.get_status().dial_freq_hz, Some(14_115_000.0));

        // Wrong-typed freq_hz / freq_mhz / freq must error and NOT clear dial_freq_hz
        for bad_req in [
            json!({"cmd": "SET_FREQ", "freq_hz": "bad"}),
            json!({"cmd": "SET_FREQ", "freq_hz": true}),
            json!({"cmd": "SET_FREQ", "freq_mhz": "14.115"}),
            json!({"cmd": "SET_FREQ", "freq": []}),
            json!({"cmd": "QSY", "freq_hz": "14115000"}),
        ] {
            let r = call(bad_req.clone());
            assert_eq!(r["ok"], json!(false), "must reject {bad_req}: {r}");
            assert_eq!(
                engine.get_status().dial_freq_hz,
                Some(14_115_000.0),
                "bad SET_FREQ must preserve existing dial freq"
            );
        }

        // Numeric `freq` (matching Python `parse_freq_input_hz(str(raw_txt))`) still works
        let r = call(json!({"cmd": "SET_FREQ", "freq": 7_088_000}));
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(engine.get_status().dial_freq_hz, Some(7_088_000.0));

        // Explicit clear (no freq fields) still clears manual dial frequency
        let r = call(json!({"cmd": "SET_FREQ"}));
        assert_eq!(r["ok"], json!(true), "{r}");
        assert_eq!(r["source"], json!("cleared"), "{r}");

        // Reject wrong types and out-of-range ints across all numeric commands
        let bad_cmds = [
            (json!({"cmd": "CONNECT", "peer": "W1AW", "carrier_hz": "1500"}), "'carrier_hz'"),
            (json!({"cmd": "STREAM_OPEN", "stream_id": "1"}), "'stream_id'"),
            (json!({"cmd": "STREAM_OPEN", "stream_id": 300}), "'stream_id'"),
            (json!({"cmd": "STREAM_OPEN", "resume_offset": -5}), "'resume_offset'"),
            (json!({"cmd": "STREAM_DATA", "data_b64": "QQ==", "stream_id": true}), "'stream_id'"),
            (json!({"cmd": "STREAM_RESUME", "stream_id": 999}), "'stream_id'"),
            (json!({"cmd": "STREAM_RESUME", "rx_offset": "0"}), "'rx_offset'"),
            (json!({"cmd": "DGRAM_TX", "data_b64": "QQ==", "seq": 70_000}), "'seq'"),
            (json!({"cmd": "DGRAM_TX", "data_b64": "QQ==", "rv": 256}), "'rv'"),
            (json!({"cmd": "DGRAM_TX", "data_b64": "QQ==", "backoff_ms": "10"}), "'backoff_ms'"),
            (json!({"cmd": "TX_CANCEL", "seq": "12"}), "'seq'"),
            (json!({"cmd": "SET_BUSY_SETTINGS", "extra_offset_db": "2.0"}), "'extra_offset_db'"),
            (json!({"cmd": "SET_BUSY_SETTINGS", "sensitivity": 123}), "'sensitivity'"),
            (json!({"cmd": "SET_TX_EXPIRE", "tx_expire_sec": "30"}), "'tx_expire_sec'"),
            (json!({"cmd": "GET_HEARD", "max_age_sec": "60"}), "'max_age_sec'"),
            (json!({"cmd": "BEACON_TX", "pwr_dbm": 300}), "'pwr_dbm'"),
            (json!({"cmd": "BEACON_TX", "caps": "1"}), "'caps'"),
            (json!({"cmd": "BEACON_CONFIG", "interval_sec": "300"}), "'interval_sec'"),
            (json!({"cmd": "SET_WATERFALL_FPS", "fps": "60"}), "'fps'"),
            (json!({"cmd": "SET_WATERFALL_FPS", "fps": -10}), "'fps'"),
            (json!({"cmd": "PTT_TEST", "duration_ms": "500"}), "'duration_ms'"),
            (json!({"cmd": "SET_TX_GAIN", "gain": "0.5"}), "'gain'"),
            (json!({"cmd": "CALIBRATE_TX", "mode": "burst_g4", "duration_sec": "5"}), "'duration_sec'"),
            (json!({"cmd": "CALIBRATE_TX", "mode": "burst_g4", "gain": true}), "'gain'"),
        ];
        for (req, expected_field) in bad_cmds {
            let r = call(req.clone());
            assert_eq!(r["ok"], json!(false), "expected error for {req}: {r}");
            assert!(
                r["error"].as_str().unwrap_or("").contains(expected_field),
                "expected {expected_field} in error for {req}: {r}"
            );
        }

        // Valid clamping still works for SET_WATERFALL_FPS and SET_TX_GAIN
        let r = call(json!({"cmd": "SET_WATERFALL_FPS", "fps": 5}));
        assert_eq!((r["ok"].clone(), r["fps"].clone()), (json!(true), json!(15)));
        let r = call(json!({"cmd": "SET_WATERFALL_FPS", "fps": 500}));
        assert_eq!((r["ok"].clone(), r["fps"].clone()), (json!(true), json!(240)));
        let r = call(json!({"cmd": "SET_TX_GAIN", "gain": 0.42}));
        assert_eq!((r["ok"].clone(), r["gain"].clone()), (json!(true), json!(0.42)));
        for (requested, expected) in [(2.0, 2.0), (5.0, 5.0), (8.0, 5.0)] {
            let r = call(json!({"cmd": "SET_TX_GAIN", "gain": requested}));
            assert_eq!((r["ok"].clone(), r["gain"].clone()), (json!(true), json!(expected)));
        }
    }

    #[test]
    fn beacon_rx_and_dgram_ack_broadcasts_deserialize_into_server_event() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpStream;
        use std::time::Duration;

        let hub = SimChannelHub::new();
        let backend = hub.attach("NT7S-1");
        let engine = Arc::new(
            OpenHFLinkEngine::new(
                ohf_l2::EngineConfig::new("NT7S-1"),
                backend,
                None,
                None,
            )
            .unwrap(),
        );
        let srv = L2ApiServer::start(Arc::clone(&engine), "127.0.0.1", 0, None, None, None).unwrap();
        let stream = TcpStream::connect(("127.0.0.1", srv.bound_port())).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        // Consume initial LINK_STATUS pushed on connect.
        let mut init_line = String::new();
        reader.read_line(&mut init_line).unwrap();
        let init_ev: ohf_proto::ServerEvent = serde_json::from_str(init_line.trim()).unwrap();
        assert!(matches!(init_ev, ohf_proto::ServerEvent::LinkStatus(_)));

        // accept_loop writes initial LINK_STATUS before pushing the client into `inner.clients`,
        // so wait for registration before invoking the broadcast callbacks (otherwise fast readers
        // — especially on Windows — can fire the callbacks before the client is in the broadcast list).
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while srv.inner.clients.lock().unwrap().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "client was never registered in L2ApiServer::clients"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        // Fire the exact on_beacon_rx and on_dgram_ack callbacks wired by L2ApiServer::start.
        let (bcn_cb, ack_cb) = {
            let mut b = None;
            let mut a = None;
            engine.update_callbacks(|cbs| {
                b = cbs.on_beacon_rx.clone();
                a = cbs.on_dgram_ack.clone();
            });
            (b.expect("on_beacon_rx"), a.expect("on_dgram_ack"))
        };
        bcn_cb(ohf_l2::BeaconRxInfo {
            spot: json!({
                "src": "NT7S-2",
                "dst": "BEACON",
                "ftype": "BEACON",
                "gear": "G0",
                "mode": "OHF500",
                "carrier_hz": 600.0,
                "snr_db": 23.7,
                "evm_db": -14.1,
                "tx_grid": "CN85kb",
                "tx_pwr_dbm": 40,
                "caps": 64,
            }),
            beacon_seq: 3,
            caps_names: vec!["WIDE".to_owned()],
        });
        ack_cb(ohf_l2::DgramAckInfo {
            src: "NT7S-2".to_owned(),
            ack_seq: 55,
            ok: true,
            snr_db: Some(21.5),
            evm_db: Some(-18.5),
            rec_gear: Some("G4".to_owned()),
        });

        let read_next_event = |reader: &mut BufReader<TcpStream>| -> ohf_proto::ServerEvent {
            for _ in 0..16 {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let ev: ohf_proto::ServerEvent = serde_json::from_str(line.trim())
                    .expect("broadcast line must parse into ServerEvent");
                if !matches!(ev, ohf_proto::ServerEvent::LinkStatus(_)) {
                    return ev;
                }
            }
            panic!("timed out skipping periodic LinkStatus broadcasts");
        };

        let ev_bcn = read_next_event(&mut reader);
        match ev_bcn {
            ohf_proto::ServerEvent::BeaconRx {
                src,
                grid,
                pwr_dbm,
                caps,
                caps_names,
                beacon_seq,
                gear,
                ..
            } => {
                assert_eq!(src, "NT7S-2");
                assert_eq!(grid, "CN85kb");
                assert_eq!(pwr_dbm, Some(40));
                assert_eq!(caps, 64);
                assert_eq!(caps_names, vec!["WIDE"]);
                assert_eq!(beacon_seq, 3);
                assert_eq!(gear, "G0");
            }
            other => panic!("expected BeaconRx, got {other:?}"),
        }

        let ev_ack = read_next_event(&mut reader);
        match ev_ack {
            ohf_proto::ServerEvent::DgramAck { src, seq, rec_gear, .. } => {
                assert_eq!(src, "NT7S-2");
                assert_eq!(seq, 55);
                assert_eq!(rec_gear.as_deref(), Some("G4"));
            }
            other => panic!("expected DgramAck, got {other:?}"),
        }

        srv.stop();
    }

    #[test]
    fn api_set_profile_narrow_only_and_enforce_bandplan() {
        let hub = SimChannelHub::new();
        let backend = hub.attach("NT7S-1");
        let engine = Arc::new(
            OpenHFLinkEngine::new(
                ohf_l2::EngineConfig::new("NT7S-1"),
                backend,
                None,
                None,
            )
            .unwrap(),
        );
        let inner = ApiInner {
            engine: Arc::clone(&engine),
            telemetry: None,
            on_shutdown: None,
            file_receiver: None,
            running: AtomicBool::new(false),
            next_client_id: AtomicU64::new(1),
            clients: Mutex::new(Vec::new()),
            cal_owner_id: Mutex::new(None),
            status_cache: Mutex::new((None, Instant::now())),
            busy_watch: Mutex::new((None, Instant::now())),
            pskreporter_active: AtomicBool::new(false),
            ohfd: Mutex::new(None),
            ohfd_tx_fn: Mutex::new(None),
            ohfd_abort_fn: Mutex::new(None),
            igate: Mutex::new(None),
            igate_daemon_status: Mutex::new((None, None)),
        };
        // Switch by built-in profile_id
        let r1 = inner.handle_cmd(
            r#"{"cmd":"SET_PROFILE","profile_id":"uk-rsgb","enforce_bandplan":true}"#,
            1,
        );
        assert_eq!(r1["ok"], json!(true));
        assert_eq!(r1["profile_id"], json!("uk-rsgb"));
        assert_eq!(r1["enforce_bandplan"], json!(true));
        assert_eq!(inner.engine.active_profile().id, "uk-rsgb");
        assert!(inner.engine.is_enforce_bandplan());

        // Invalid profile_id must return ok=false and preserve uk-rsgb
        let r_bad = inner.handle_cmd(
            r#"{"cmd":"SET_PROFILE","profile_id":"nonexistent-xyz"}"#,
            1,
        );
        assert_eq!(r_bad["ok"], json!(false));
        assert_eq!(inner.engine.active_profile().id, "uk-rsgb");

        // A file path must never be opened: the TOML parse error would echo the file's contents.
        let secret_dir = std::env::temp_dir().join(format!("ohf_api_secret_{}", std::process::id()));
        std::fs::create_dir_all(&secret_dir).unwrap();
        let secret = secret_dir.join("secret.toml");
        std::fs::write(&secret, "TOP-SECRET-LINE do not leak\n").unwrap();
        for arg in [secret.display().to_string(), "secret.toml".to_owned(), "../secret".to_owned()] {
            let req = json!({"cmd": "SET_PROFILE", "profile_id": arg}).to_string();
            let r = inner.handle_cmd(&req, 1);
            assert_eq!(r["ok"], json!(false), "path {arg} must be rejected");
            let err = r["error"].as_str().unwrap_or_default();
            assert!(!err.contains("TOP-SECRET"), "file contents leaked: {err}");
            assert!(err.contains("invalid bandplan profile id"), "unexpected error: {err}");
        }
        let _ = std::fs::remove_dir_all(&secret_dir);
        assert_eq!(inner.engine.active_profile().id, "uk-rsgb");

        // Non-boolean enforce_bandplan must be rejected strictly
        let r_bad_bool = inner.handle_cmd(
            r#"{"cmd":"SET_ENFORCE_BANDPLAN","enabled":"yes"}"#,
            1,
        );
        assert_eq!(r_bad_bool["ok"], json!(false));
        assert!(inner.engine.is_enforce_bandplan());

        // Toggle enforce_bandplan off & narrow_only on/off
        let r_enf = inner.handle_cmd(r#"{"cmd":"SET_ENFORCE_BANDPLAN","enabled":false}"#, 1);
        assert_eq!(r_enf["ok"], json!(true));
        assert!(!inner.engine.is_enforce_bandplan());

        let r_n_on = inner.handle_cmd(r#"{"cmd":"SET_NARROW_ONLY","enabled":true}"#, 1);
        assert_eq!(r_n_on["ok"], json!(true));
        assert!(inner.engine.is_narrow_only());

        let r_n_off = inner.handle_cmd(r#"{"cmd":"SET_NARROW_ONLY","enabled":false}"#, 1);
        assert_eq!(r_n_off["ok"], json!(true));
        assert!(!inner.engine.is_narrow_only());

        // Inline JSON profile works even for custom profiles unknown to the daemon's disk
        let mut custom = ohf_proto::builtin_profile("iaru-r1").unwrap();
        custom.id = "custom-inline".to_owned();
        custom.name = "Custom Inline".to_owned();
        let req_inline = json!({"cmd": "SET_PROFILE", "profile": custom}).to_string();
        let r_in = inner.handle_cmd(&req_inline, 1);
        assert_eq!(r_in["ok"], json!(true));
        assert_eq!(r_in["profile_id"], json!("custom-inline"));
    }

    #[test]
    fn roundtable_and_bulletin_api_commands_enforce_strict_types_and_unattended_guards() {
        let (inner, _eng) = make_test_api(false);
        let (inner_unatt, _eng_u) = make_test_api(true);

        // Join / leave talkgroup
        let r = inner.handle_cmd(r#"{"cmd":"JOIN_TALKGROUP","group":"pnwnet"}"#, 1);
        assert_eq!(r["ok"], json!(true));
        assert_eq!(r["group"], json!("#PNWNET"));
        assert_eq!(r["joined_talkgroups"], json!(["#PNWNET"]));

        let r_bad = inner.handle_cmd(r#"{"cmd":"JOIN_TALKGROUP","group":"bad group!"}"#, 1);
        assert_eq!(r_bad["ok"], json!(false));

        // Strict boolean for SET_RELAY
        let r_bad_bool = inner.handle_cmd(r#"{"cmd":"SET_RELAY","enabled":"yes"}"#, 1);
        assert_eq!(r_bad_bool["ok"], json!(false));
        let r_rel = inner.handle_cmd(r#"{"cmd":"SET_RELAY","enabled":true}"#, 1);
        assert_eq!(r_rel["ok"], json!(true));
        assert_eq!(r_rel["relay_enabled"], json!(true));

        // Unattended refuses SET_RELAY=true and RELAY_LAST
        let r_u = inner_unatt.handle_cmd(r#"{"cmd":"SET_RELAY","enabled":true}"#, 1);
        assert_eq!(r_u["ok"], json!(false));
        let r_u2 = inner_unatt.handle_cmd(r#"{"cmd":"RELAY_LAST"}"#, 1);
        assert_eq!(r_u2["ok"], json!(false));

        // Bulletin send & strict validation
        let b64 = B64.encode(b"Hello PNWNET bulletin test payload");
        let r_bul = inner.handle_cmd(
            &json!({
                "cmd": "BULLETIN_SEND",
                "dst": "#PNWNET",
                "title": "net.txt",
                "data_b64": b64,
                "gear": "G2",
                "compress": true
            })
            .to_string(),
            1,
        );
        assert_eq!(r_bul["ok"], json!(true));
        let bid = r_bul["bid"].as_u64().unwrap() as u16;
        assert!(bid >= 1);

        // Strict blocks array validation for BULLETIN_SEND_FILLS
        let r_bad_blk = inner.handle_cmd(
            &json!({"cmd": "BULLETIN_SEND_FILLS", "bid": bid, "blocks": ["zero"]}).to_string(),
            1,
        );
        assert_eq!(r_bad_blk["ok"], json!(false));
        let r_bad_bid = inner.handle_cmd(
            r##"{"cmd":"BULLETIN_REQ_FILLS","bid":"notnum","orig":"NT7S","dst":"#PNWNET"}"##,
            1,
        );
        assert_eq!(r_bad_bid["ok"], json!(false));

        // Unattended refuses BULLETIN_SEND, BULLETIN_REQ_FILLS, and BULLETIN_SEND_FILLS
        let r_u_send = inner_unatt.handle_cmd(
            &json!({
                "cmd": "BULLETIN_SEND",
                "dst": "#PNWNET",
                "title": "net.txt",
                "data_b64": b64,
                "gear": "G2",
            })
            .to_string(),
            1,
        );
        assert_eq!(r_u_send["ok"], json!(false));
        assert!(r_u_send["error"].as_str().unwrap_or("").contains("--unattended"));
        let r_u_req = inner_unatt.handle_cmd(
            &json!({"cmd": "BULLETIN_REQ_FILLS", "bid": bid, "orig": "NT7S", "dst": "#PNWNET"})
                .to_string(),
            1,
        );
        assert_eq!(r_u_req["ok"], json!(false));
        assert!(r_u_req["error"].as_str().unwrap_or("").contains("--unattended"));
        let r_u_fill = inner_unatt.handle_cmd(
            &json!({"cmd": "BULLETIN_SEND_FILLS", "bid": bid, "blocks": [0]}).to_string(),
            1,
        );
        assert_eq!(r_u_fill["ok"], json!(false));

        // Leave talkgroup
        let r_lv = inner.handle_cmd(r##"{"cmd":"LEAVE_TALKGROUP","group":"#PNWNET"}"##, 1);
        assert_eq!(r_lv["ok"], json!(true));
        assert_eq!(r_lv["removed"], json!(true));
        assert_eq!(r_lv["joined_talkgroups"], json!([]));
    }

    #[test]
    fn coordinated_qsy_api_commands_enforce_strict_types_and_validate_auto_bands() {
        let (inner, _eng) = make_test_api(false);

        // SET_QSY_CONFIG validates types and band names
        let r_ok = inner.handle_cmd(
            r#"{"cmd":"SET_QSY_CONFIG","auto_accept_same_band":false,"auto_bands":["40M","20m","40m"]}"#,
            1,
        );
        assert_eq!(r_ok["ok"], json!(true));
        assert_eq!(r_ok["auto_accept_same_band"], json!(false));
        assert_eq!(r_ok["auto_bands"], json!(["40m", "20m"]));

        let r_bad_band = inner.handle_cmd(
            r#"{"cmd":"SET_QSY_CONFIG","auto_bands":["2m"]}"#,
            1,
        );
        assert_eq!(r_bad_band["ok"], json!(false));
        let r_bad_bool = inner.handle_cmd(
            r#"{"cmd":"SET_QSY_CONFIG","auto_accept_same_band":"yes"}"#,
            1,
        );
        assert_eq!(r_bad_bool["ok"], json!(false));

        // QSY_PROPOSE rejects wrong types and non-connected state
        let r_bad_f = inner.handle_cmd(r#"{"cmd":"QSY_PROPOSE","freq_hz":"14120000"}"#, 1);
        assert_eq!(r_bad_f["ok"], json!(false));
        let r_bad_conf = inner.handle_cmd(
            r#"{"cmd":"QSY_PROPOSE","freq_hz":14120000,"confirmed":"yes"}"#,
            1,
        );
        assert_eq!(r_bad_conf["ok"], json!(false));
        let r_nocat = inner.handle_cmd(r#"{"cmd":"QSY_PROPOSE","freq_hz":14120000}"#, 1);
        assert_eq!(r_nocat["ok"], json!(false));

        // QSY_RESPOND rejects missing/non-bool accept and idle state
        let r_bad_resp = inner.handle_cmd(r#"{"cmd":"QSY_RESPOND","accept":"true"}"#, 1);
        assert_eq!(r_bad_resp["ok"], json!(false));
        let r_idle_resp = inner.handle_cmd(r#"{"cmd":"QSY_RESPOND","accept":true}"#, 1);
        assert_eq!(r_idle_resp["ok"], json!(false));
        let r_idle_cancel = inner.handle_cmd(r#"{"cmd":"QSY_CANCEL"}"#, 1);
        assert_eq!(r_idle_cancel["ok"], json!(false));
    }

    #[test]
    fn set_narrow_slots_updates_status_fingerprint_and_enforces_strict_types() {
        let (inner, eng) = make_test_api(false);
        let fp_initial = ApiInner::status_change_fingerprint(&eng.get_status());
        assert!(eng.get_status().narrow_slots_hz.is_empty());

        // Enable default 4-slot 500 Hz RX live
        let r_on = inner.handle_cmd(r#"{"cmd":"SET_NARROW_SLOTS","enabled":true}"#, 1);
        assert_eq!(r_on["ok"], json!(true));
        assert_eq!(r_on["enabled"], json!(true));
        assert_eq!(r_on["narrow_slots_hz"], json!([600.0, 1150.0, 1700.0, 2250.0]));
        let st_on = eng.get_status();
        assert_eq!(st_on.narrow_slots_hz, DEFAULT_NARROW_SLOTS_HZ.to_vec());
        assert_ne!(
            ApiInner::status_change_fingerprint(&st_on),
            fp_initial,
            "narrow_slots_hz change must change status_change_fingerprint"
        );

        // Custom explicit slots
        let r_custom = inner.handle_cmd(
            r#"{"cmd":"SET_NARROW_SLOTS","slots_hz":[700.0,1500.0]}"#,
            1,
        );
        assert_eq!(r_custom["ok"], json!(true));
        assert_eq!(r_custom["narrow_slots_hz"], json!([700.0, 1500.0]));

        // Strict validation rejects malformed/conflicting requests without altering state
        for bad in [
            r#"{"cmd":"SET_NARROW_SLOTS"}"#,
            r#"{"cmd":"SET_NARROW_SLOTS","enabled":"true"}"#,
            r#"{"cmd":"SET_NARROW_SLOTS","slots_hz":"default"}"#,
            r#"{"cmd":"SET_NARROW_SLOTS","slots_hz":["600"]}"#,
            r#"{"cmd":"SET_NARROW_SLOTS","slots_hz":[100.0]}"#,
            r#"{"cmd":"SET_NARROW_SLOTS","slots_hz":[3200.0]}"#,
            r#"{"cmd":"SET_NARROW_SLOTS","enabled":false,"slots_hz":[600.0]}"#,
            r#"{"cmd":"SET_NARROW_SLOTS","enabled":true,"slots_hz":[]}"#,
        ] {
            let r = inner.handle_cmd(bad, 1);
            assert_eq!(r["ok"], json!(false), "expected failure for {bad}: {r}");
        }
        assert_eq!(eng.get_status().narrow_slots_hz, vec![700.0, 1500.0]);

        // Disable live
        let r_off = inner.handle_cmd(r#"{"cmd":"SET_NARROW_SLOTS","enabled":false}"#, 1);
        assert_eq!(r_off["ok"], json!(true));
        assert_eq!(r_off["enabled"], json!(false));
        assert_eq!(r_off["narrow_slots_hz"], json!([]));
        assert!(eng.get_status().narrow_slots_hz.is_empty());
    }

    #[test]
    fn stream_abort_command_validates_args_and_status_reports_pskreporter_active() {
        let (inner, _eng) = make_test_api(false);

        // STATUS exposes pskreporter_active (default false, flips when set)
        let st_off = inner.handle_cmd(r#"{"cmd":"STATUS"}"#, 1);
        assert_eq!(st_off["ok"], json!(true));
        assert_eq!(st_off["pskreporter_active"], json!(false));

        inner.pskreporter_active.store(true, Ordering::Relaxed);
        let st_on = inner.handle_cmd(r#"{"cmd":"STATUS"}"#, 1);
        assert_eq!(st_on["ok"], json!(true));
        assert_eq!(st_on["pskreporter_active"], json!(true));

        // STREAM_ABORT rejects non-integer stream_id and invalid side
        let r_bad_sid = inner.handle_cmd(r#"{"cmd":"STREAM_ABORT","stream_id":"2"}"#, 1);
        assert_eq!(r_bad_sid["ok"], json!(false));
        let r_bad_side = inner.handle_cmd(r#"{"cmd":"STREAM_ABORT","stream_id":2,"side":"both"}"#, 1);
        assert_eq!(r_bad_side["ok"], json!(false));

        // When IDLE, STREAM_ABORT cleanly succeeds with aborted=false
        let r_idle = inner.handle_cmd(r#"{"cmd":"STREAM_ABORT","stream_id":2,"side":"tx"}"#, 1);
        assert_eq!(r_idle["ok"], json!(true));
        assert_eq!(r_idle["stream_id"], json!(2));
        assert_eq!(r_idle["side"], json!("tx"));
        assert_eq!(r_idle["aborted"], json!(false));
    }
}
