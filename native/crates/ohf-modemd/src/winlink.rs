//! Profile 1 Pat / Winlink B2F VARA-HF-compatible dual-port TCP TNC shim (`:8300` / `:8301`).
//!
//! Direct Rust port of `modem/open_hf_l2/winlink_shim.py` riding on `StreamId::Winlink` (`5`).

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ohf_l2::{CallsignAddress, LinkState, OpenHFLinkEngine};
use ohf_proto::StreamId;

struct WinlinkState {
    bw_mode: u16,
    vara_version_reply: String,
    listen_enabled: bool,
    compression_enabled: bool,
    last_buffer_sent: Option<u64>,
    last_busy: bool,
    last_state: String,
    rx_pending: bool,
    tx_pending: bool,
    rx_pending_since: Option<Instant>,
    rx_burst_cleared_at: Option<Instant>,
    rx_pending_suppressed_until_clear: bool,
    last_snr_sent: Option<f64>,
    last_bps_sent: Option<u32>,
    pending_ping_seqs: HashSet<u16>,
    winlink_session_active: bool,
    /// Serializes TNC-initiated engine transitions (`LISTEN`, `CONNECT`, disconnect teardown) so a
    /// departing control client cannot overwrite a newly-reconnected client's `LISTEN OFF` or abort
    /// its new `CONNECT`. Never acquired inside engine callbacks (lock order: `tnc_action_mu` -> `engine` -> `state`).
    tnc_action_mu: Arc<Mutex<()>>,
    next_client_id: u64,
    ctrl_clients: Vec<(u64, TcpStream)>,
    data_clients: Vec<(u64, TcpStream)>,
}

/// Grace period after `is_burst_active()` clears before the watcher emits a fallback
/// `CANCELPENDING` in case the detector aborted/dropped a capture without delivering a packet
/// to `on_rx_burst_done`. Must exceed worst-case burst decode latency.
const RX_PENDING_ORPHAN_GRACE: Duration = Duration::from_millis(1500);

/// Hard upper bound for an inbound `PENDING` scan hold so a stuck detector can never freeze
/// an external scanner (e.g. BPQ `RIGCONTROL`) indefinitely.
const RX_PENDING_MAX_HOLD: Duration = Duration::from_secs(15);

/// Watcher poll period for `BUSY ON/OFF` and inbound burst `PENDING` detection.
const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Longest accepted VARA control-port command line (shared with Python `MAX_TNC_CTRL_LINE_BYTES`).
pub const MAX_TNC_CTRL_LINE_BYTES: usize = 4096;

/// Default advertised VARA HF version string (must be >= 4.8.8 for VarAC; matches VARA HF 4.9.3).
pub const DEFAULT_TNC_VARA_VERSION: &str = "4.9.3";

/// Format the `VERSION` TNC reply from an optional user override (e.g. `"4.9.3"` or `"VARA HF 4.9.3"`).
///
/// Strips CR/LF and control characters so a malformed config entry cannot inject extra TNC lines.
pub fn format_vara_version_reply(raw: &str) -> String {
    let first_line = raw.split(['\r', '\n']).next().unwrap_or("");
    let clean: String = first_line
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return format!("VERSION VARA HF {DEFAULT_TNC_VARA_VERSION} (open-hf-2800)");
    }
    let body = if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("VERSION ") {
        trimmed[8..].trim()
    } else {
        trimmed
    };
    if body.is_empty() {
        return format!("VERSION VARA HF {DEFAULT_TNC_VARA_VERSION} (open-hf-2800)");
    }
    if body.len() >= 5 && body[..5].eq_ignore_ascii_case("VARA ") {
        format!("VERSION {body}")
    } else {
        format!("VERSION VARA HF {body} (open-hf-2800)")
    }
}

fn is_valid_cqframe_call(s: &str) -> bool {
    let bytes = s.as_bytes();
    if !(2..=15).contains(&bytes.len()) || !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    let mut has_alpha = false;
    let mut has_digit = false;
    for &b in bytes {
        match b {
            b'A'..=b'Z' => has_alpha = true,
            b'0'..=b'9' => has_digit = true,
            b'-' | b'/' => {}
            _ => return false,
        }
    }
    has_alpha && has_digit
}

fn is_valid_vara_bw(bw: u16) -> bool {
    matches!(bw, 500 | 2300 | 2750)
}

/// Parse `CQFRAME <Source> [<BW>]` tokens (VARA HF bandwidths: 500, 2300, 2750).
pub fn parse_cqframe_args(parts: &[&str], default_bw: u16) -> Option<(String, u16)> {
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    let src = parts[1].trim().to_ascii_uppercase();
    if !is_valid_cqframe_call(&src) {
        return None;
    }
    let bw = if let Some(bw_s) = parts.get(2) {
        let parsed = bw_s.trim().parse::<u16>().ok()?;
        if !is_valid_vara_bw(parsed) {
            return None;
        }
        parsed
    } else if is_valid_vara_bw(default_bw) {
        default_bw
    } else {
        500
    };
    Some((src, bw))
}

/// Base callsign for comparing a CQFRAME source with a station: drops a `-SSID`/`-B`/`-N` suffix and
/// any `/` prefix or suffix (`VE3/W1AW/P` -> `W1AW`), keeping the longest part that has a letter and a digit.
pub fn cq_base_call(call: &str) -> String {
    let head = call.trim().split('-').next().unwrap_or("");
    head.split('/')
        .filter(|p| p.bytes().any(|b| b.is_ascii_alphabetic()) && p.bytes().any(|b| b.is_ascii_digit()))
        .max_by_key(|p| p.len())
        .unwrap_or(head)
        .to_ascii_uppercase()
}

/// Parse an over-the-air `StreamId::RawCq` datagram carrying `"CQFRAME <Source> <BW>"`.
pub fn parse_cqframe_payload(payload: &[u8]) -> Option<(String, u16)> {
    let text = std::str::from_utf8(payload).ok()?.trim();
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.len() != 3 || !parts[0].eq_ignore_ascii_case("CQFRAME") {
        return None;
    }
    parse_cqframe_args(&parts, 500)
}

/// Default retry window when binding Winlink TCP ports hits `AddrInUse` (e.g. a restarting daemon
/// releasing `:8300` / `:8301`).
const WINLINK_BIND_RETRY_TIMEOUT: Duration = Duration::from_millis(1500);
const WINLINK_BIND_RETRY_INTERVAL: Duration = Duration::from_millis(100);

fn bind_tcp_with_retry(
    host: &str,
    port: u16,
    retry_timeout: Duration,
    retry_interval: Duration,
) -> std::io::Result<TcpListener> {
    let deadline = Instant::now() + retry_timeout;
    loop {
        match TcpListener::bind((host, port)) {
            Ok(srv) => return Ok(srv),
            Err(e)
                if e.kind() == std::io::ErrorKind::AddrInUse
                    && !retry_timeout.is_zero()
                    && Instant::now() < deadline =>
            {
                let rem = deadline.saturating_duration_since(Instant::now());
                thread::sleep(retry_interval.min(rem));
            }
            Err(e) => return Err(e),
        }
    }
}

pub struct WinlinkTncShim {
    bound_ctrl_port: u16,
    bound_data_port: u16,
    running: Arc<AtomicBool>,
    state: Arc<Mutex<WinlinkState>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl WinlinkTncShim {
    const STREAM_ID: u8 = StreamId::Winlink as u8;

    #[cfg(test)]
    pub fn start(
        engine: Arc<OpenHFLinkEngine>,
        host: &str,
        ctrl_port: u16,
        data_port: u16,
    ) -> std::io::Result<Self> {
        Self::start_with_version(engine, host, ctrl_port, data_port, None)
    }

    pub fn start_with_version(
        engine: Arc<OpenHFLinkEngine>,
        host: &str,
        ctrl_port: u16,
        data_port: u16,
        vara_version: Option<&str>,
    ) -> std::io::Result<Self> {
        Self::start_with_version_and_retry(
            engine,
            host,
            ctrl_port,
            data_port,
            vara_version,
            WINLINK_BIND_RETRY_TIMEOUT,
        )
    }

    pub fn start_with_version_and_retry(
        engine: Arc<OpenHFLinkEngine>,
        host: &str,
        ctrl_port: u16,
        data_port: u16,
        vara_version: Option<&str>,
        retry_timeout: Duration,
    ) -> std::io::Result<Self> {
        let ctrl_srv =
            bind_tcp_with_retry(host, ctrl_port, retry_timeout, WINLINK_BIND_RETRY_INTERVAL)?;
        let bound_ctrl_port = ctrl_srv.local_addr()?.port();
        ctrl_srv.set_nonblocking(true)?;

        let data_srv =
            bind_tcp_with_retry(host, data_port, retry_timeout, WINLINK_BIND_RETRY_INTERVAL)?;
        let bound_data_port = data_srv.local_addr()?.port();
        data_srv.set_nonblocking(true)?;

        // Advertise Winlink capability only once both TCP listeners are bound cleanly.
        engine.add_capability("winlink");

        let running = Arc::new(AtomicBool::new(true));
        let state = Arc::new(Mutex::new(WinlinkState {
            bw_mode: if engine.is_narrow_only() { 500 } else { 2750 },
            vara_version_reply: format_vara_version_reply(vara_version.unwrap_or("")),
            listen_enabled: true,
            compression_enabled: true,
            last_buffer_sent: None,
            last_busy: false,
            last_state: engine.link_state().as_str().to_owned(),
            rx_pending: false,
            tx_pending: false,
            rx_pending_since: None,
            rx_burst_cleared_at: None,
            rx_pending_suppressed_until_clear: false,
            last_snr_sent: None,
            last_bps_sent: None,
            pending_ping_seqs: HashSet::new(),
            winlink_session_active: false,
            tnc_action_mu: Arc::new(Mutex::new(())),
            next_client_id: 1,
            ctrl_clients: Vec::new(),
            data_clients: Vec::new(),
        }));

        // Wire engine callbacks (chaining any existing callbacks)
        {
            let st_stream = Arc::clone(&state);
            let st_state = Arc::clone(&state);
            let eng_state = Arc::clone(&engine);
            let st_status = Arc::clone(&state);
            let eng_status = Arc::clone(&engine);
            let st_ptt = Arc::clone(&state);
            let st_dgram = Arc::clone(&state);
            let eng_dgram = Arc::clone(&engine);
            let st_ack = Arc::clone(&state);
            let st_rx_done = Arc::clone(&state);
            let eng_rx_done = Arc::clone(&engine);

            engine.update_callbacks(|cbs| {
                let prev_stream = cbs.on_stream_data.take();
                cbs.on_stream_data = Some(Arc::new(move |stream_id, offset, data, fin| {
                    if stream_id == Self::STREAM_ID && !data.is_empty() {
                        let mut st = st_stream.lock().unwrap();
                        st.data_clients.retain_mut(|(_, c)| c.write_all(&data).is_ok());
                    }
                    if let Some(ref p) = prev_stream {
                        p(stream_id, offset, data, fin);
                    }
                }));

                let prev_state = cbs.on_state_change.take();
                cbs.on_state_change = Some(Arc::new(move |new_state, peer| {
                    let mut lines = Vec::new();
                    {
                        let mut st = st_state.lock().unwrap();
                        let _prev = std::mem::replace(&mut st.last_state, new_state.to_owned());
                        if new_state == "CONNECTING" {
                            let was_rx_pending = std::mem::take(&mut st.rx_pending);
                            st.tx_pending = true;
                            st.rx_pending_since = None;
                            st.rx_burst_cleared_at = None;
                            if !was_rx_pending {
                                lines.push("PENDING".to_owned());
                            }
                        } else if new_state == "CONNECTED" {
                            st.rx_pending = false;
                            st.tx_pending = false;
                            st.rx_pending_since = None;
                            st.rx_burst_cleared_at = None;
                            if let Some(peer_s) = peer {
                                let local = eng_state.active_called_callsign();
                                let (caller, callee) = if eng_state.connect_originator() == "remote"
                                {
                                    // An inbound call is the TNC client's only if it is listening for one.
                                    if !st.ctrl_clients.is_empty() && st.listen_enabled {
                                        st.winlink_session_active = true;
                                    }
                                    (peer_s.to_owned(), local)
                                } else {
                                    (local, peer_s.to_owned())
                                };
                                st.last_buffer_sent = None;
                                lines.push(format!("CONNECTED {caller} {callee} {}", st.bw_mode));
                                let unacked = eng_state.stream_tx_unacked_bytes(Self::STREAM_ID);
                                st.last_buffer_sent = Some(unacked);
                                lines.push(format!("BUFFER {unacked}"));
                            }
                        } else if new_state == "IDLE" {
                            st.winlink_session_active = false;
                            st.last_buffer_sent = None;
                            let was_rx_pending = std::mem::take(&mut st.rx_pending);
                            let was_tx_pending = std::mem::take(&mut st.tx_pending);
                            st.rx_pending_since = None;
                            st.rx_burst_cleared_at = None;
                            if was_tx_pending || was_rx_pending {
                                lines.push("CANCELPENDING".to_owned());
                            }
                            lines.push("DISCONNECTED".to_owned());
                        }
                    }
                    for line in lines {
                        Self::send_ctrl_line(&st_state, &line);
                    }
                    if let Some(ref p) = prev_state {
                        p(new_state, peer);
                    }
                }));

                let prev_status = cbs.on_status_update.take();
                cbs.on_status_update = Some(Arc::new(move |status| {
                    let mut lines = Vec::new();
                    {
                        let mut st = st_status.lock().unwrap();
                        if status.state == "CONNECTED" {
                            let unacked = eng_status.stream_tx_unacked_bytes(Self::STREAM_ID);
                            if st.last_buffer_sent != Some(unacked) {
                                st.last_buffer_sent = Some(unacked);
                                lines.push(format!("BUFFER {unacked}"));
                            }
                        }
                        if let Some(snr) = status.rx_snr_db {
                            let snr_r = ((snr as f64) * 10.0).round() / 10.0;
                            if st.last_snr_sent != Some(snr_r) {
                                st.last_snr_sent = Some(snr_r);
                                lines.push(format!("SN {snr_r:.1}"));
                            }
                        }
                        if status.state == "CONNECTED" && st.last_bps_sent != Some(status.tx_bps) {
                            st.last_bps_sent = Some(status.tx_bps);
                            lines.push(format!("BITRATE {}", status.tx_bps));
                        }
                    }
                    for line in lines {
                        Self::send_ctrl_line(&st_status, &line);
                    }
                    if let Some(ref p) = prev_status {
                        p(status);
                    }
                }));

                let prev_ptt = cbs.on_ptt_change.take();
                cbs.on_ptt_change = Some(Arc::new(move |on| {
                    Self::send_ctrl_line(&st_ptt, if on { "PTT ON" } else { "PTT OFF" });
                    if let Some(ref p) = prev_ptt {
                        p(on);
                    }
                }));

                let prev_dgram = cbs.on_dgram_rx_meta.take();
                cbs.on_dgram_rx_meta = Some(Arc::new(move |meta| {
                    if meta.stream_id == StreamId::RawCq as u8 {
                        if let Some((cq_src, cq_bw)) = parse_cqframe_payload(&meta.payload) {
                            let local = eng_dgram.local_callsign();
                            // The CQ must name the station that sent it: never show VarAC a CQ from a
                            // callsign that is not on the air (spoofed or misconfigured source).
                            if !meta.src.eq_ignore_ascii_case(&local)
                                && cq_base_call(&cq_src) == cq_base_call(&meta.src)
                            {
                                let snr_r = (meta.snr_db * 10.0).round() / 10.0;
                                let emit = {
                                    let mut st = st_dgram.lock().unwrap();
                                    if st.listen_enabled && st.last_state == "IDLE" {
                                        st.last_snr_sent = Some(snr_r);
                                        true
                                    } else {
                                        false
                                    }
                                };
                                if emit {
                                    Self::send_ctrl_line(&st_dgram, &format!("SN {snr_r:.1}"));
                                    Self::send_ctrl_line(
                                        &st_dgram,
                                        &format!("CQFRAME {cq_src} {cq_bw}"),
                                    );
                                }
                            }
                        }
                    }
                    if let Some(ref p) = prev_dgram {
                        p(meta);
                    }
                }));

                let prev_ack = cbs.on_dgram_ack.take();
                cbs.on_dgram_ack = Some(Arc::new(move |ack| {
                    let hit = st_ack
                        .lock()
                        .unwrap()
                        .pending_ping_seqs
                        .remove(&ack.ack_seq);
                    if hit {
                        let snr = ack.snr_db.unwrap_or(0.0);
                        Self::send_ctrl_line(&st_ack, &format!("PONG {snr:.1}"));
                    }
                    if let Some(ref p) = prev_ack {
                        p(ack);
                    }
                }));

                let prev_rx_done = cbs.on_rx_burst_done.take();
                cbs.on_rx_burst_done = Some(Arc::new(move || {
                    let burst_now = eng_rx_done.is_burst_active();
                    let cancel = {
                        let mut st = st_rx_done.lock().unwrap();
                        if st.rx_pending && st.last_state == "IDLE" && !burst_now {
                            st.rx_pending = false;
                            st.rx_pending_since = None;
                            st.rx_burst_cleared_at = None;
                            true
                        } else {
                            false
                        }
                    };
                    if cancel {
                        Self::send_ctrl_line(&st_rx_done, "CANCELPENDING");
                    }
                    if let Some(ref p) = prev_rx_done {
                        p();
                    }
                }));
            });
        }

        let mut threads = Vec::new();

        // Control accept thread
        {
            let eng = Arc::clone(&engine);
            let run = Arc::clone(&running);
            let st = Arc::clone(&state);
            threads.push(
                thread::Builder::new()
                    .name("ohf-tnc-ctrl".into())
                    .spawn(move || {
                        while run.load(Ordering::Relaxed) {
                            match ctrl_srv.accept() {
                                Ok((stream, _)) => {
                                    let _ = stream.set_nonblocking(false);
                                    let _ = stream
                                        .set_read_timeout(Some(Duration::from_millis(500)));
                                    let client_id = {
                                        let mut g = st.lock().unwrap();
                                        let id = g.next_client_id;
                                        g.next_client_id = g.next_client_id.wrapping_add(1).max(1);
                                        if let Ok(w) = stream.try_clone() {
                                            g.ctrl_clients.push((id, w));
                                        }
                                        id
                                    };
                                    let eng_c = Arc::clone(&eng);
                                    let run_c = Arc::clone(&run);
                                    let st_c = Arc::clone(&st);
                                    let _ = thread::Builder::new()
                                        .name("ohf-tnc-ctrl-c".into())
                                        .spawn(move || {
                                            Self::handle_ctrl_client(
                                                client_id, stream, eng_c, run_c, st_c,
                                            )
                                        });
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                    thread::sleep(Duration::from_millis(50));
                                }
                                Err(_) => break,
                            }
                        }
                    })?,
            );
        }

        // Data accept thread
        {
            let eng = Arc::clone(&engine);
            let run = Arc::clone(&running);
            let st = Arc::clone(&state);
            threads.push(
                thread::Builder::new()
                    .name("ohf-tnc-data".into())
                    .spawn(move || {
                        while run.load(Ordering::Relaxed) {
                            match data_srv.accept() {
                                Ok((stream, _)) => {
                                    let _ = stream.set_nonblocking(false);
                                    let _ = stream
                                        .set_read_timeout(Some(Duration::from_millis(500)));
                                    let client_id = {
                                        let mut g = st.lock().unwrap();
                                        let id = g.next_client_id;
                                        g.next_client_id = g.next_client_id.wrapping_add(1).max(1);
                                        if let Ok(w) = stream.try_clone() {
                                            g.data_clients.push((id, w));
                                        }
                                        id
                                    };
                                    let eng_c = Arc::clone(&eng);
                                    let run_c = Arc::clone(&run);
                                    let st_c = Arc::clone(&st);
                                    let _ = thread::Builder::new()
                                        .name("ohf-tnc-data-c".into())
                                        .spawn(move || {
                                            Self::handle_data_client(
                                                client_id, stream, eng_c, run_c, st_c,
                                            )
                                        });
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                    thread::sleep(Duration::from_millis(50));
                                }
                                Err(_) => break,
                            }
                        }
                    })?,
            );
        }

        // BUSY, inbound PENDING/CANCELPENDING scan-hold, & IAMALIVE keepalive watcher thread
        {
            let eng = Arc::clone(&engine);
            let run = Arc::clone(&running);
            let st = Arc::clone(&state);
            threads.push(
                thread::Builder::new()
                    .name("ohf-tnc-watch".into())
                    .spawn(move || {
                        let mut last_keepalive = Instant::now();
                        while run.load(Ordering::Relaxed) {
                            thread::sleep(WATCH_POLL_INTERVAL);
                            if !run.load(Ordering::Relaxed) {
                                break;
                            }
                            let now = Instant::now();
                            let busy = eng.is_tx_held();
                            let burst = eng.is_burst_active();
                            let tx_on = eng.is_tx_active();
                            let mut lines = Vec::new();
                            {
                                let mut g = st.lock().unwrap();
                                if g.last_busy != busy {
                                    g.last_busy = busy;
                                    lines.push(if busy { "BUSY ON" } else { "BUSY OFF" });
                                }
                                if let Some(pending_line) =
                                    Self::poll_rx_pending_locked(&mut g, burst, tx_on, now)
                                {
                                    lines.push(pending_line);
                                }
                            }
                            for line in lines {
                                Self::send_ctrl_line(&st, line);
                            }
                            if last_keepalive.elapsed() >= Duration::from_secs(60) {
                                last_keepalive = Instant::now();
                                Self::send_ctrl_line(&st, "IAMALIVE");
                            }
                        }
                    })?,
            );
        }

        Ok(Self {
            bound_ctrl_port,
            bound_data_port,
            running,
            state,
            threads: Mutex::new(threads),
        })
    }

    pub fn bound_ctrl_port(&self) -> u16 {
        self.bound_ctrl_port
    }

    pub fn bound_data_port(&self) -> u16 {
        self.bound_data_port
    }

    fn send_ctrl_line(state: &Mutex<WinlinkState>, line: &str) {
        let wire = format!("{line}\r");
        let bytes = wire.as_bytes();
        let mut st = state.lock().unwrap();
        st.ctrl_clients.retain_mut(|(_, c)| c.write_all(bytes).is_ok());
    }

    /// Advance inbound scan-hold `PENDING` / `CANCELPENDING` state on each watcher tick.
    ///
    /// Emits `"PENDING"` as soon as an Open-HF preamble/burst capture becomes active while
    /// `IDLE` and listening so scanning controllers (e.g. BPQ `RIGCONTROL`) pause on frequency
    /// before the payload and callsign finish arriving. Normal release happens via
    /// `on_state_change("CONNECTED", ...)` or `on_rx_burst_done()`; this method also enforces
    /// an orphan grace window and hard max-hold cap so an external scanner can never wedge.
    fn poll_rx_pending_locked(
        st: &mut WinlinkState,
        burst_active: bool,
        tx_active: bool,
        now: Instant,
    ) -> Option<&'static str> {
        if !burst_active {
            st.rx_pending_suppressed_until_clear = false;
        }
        if !st.rx_pending {
            if burst_active
                && !tx_active
                && !st.rx_pending_suppressed_until_clear
                && st.listen_enabled
                && st.last_state == "IDLE"
            {
                st.rx_pending = true;
                st.rx_pending_since = Some(now);
                st.rx_burst_cleared_at = None;
                return Some("PENDING");
            }
            return None;
        }
        if st.last_state != "IDLE" {
            st.rx_pending = false;
            st.rx_pending_since = None;
            st.rx_burst_cleared_at = None;
            return None;
        }
        if !st.listen_enabled {
            st.rx_pending = false;
            st.rx_pending_since = None;
            st.rx_burst_cleared_at = None;
            return Some("CANCELPENDING");
        }
        if burst_active {
            st.rx_burst_cleared_at = None;
            if st
                .rx_pending_since
                .is_some_and(|t| now.saturating_duration_since(t) >= RX_PENDING_MAX_HOLD)
            {
                st.rx_pending = false;
                st.rx_pending_since = None;
                st.rx_pending_suppressed_until_clear = true;
                return Some("CANCELPENDING");
            }
            return None;
        }
        let cleared = *st.rx_burst_cleared_at.get_or_insert(now);
        if now.saturating_duration_since(cleared) >= RX_PENDING_ORPHAN_GRACE {
            st.rx_pending = false;
            st.rx_pending_since = None;
            st.rx_burst_cleared_at = None;
            return Some("CANCELPENDING");
        }
        None
    }

    /// Drop this connection's writer clone from the broadcast list and close the socket (Python's `finally`):
    /// otherwise a disconnected or rejected client stays open until a later broadcast write happens to fail.
    /// Uses the client's immutable `client_id` rather than `peer_addr()`, because on Linux a TCP RST
    /// arriving concurrently (e.g. when the client closes with unread `PENDING\r` in its buffer) makes
    /// `peer_addr()` flip from `Ok(addr)` to `Err(ENOTCONN)` mid-check, which would leave the dead
    /// entry in `ctrl_clients` and skip hangup cleanup.
    /// When the last control client leaves, returns `(abort, restore_listen)`: `abort` if it owned
    /// the current over-the-air session (orphaned link/retries must stop), and `restore_listen` if it
    /// had sent `LISTEN OFF` (which must not outlive the client that set it).
    fn forget_client(
        state: &Arc<Mutex<WinlinkState>>,
        client_id: u64,
        stream: &TcpStream,
        data: bool,
    ) -> (bool, bool) {
        let out = {
            let mut st = state.lock().unwrap();
            let list = if data { &mut st.data_clients } else { &mut st.ctrl_clients };
            list.retain(|(id, _)| *id != client_id);
            if !data && st.ctrl_clients.is_empty() {
                let abort = std::mem::take(&mut st.winlink_session_active);
                let restore_listen = !st.listen_enabled;
                st.listen_enabled = true;
                (abort, restore_listen)
            } else {
                (false, false)
            }
        };
        let _ = stream.shutdown(std::net::Shutdown::Both);
        out
    }

    fn handle_ctrl_client(
        client_id: u64,
        mut stream: TcpStream,
        engine: Arc<OpenHFLinkEngine>,
        running: Arc<AtomicBool>,
        state: Arc<Mutex<WinlinkState>>,
    ) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        'conn: while running.load(Ordering::Relaxed) {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    while let Some(idx) = buf.iter().position(|&b| b == b'\r' || b == b'\n') {
                        let line = String::from_utf8_lossy(&buf[..idx]).trim().to_owned();
                        buf.drain(..=idx);
                        if line.is_empty() {
                            continue;
                        }
                        let (resp, post) = Self::exec_cmd(&line, &engine, &state);
                        if !resp.is_empty() {
                            let wire = format!("{resp}\r");
                            if stream.write_all(wire.as_bytes()).is_err() {
                                break 'conn;
                            }
                        }
                        if let Some(action) = post {
                            action();
                        }
                    }
                    if buf.len() > MAX_TNC_CTRL_LINE_BYTES {
                        // VARA control commands are short: refuse an unterminated flood and hang up.
                        let _ = stream.write_all(b"WRONG\r");
                        break 'conn;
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
        let action_mu = Arc::clone(&state.lock().unwrap().tnc_action_mu);
        let _action_guard = action_mu.lock().unwrap();
        let (abort, restore_listen) = Self::forget_client(&state, client_id, &stream, false);
        if restore_listen {
            engine.set_accept_inbound_connects(true);
        }
        // A DISCONNECT already under way (frame or EOT ID waiting for a clear channel, bounded by
        // DISCONNECT_MAX_HOLD_SEC / the CW TTL) is allowed to finish: aborting it would leave the peer
        // repeating DATA and skip the § 97.119 end-of-communication ID.
        if abort && matches!(engine.link_state(), LinkState::Connecting | LinkState::Connected) {
            engine.abort();
        }
    }

    fn exec_cmd(
        line: &str,
        engine: &Arc<OpenHFLinkEngine>,
        state: &Arc<Mutex<WinlinkState>>,
    ) -> (String, Option<Box<dyn FnOnce() + Send>>) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.is_empty() {
            return (String::new(), None);
        }
        let cmd = parts[0].to_ascii_uppercase();
        match cmd.as_str() {
            "MYCALL" => {
                if parts.len() < 2 {
                    return ("WRONG".into(), None);
                }
                let updated = engine.set_registered_callsigns(&parts[1..]);
                if updated.is_empty() {
                    ("WRONG".into(), None)
                } else {
                    ("OK".into(), None)
                }
            }
            "VERSION" => (state.lock().unwrap().vara_version_reply.clone(), None),
            "REGISTERED" => (format!("REGISTERED {}", engine.local_callsign()), None),
            "LISTEN" => {
                let arg = parts.get(1).copied().unwrap_or("ON").to_ascii_uppercase();
                let en = arg != "OFF";
                let action_mu = Arc::clone(&state.lock().unwrap().tnc_action_mu);
                let _action_guard = action_mu.lock().unwrap();
                let cancel_pending = {
                    let mut g = state.lock().unwrap();
                    g.listen_enabled = en;
                    if !en && g.rx_pending {
                        g.rx_pending = false;
                        g.rx_pending_since = None;
                        g.rx_burst_cleared_at = None;
                        true
                    } else {
                        false
                    }
                };
                engine.set_accept_inbound_connects(en);
                if arg == "CQ" {
                    engine.set_monitor_dgrams(true);
                }
                let post: Option<Box<dyn FnOnce() + Send>> = if cancel_pending {
                    let st_c = Arc::clone(state);
                    Some(Box::new(move || {
                        Self::send_ctrl_line(&st_c, "CANCELPENDING");
                    }))
                } else {
                    None
                };
                ("OK".into(), post)
            }
            "COMPRESSION" => {
                let arg = parts.get(1).copied().unwrap_or("FILES").to_ascii_uppercase();
                let en = arg != "OFF";
                state.lock().unwrap().compression_enabled = en;
                engine.open_stream(Self::STREAM_ID, "winlink-b2f", en, false, 0);
                ("OK".into(), None)
            }
            "SN" => match engine.last_rx_snr_db() {
                Some(snr) => (format!("SN {snr:.1}"), None),
                None => ("OK".into(), None),
            },
            "BITRATE" => (format!("BITRATE {}", engine.current_tx_bps()), None),
            "PING" => {
                let dst = if parts.len() >= 3 {
                    parts[2]
                } else if parts.len() == 2 {
                    parts[1]
                } else {
                    ""
                };
                if dst.is_empty() {
                    return ("WRONG".into(), None);
                }
                match engine.send_datagram(
                    dst,
                    b"PING",
                    None,
                    StreamId::RawCq as u8,
                    None,
                    0,
                    true,
                    None,
                    0.0,
                ) {
                    Ok(seq) => {
                        state.lock().unwrap().pending_ping_seqs.insert(seq);
                        ("OK".into(), None)
                    }
                    Err(_) => ("WRONG".into(), None),
                }
            }
            "CWID" => {
                if parts.len() < 2 {
                    ("OK".into(), None)
                } else {
                    match parts[1].to_ascii_uppercase().as_str() {
                        "ON" | "TRUE" | "1" => {
                            engine.set_cw_id_enabled(true);
                            ("OK".into(), None)
                        }
                        "OFF" | "FALSE" | "0" => {
                            engine.set_cw_id_enabled(false);
                            ("OK".into(), None)
                        }
                        _ => ("WRONG".into(), None),
                    }
                }
            }
            "CQFRAME" => {
                if matches!(engine.link_state(), LinkState::Connecting | LinkState::Connected) {
                    return ("WRONG".into(), None);
                }
                let default_bw = state.lock().unwrap().bw_mode;
                let Some((src, bw)) = parse_cqframe_args(&parts, default_bw) else {
                    return ("WRONG".into(), None);
                };
                // Only this station's own callsign (as set by MYCALL) may be advertised: the frame
                // goes out under our header, so another call would be a CQ nobody can answer.
                if cq_base_call(&src) != cq_base_call(&engine.local_callsign()) {
                    return ("WRONG".into(), None);
                }
                let payload = format!("CQFRAME {src} {bw}");
                match engine.send_datagram(
                    "CQ",
                    payload.as_bytes(),
                    None,
                    StreamId::RawCq as u8,
                    None,
                    0,
                    false,
                    None,
                    0.0,
                ) {
                    Ok(_) => ("OK".into(), None),
                    Err(_) => ("WRONG".into(), None),
                }
            }
            "CHAT" | "PUBLIC" | "WINLINK" | "P2P" | "TUNE" => {
                ("OK".into(), None)
            }
            "BW500" => {
                state.lock().unwrap().bw_mode = 500;
                engine.set_narrow_only(true);
                ("OK".into(), None)
            }
            "BW2300" | "BW2750" => {
                if !engine.set_narrow_only(false) {
                    state.lock().unwrap().bw_mode = 500;
                    return ("WRONG".into(), None);
                }
                state.lock().unwrap().bw_mode = if cmd == "BW2300" { 2300 } else { 2750 };
                ("OK".into(), None)
            }
            "CONNECT" => {
                let dst = if parts.len() >= 3 {
                    parts[2]
                } else if parts.len() == 2 {
                    parts[1]
                } else {
                    ""
                };
                if dst.is_empty() || CallsignAddress::parse(dst).is_err() {
                    return ("WRONG".into(), None);
                }
                if matches!(engine.link_state(), LinkState::Connecting | LinkState::Connected) {
                    // Issue #62: a session (e.g. the GUI operator's) is already up; never take it over.
                    return ("WRONG".into(), None);
                }
                let (comp, action_mu) = {
                    let g = state.lock().unwrap();
                    (g.compression_enabled, Arc::clone(&g.tnc_action_mu))
                };
                engine.open_stream(Self::STREAM_ID, "winlink-b2f", comp, false, 0);
                let eng = Arc::clone(engine);
                let st_c = Arc::clone(state);
                let dst_owned = dst.to_owned();
                (
                    "OK".into(),
                    Some(Box::new(move || {
                        let _action_guard = action_mu.lock().unwrap();
                        // On Err (lost a race with another session) ownership stays as it was.
                        if eng.connect(&dst_owned, None, None).is_ok() {
                            st_c.lock().unwrap().winlink_session_active = true;
                        }
                    })),
                )
            }
            "DISCONNECT" => {
                let eng = Arc::clone(engine);
                ("OK".into(), Some(Box::new(move || eng.disconnect())))
            }
            "ABORT" => {
                let eng = Arc::clone(engine);
                ("OK".into(), Some(Box::new(move || eng.abort())))
            }
            "ID" => {
                let eng = Arc::clone(engine);
                ("OK".into(), Some(Box::new(move || eng.send_station_id(""))))
            }
            "STATUS" => {
                let st = engine.get_status();
                let unacked = engine.stream_tx_unacked_bytes(Self::STREAM_ID);
                let snr_s = match st.rx_snr_db {
                    Some(v) => format!("{v:.1}"),
                    None => "None".to_owned(),
                };
                (
                    format!(
                        "STATUS {} GEAR={} BPS={} SNR={} BUFFER={}",
                        st.state, st.tx_gear, st.tx_bps, snr_s, unacked
                    ),
                    None,
                )
            }
            _ => ("WRONG".into(), None),
        }
    }

    fn handle_data_client(
        client_id: u64,
        mut stream: TcpStream,
        engine: Arc<OpenHFLinkEngine>,
        running: Arc<AtomicBool>,
        state: Arc<Mutex<WinlinkState>>,
    ) {
        let comp = state.lock().unwrap().compression_enabled;
        engine.open_stream(Self::STREAM_ID, "winlink-b2f", comp, false, 0);
        let mut buf = [0u8; 4096];
        while running.load(Ordering::Relaxed) {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let comp = state.lock().unwrap().compression_enabled;
                    let _ = engine.send_stream_data(
                        Self::STREAM_ID,
                        &buf[..n],
                        false,
                        None,
                        Some(comp),
                    );
                    let unacked = engine.stream_tx_unacked_bytes(Self::STREAM_ID);
                    state.lock().unwrap().last_buffer_sent = Some(unacked);
                    Self::send_ctrl_line(&state, &format!("BUFFER {unacked}"));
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
        Self::forget_client(&state, client_id, &stream, true);
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
        {
            let mut st = self.state.lock().unwrap();
            st.ctrl_clients.clear();
            st.data_clients.clear();
        }
        let mut threads = self.threads.lock().unwrap();
        for h in threads.drain(..) {
            let _ = h.join();
        }
    }
}

impl Drop for WinlinkTncShim {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_l2::{EngineConfig, SimChannelHub};

    fn make_winlink_fixture(narrow_only: bool) -> (Arc<OpenHFLinkEngine>, Arc<Mutex<WinlinkState>>) {
        let hub = SimChannelHub::new();
        let rig = hub.attach("NT7S");
        let mut cfg = EngineConfig::new("NT7S");
        cfg.narrow_only = narrow_only;
        let engine = Arc::new(OpenHFLinkEngine::new(cfg, rig, None, None).unwrap());
        let state = Arc::new(Mutex::new(WinlinkState {
            bw_mode: if narrow_only { 500 } else { 2750 },
            vara_version_reply: format_vara_version_reply(""),
            listen_enabled: true,
            compression_enabled: true,
            last_buffer_sent: None,
            last_busy: false,
            last_state: engine.link_state().as_str().to_owned(),
            rx_pending: false,
            tx_pending: false,
            rx_pending_since: None,
            rx_burst_cleared_at: None,
            rx_pending_suppressed_until_clear: false,
            last_snr_sent: None,
            last_bps_sent: None,
            pending_ping_seqs: HashSet::new(),
            winlink_session_active: false,
            tnc_action_mu: Arc::new(Mutex::new(())),
            next_client_id: 1,
            ctrl_clients: Vec::new(),
            data_clients: Vec::new(),
        }));
        (engine, state)
    }

    #[test]
    fn winlink_exec_cmd_parses_all_commands_and_edge_cases() {
        let (eng, st) = make_winlink_fixture(false);

        // Blank / whitespace returns empty response
        assert_eq!(WinlinkTncShim::exec_cmd("   ", &eng, &st).0, "");

        // Identity / version / registered
        assert_eq!(
            WinlinkTncShim::exec_cmd("version", &eng, &st).0,
            "VERSION VARA HF 4.9.3 (open-hf-2800)"
        );
        assert_eq!(
            WinlinkTncShim::exec_cmd("REGISTERED", &eng, &st).0,
            "REGISTERED NT7S"
        );

        // MYCALL valid, multiple, missing, invalid
        assert_eq!(WinlinkTncShim::exec_cmd("MYCALL", &eng, &st).0, "WRONG");
        assert_eq!(WinlinkTncShim::exec_cmd("MYCALL !!!", &eng, &st).0, "WRONG");
        assert_eq!(
            WinlinkTncShim::exec_cmd("MYCALL NT7S-10 NT7S", &eng, &st).0,
            "OK"
        );
        assert_eq!(
            WinlinkTncShim::exec_cmd("REGISTERED", &eng, &st).0,
            "REGISTERED NT7S-10"
        );

        // LISTEN ON / OFF / CQ
        assert_eq!(WinlinkTncShim::exec_cmd("LISTEN OFF", &eng, &st).0, "OK");
        assert!(!st.lock().unwrap().listen_enabled);
        assert_eq!(WinlinkTncShim::exec_cmd("LISTEN CQ", &eng, &st).0, "OK");
        assert!(st.lock().unwrap().listen_enabled);
        assert!(eng.get_status().monitor_dgrams);

        // COMPRESSION OFF / FILES
        assert_eq!(WinlinkTncShim::exec_cmd("COMPRESSION OFF", &eng, &st).0, "OK");
        assert!(!st.lock().unwrap().compression_enabled);
        assert_eq!(WinlinkTncShim::exec_cmd("COMPRESSION FILES", &eng, &st).0, "OK");
        assert!(st.lock().unwrap().compression_enabled);

        // SN / BITRATE / STATUS
        assert_eq!(WinlinkTncShim::exec_cmd("SN", &eng, &st).0, "OK");
        assert!(WinlinkTncShim::exec_cmd("BITRATE", &eng, &st).0.starts_with("BITRATE "));
        let status_line = WinlinkTncShim::exec_cmd("STATUS", &eng, &st).0;
        assert!(status_line.starts_with("STATUS IDLE GEAR="), "{status_line}");
        assert!(status_line.contains("BUFFER=0"), "{status_line}");

        // PING missing / 1-arg / 2-arg
        assert_eq!(WinlinkTncShim::exec_cmd("PING", &eng, &st).0, "WRONG");
        assert_eq!(WinlinkTncShim::exec_cmd("PING W1AW", &eng, &st).0, "OK");
        assert_eq!(WinlinkTncShim::exec_cmd("PING NT7S W1AW-10", &eng, &st).0, "OK");
        assert_eq!(st.lock().unwrap().pending_ping_seqs.len(), 2);

        // Bandwidth switches when unlocked
        assert_eq!(WinlinkTncShim::exec_cmd("BW500", &eng, &st).0, "OK");
        assert_eq!(st.lock().unwrap().bw_mode, 500);
        assert!(eng.is_narrow_only());
        assert_eq!(WinlinkTncShim::exec_cmd("BW2300", &eng, &st).0, "OK");
        assert_eq!(st.lock().unwrap().bw_mode, 2300);
        assert!(!eng.is_narrow_only());
        assert_eq!(WinlinkTncShim::exec_cmd("BW2750", &eng, &st).0, "OK");
        assert_eq!(st.lock().unwrap().bw_mode, 2750);

        // CQFRAME valid & invalid invocations
        assert_eq!(WinlinkTncShim::exec_cmd("CQFRAME", &eng, &st).0, "WRONG");
        assert_eq!(WinlinkTncShim::exec_cmd("CQFRAME !!! 500", &eng, &st).0, "WRONG");
        assert_eq!(WinlinkTncShim::exec_cmd("CQFRAME NT7S 999", &eng, &st).0, "WRONG");
        assert_eq!(WinlinkTncShim::exec_cmd("CQFRAME NT7S 500 EXTRA", &eng, &st).0, "WRONG");
        assert_eq!(WinlinkTncShim::exec_cmd("CQFRAME NT7S 500", &eng, &st).0, "OK");
        assert_eq!(WinlinkTncShim::exec_cmd("CQFRAME NT7S-B 2300", &eng, &st).0, "OK");
        assert_eq!(WinlinkTncShim::exec_cmd("CQFRAME NT7S/7", &eng, &st).0, "OK");
        // Another station's callsign is refused: the CQ would go out under our header in its name.
        assert_eq!(WinlinkTncShim::exec_cmd("CQFRAME W1AW/7", &eng, &st).0, "WRONG");
        assert_eq!(WinlinkTncShim::exec_cmd("CQFRAME K1ABC 500", &eng, &st).0, "WRONG");
        assert_eq!(cq_base_call("NT7S-B"), "NT7S");
        assert_eq!(cq_base_call("VE3/W1AW/P"), "W1AW");
        assert_eq!(cq_base_call("nt7s-10"), "NT7S");

        // No-op compatibility commands and unknown command
        for noop in ["CHAT", "PUBLIC", "CWID", "WINLINK", "P2P", "TUNE"] {
            assert_eq!(WinlinkTncShim::exec_cmd(noop, &eng, &st).0, "OK", "{noop}");
        }
        assert_eq!(WinlinkTncShim::exec_cmd("BOGUSCMD", &eng, &st).0, "WRONG");

        // CONNECT missing / 1-arg / 2-arg + deferred post-actions for DISCONNECT/ABORT/ID
        assert_eq!(WinlinkTncShim::exec_cmd("CONNECT", &eng, &st).0, "WRONG");
        let (resp, post) = WinlinkTncShim::exec_cmd("CONNECT NT7S W1AW-10", &eng, &st);
        assert_eq!(resp, "OK");
        assert!(post.is_some());
        let (resp, post) = WinlinkTncShim::exec_cmd("DISCONNECT", &eng, &st);
        assert_eq!(resp, "OK");
        assert!(post.is_some());
        let (resp, post) = WinlinkTncShim::exec_cmd("ABORT", &eng, &st);
        assert_eq!(resp, "OK");
        assert!(post.is_some());
        let (resp, post) = WinlinkTncShim::exec_cmd("ID", &eng, &st);
        assert_eq!(resp, "OK");
        assert!(post.is_some());
    }

    #[test]
    fn winlink_bw_widen_rejected_when_narrow_locked() {
        let (eng, st) = make_winlink_fixture(true);
        assert_eq!(WinlinkTncShim::exec_cmd("BW2300", &eng, &st).0, "WRONG");
        assert_eq!(WinlinkTncShim::exec_cmd("BW2750", &eng, &st).0, "WRONG");
        assert_eq!(st.lock().unwrap().bw_mode, 500);
        assert!(eng.is_narrow_only());
        assert_eq!(WinlinkTncShim::exec_cmd("BW500", &eng, &st).0, "OK");
    }

    #[test]
    fn rx_pending_state_machine_guards_and_timeouts() {
        let (_eng, st) = make_winlink_fixture(false);
        let t0 = Instant::now();
        let mut g = st.lock().unwrap();

        // Ignored while TX is active or LISTEN is OFF or not IDLE.
        assert_eq!(WinlinkTncShim::poll_rx_pending_locked(&mut g, true, true, t0), None);
        g.listen_enabled = false;
        assert_eq!(WinlinkTncShim::poll_rx_pending_locked(&mut g, true, false, t0), None);
        g.listen_enabled = true;
        g.last_state = "CONNECTED".to_owned();
        assert_eq!(WinlinkTncShim::poll_rx_pending_locked(&mut g, true, false, t0), None);
        g.last_state = "IDLE".to_owned();

        // Preamble lock while IDLE + LISTEN ON emits PENDING once.
        assert_eq!(
            WinlinkTncShim::poll_rx_pending_locked(&mut g, true, false, t0),
            Some("PENDING")
        );
        assert_eq!(
            WinlinkTncShim::poll_rx_pending_locked(&mut g, true, false, t0 + Duration::from_millis(50)),
            None
        );

        // Hard max-hold cancels once and suppresses re-trigger until burst clears.
        assert_eq!(
            WinlinkTncShim::poll_rx_pending_locked(&mut g, true, false, t0 + RX_PENDING_MAX_HOLD),
            Some("CANCELPENDING")
        );
        assert_eq!(
            WinlinkTncShim::poll_rx_pending_locked(
                &mut g,
                true,
                false,
                t0 + RX_PENDING_MAX_HOLD + Duration::from_millis(50)
            ),
            None
        );
        // Clearing burst re-arms for the next burst.
        assert_eq!(
            WinlinkTncShim::poll_rx_pending_locked(
                &mut g,
                false,
                false,
                t0 + RX_PENDING_MAX_HOLD + Duration::from_millis(100)
            ),
            None
        );
        let t1 = t0 + RX_PENDING_MAX_HOLD + Duration::from_millis(200);
        assert_eq!(
            WinlinkTncShim::poll_rx_pending_locked(&mut g, true, false, t1),
            Some("PENDING")
        );

        // Orphan grace window holds PENDING briefly after burst clears (waiting for decode),
        // then emits fallback CANCELPENDING once RX_PENDING_ORPHAN_GRACE elapses.
        let t_clear = t1 + Duration::from_millis(200);
        assert_eq!(WinlinkTncShim::poll_rx_pending_locked(&mut g, false, false, t_clear), None);
        assert_eq!(
            WinlinkTncShim::poll_rx_pending_locked(
                &mut g,
                false,
                false,
                t_clear + Duration::from_millis(500)
            ),
            None
        );
        assert_eq!(
            WinlinkTncShim::poll_rx_pending_locked(
                &mut g,
                false,
                false,
                t_clear + RX_PENDING_ORPHAN_GRACE
            ),
            Some("CANCELPENDING")
        );
    }

    fn read_ctrl_lines_until(
        stream: &mut TcpStream,
        buf: &mut Vec<u8>,
        timeout: Duration,
        mut pred: impl FnMut(&[String]) -> bool,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        let deadline = Instant::now() + timeout;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
        let mut tmp = [0u8; 512];
        while Instant::now() < deadline {
            if pred(&lines) {
                break;
            }
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    while let Some(idx) = buf.iter().position(|&b| b == b'\r' || b == b'\n') {
                        let s = String::from_utf8_lossy(&buf[..idx]).trim().to_owned();
                        buf.drain(..=idx);
                        if !s.is_empty() {
                            lines.push(s);
                        }
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
            }
        }
        lines
    }

    #[test]
    fn inbound_burst_emits_pending_and_cancelpending_or_connected_for_bpq_scanners() {
        let hub = SimChannelHub::new();
        let rig_a = hub.attach("NT7S");
        let rig_b = hub.attach("W7AW-10");
        let eng_a = Arc::new(OpenHFLinkEngine::new(EngineConfig::new("NT7S"), rig_a.clone(), None, None).unwrap());
        let eng_b = Arc::new(OpenHFLinkEngine::new(EngineConfig::new("W7AW-10"), rig_b.clone(), None, None).unwrap());
        eng_a.start();
        eng_b.start();

        let tnc_b = WinlinkTncShim::start(Arc::clone(&eng_b), "127.0.0.1", 0, 0).unwrap();
        let mut ctrl = TcpStream::connect(("127.0.0.1", tnc_b.bound_ctrl_port())).unwrap();
        let mut buf = Vec::new();
        // Synchronize with the control-port accept loop so `ctrl_clients` is registered before
        // toggling BUSY/burst flags (avoids racing `ohf-tnc-watch`'s 25 ms poll against the 50 ms accept sleep).
        ctrl.write_all(b"VERSION\r").unwrap();
        let ver = read_ctrl_lines_until(&mut ctrl, &mut buf, Duration::from_secs(2), |l| {
            l.iter().any(|x| x.starts_with("VERSION "))
        });
        assert!(ver.iter().any(|x| x.starts_with("VERSION ")), "expected VERSION reply, got {ver:?}");

        // 1. Plain channel BUSY (non-protocol SSB/CW/QRM) emits BUSY ON, never PENDING.
        rig_b.set_busy(true);
        let ev1 = read_ctrl_lines_until(&mut ctrl, &mut buf, Duration::from_secs(1), |l| {
            l.iter().any(|x| x == "BUSY ON")
        });
        assert!(ev1.iter().any(|x| x == "BUSY ON"), "expected BUSY ON, got {ev1:?}");
        assert!(!ev1.iter().any(|x| x == "PENDING"), "BUSY alone must not emit PENDING: {ev1:?}");
        rig_b.set_busy(false);
        let _ = read_ctrl_lines_until(&mut ctrl, &mut buf, Duration::from_secs(1), |l| {
            l.iter().any(|x| x == "BUSY OFF")
        });

        // 2. Inbound burst that fails decode (corrupt/unaddressed) -> PENDING then CANCELPENDING (no DISCONNECTED).
        rig_b.set_burst_active(true);
        let ev2 = read_ctrl_lines_until(&mut ctrl, &mut buf, Duration::from_secs(1), |l| {
            l.iter().any(|x| x == "PENDING")
        });
        assert!(ev2.iter().any(|x| x == "PENDING"), "expected inbound PENDING, got {ev2:?}");

        rig_b.set_burst_active(false);
        let noise_pkt = ohf_l2::RxBurstPacket::from_baseband(
            vec![num_complex::Complex64::new(0.0, 0.0); 1920],
            1500.0,
            ohf_phy::DecodeMode::Wide,
        );
        rig_b.inject_rx(noise_pkt);
        let ev3 = read_ctrl_lines_until(&mut ctrl, &mut buf, Duration::from_secs(2), |l| {
            l.iter().any(|x| x == "CANCELPENDING")
        });
        assert!(
            ev3.iter().any(|x| x == "CANCELPENDING"),
            "expected CANCELPENDING after undecodable inbound burst, got {ev3:?}"
        );
        assert!(
            !ev3.iter().any(|x| x == "DISCONNECTED"),
            "failed inbound burst must not emit DISCONNECTED: {ev3:?}"
        );

        // 3. LISTEN OFF while PENDING immediately emits OK + CANCELPENDING.
        rig_b.set_burst_active(true);
        let ev4 = read_ctrl_lines_until(&mut ctrl, &mut buf, Duration::from_millis(500), |l| {
            l.iter().any(|x| x == "PENDING")
        });
        assert!(ev4.iter().any(|x| x == "PENDING"), "expected PENDING before LISTEN OFF: {ev4:?}");
        ctrl.write_all(b"LISTEN OFF\r").unwrap();
        let ev5 = read_ctrl_lines_until(&mut ctrl, &mut buf, Duration::from_millis(500), |l| {
            l.iter().any(|x| x == "CANCELPENDING")
        });
        assert!(ev5.iter().any(|x| x == "OK"), "expected OK for LISTEN OFF: {ev5:?}");
        assert!(ev5.iter().any(|x| x == "CANCELPENDING"), "expected CANCELPENDING on LISTEN OFF: {ev5:?}");
        rig_b.set_burst_active(false);
        ctrl.write_all(b"LISTEN ON\r").unwrap();
        let _ = read_ctrl_lines_until(&mut ctrl, &mut buf, Duration::from_millis(400), |l| {
            l.iter().any(|x| x == "OK")
        });

        // 4. Inbound preamble lock followed by a real CONNECT for us -> PENDING then CONNECTED (NO CANCELPENDING!).
        rig_b.set_burst_active(true);
        let ev6 = read_ctrl_lines_until(&mut ctrl, &mut buf, Duration::from_millis(500), |l| {
            l.iter().any(|x| x == "PENDING")
        });
        assert!(ev6.iter().any(|x| x == "PENDING"), "expected inbound PENDING before CONNECT: {ev6:?}");
        rig_b.set_burst_active(false);
        eng_a.connect("W7AW-10", None, None).unwrap();
        let ev7 = read_ctrl_lines_until(&mut ctrl, &mut buf, Duration::from_secs(5), |l| {
            l.iter().any(|x| x.starts_with("CONNECTED "))
        });
        assert!(
            ev7.iter().any(|x| x == "CONNECTED NT7S W7AW-10 2750"),
            "expected CONNECTED NT7S W7AW-10 2750, got {ev7:?}"
        );
        assert!(
            !ev7.iter().any(|x| x == "CANCELPENDING"),
            "successful inbound CONNECT must not emit CANCELPENDING: {ev7:?}"
        );

        drop(ctrl);
        tnc_b.stop();
        eng_a.stop();
        eng_b.stop();
    }

    #[test]
    fn winlink_ctrl_hangup_aborts_session_and_cwid_command_wires_engine_issue_62() {
        // 1. CWID ON / OFF / invalid arguments wire directly to engine CW ID state.
        let (eng_u, st_u) = make_winlink_fixture(false);
        assert!(eng_u.get_status().cw_id_enabled);
        assert_eq!(WinlinkTncShim::exec_cmd("CWID OFF", &eng_u, &st_u).0, "OK");
        assert!(!eng_u.get_status().cw_id_enabled);
        assert_eq!(WinlinkTncShim::exec_cmd("CWID ON", &eng_u, &st_u).0, "OK");
        assert!(eng_u.get_status().cw_id_enabled);
        assert_eq!(WinlinkTncShim::exec_cmd("CWID", &eng_u, &st_u).0, "OK");
        assert_eq!(WinlinkTncShim::exec_cmd("CWID MAYBE", &eng_u, &st_u).0, "WRONG");

        // 2. Closing the last control TCP socket during a Winlink-owned session aborts immediately.
        let hub = SimChannelHub::new();
        let rig = hub.attach("KG9NI-1");
        let mut cfg = EngineConfig::new("KG9NI-1");
        cfg.cw_id_enabled = false;
        cfg.ack_timeout_sec = 5.0;
        let eng = Arc::new(OpenHFLinkEngine::new(cfg, rig, None, None).unwrap());
        let tnc = WinlinkTncShim::start(Arc::clone(&eng), "127.0.0.1", 0, 0).unwrap();

        let mut ctrl = TcpStream::connect(("127.0.0.1", tnc.bound_ctrl_port())).unwrap();
        ctrl.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        ctrl.write_all(b"CONNECT KG9NI-1 K5DAT-7\r").unwrap();
        let mut buf = Vec::new();
        let lines = read_ctrl_lines_until(&mut ctrl, &mut buf, Duration::from_millis(500), |l| {
            l.iter().any(|x| x == "OK")
        });
        assert!(lines.iter().any(|x| x == "OK"));
        // `OK` is written before the deferred `engine.connect()` runs on the control thread.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && eng.link_state() == LinkState::Idle {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(eng.link_state(), LinkState::Connecting);

        // Host hangs up TCP control socket without sending ABORT/DISCONNECT -> engine must abort!
        drop(ctrl);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && eng.link_state() != LinkState::Idle {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            eng.link_state(),
            LinkState::Idle,
            "dropping the last Winlink control socket must abort an orphaned session"
        );

        // 3. A transient control client querying STATUS on a non-Winlink session must NOT abort it.
        eng.connect("W7AW", None, None).unwrap();
        assert_eq!(eng.link_state(), LinkState::Connecting);
        {
            let mut probe = TcpStream::connect(("127.0.0.1", tnc.bound_ctrl_port())).unwrap();
            probe.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            probe.write_all(b"STATUS\r").unwrap();
            let mut pbuf = Vec::new();
            let plines = read_ctrl_lines_until(&mut probe, &mut pbuf, Duration::from_millis(500), |l| {
                l.iter().any(|x| x.starts_with("STATUS "))
            });
            assert!(plines.iter().any(|x| x.starts_with("STATUS ")));
        }
        thread::sleep(Duration::from_millis(120));
        assert_eq!(
            eng.link_state(),
            LinkState::Connecting,
            "closing a read-only control probe must not abort a native non-Winlink session"
        );

        // 4. Data a TNC client writes into a session it did not set up does not make that session
        //    its own: hanging up afterwards must not abort the operator's session.
        {
            let mut c2 = TcpStream::connect(("127.0.0.1", tnc.bound_ctrl_port())).unwrap();
            c2.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            c2.write_all(b"STATUS\r").unwrap();
            let mut b2 = Vec::new();
            read_ctrl_lines_until(&mut c2, &mut b2, Duration::from_millis(500), |l| {
                l.iter().any(|x| x.starts_with("STATUS "))
            });
            let mut d = TcpStream::connect(("127.0.0.1", tnc.bound_data_port())).unwrap();
            d.write_all(b"hello").unwrap();
            thread::sleep(Duration::from_millis(150));
        }
        thread::sleep(Duration::from_millis(150));
        assert_eq!(
            eng.link_state(),
            LinkState::Connecting,
            "a TNC client that only wrote data into a GUI session must not abort it on hangup"
        );
        eng.abort();

        // 5. LISTEN OFF must not outlive the client that sent it (it also pauses beacons, SACKs, relays).
        {
            let mut c3 = TcpStream::connect(("127.0.0.1", tnc.bound_ctrl_port())).unwrap();
            c3.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            c3.write_all(b"LISTEN OFF\r").unwrap();
            let mut b3 = Vec::new();
            read_ctrl_lines_until(&mut c3, &mut b3, Duration::from_millis(500), |l| {
                l.iter().any(|x| x == "OK")
            });
            assert!(!eng.get_status().accept_inbound_connects, "LISTEN OFF reaches the engine and status");
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !eng.get_status().accept_inbound_connects {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            eng.get_status().accept_inbound_connects,
            "LISTEN OFF must be cleared when the last TNC control client disconnects"
        );

        // 6. Malformed CONNECT returns WRONG and does not leak Winlink session ownership on hangup.
        eng.connect("W7AW", None, None).unwrap();
        assert_eq!(eng.link_state(), LinkState::Connecting);
        {
            let mut c4 = TcpStream::connect(("127.0.0.1", tnc.bound_ctrl_port())).unwrap();
            c4.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            c4.write_all(b"CONNECT KG9NI-1 BAD!!CALL\r").unwrap();
            let mut b4 = Vec::new();
            let lines = read_ctrl_lines_until(&mut c4, &mut b4, Duration::from_millis(500), |l| {
                l.iter().any(|x| x == "WRONG")
            });
            assert!(lines.iter().any(|x| x == "WRONG"));
        }
        thread::sleep(Duration::from_millis(120));
        assert_eq!(
            eng.link_state(),
            LinkState::Connecting,
            "invalid CONNECT must not claim ownership or abort an operator session on hangup"
        );

        // 6b. A valid CONNECT while the operator's session is up is refused: no silent takeover
        //     (the old peer would repeat DATA with no DISCONNECT) and no ownership on hangup.
        {
            let mut c6 = TcpStream::connect(("127.0.0.1", tnc.bound_ctrl_port())).unwrap();
            c6.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            c6.write_all(b"CONNECT KG9NI-1 K5DAT-7\r").unwrap();
            let mut b6 = Vec::new();
            let lines = read_ctrl_lines_until(&mut c6, &mut b6, Duration::from_millis(500), |l| {
                l.iter().any(|x| x == "WRONG" || x == "OK")
            });
            assert!(lines.iter().any(|x| x == "WRONG"), "CONNECT during a live session must be refused, got {lines:?}");
        }
        thread::sleep(Duration::from_millis(150));
        assert_eq!(eng.link_state(), LinkState::Connecting);
        assert_eq!(eng.get_status().peer.as_deref(), Some("W7AW"), "the operator's session must be untouched");
        assert!(
            matches!(eng.connect("K5DAT-7", None, None), Err(ohf_l2::EngineError::Busy(_))),
            "engine connect() must refuse while a session is up"
        );
        eng.abort();

        // 8. Host sends DISCONNECT then hangs up while the DISCONNECT is still waiting to go out: teardown
        //    must finish (peer told, EOT ID sent) instead of being aborted.
        {
            let mut c7 = TcpStream::connect(("127.0.0.1", tnc.bound_ctrl_port())).unwrap();
            c7.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            c7.write_all(b"CONNECT KG9NI-1 K5DAT-7\r").unwrap();
            let mut b7 = Vec::new();
            read_ctrl_lines_until(&mut c7, &mut b7, Duration::from_millis(500), |l| l.iter().any(|x| x == "OK"));
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && eng.link_state() == LinkState::Idle {
                thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(eng.link_state(), LinkState::Connecting);
            eng.set_tx_hold(true);
            c7.write_all(b"DISCONNECT\r").unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && eng.link_state() != LinkState::Disconnecting {
                thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(eng.link_state(), LinkState::Disconnecting);
        }
        thread::sleep(Duration::from_millis(200));
        assert_eq!(
            eng.link_state(),
            LinkState::Disconnecting,
            "hanging up during DISCONNECTING must let the queued DISCONNECT go out, not ABORT it"
        );
        // Run the engine so the held DISCONNECT is actually transmitted once TX Hold is released.
        let tx_before = eng.get_status().frames_tx;
        eng.start();
        eng.set_tx_hold(false);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && eng.link_state() != LinkState::Idle {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert!(eng.get_status().frames_tx > tx_before, "the held DISCONNECT must actually be sent");
        eng.stop();

        // 7. Outbound CONNECT timeout with CW ID enabled transitions CONNECTING -> DISCONNECTING -> IDLE
        //    and must still emit CANCELPENDING followed by DISCONNECTED.
        let hub_to = SimChannelHub::new();
        let rig_to = hub_to.attach("KG9NI-2");
        let mut cfg_to = EngineConfig::new("KG9NI-2");
        cfg_to.cw_id_enabled = true;
        cfg_to.ack_timeout_sec = 0.05;
        cfg_to.max_harq_attempts = 1;
        cfg_to.max_link_timeouts = 1;
        let eng_to = Arc::new(OpenHFLinkEngine::new(cfg_to, rig_to, None, None).unwrap());
        let tnc_to = WinlinkTncShim::start(Arc::clone(&eng_to), "127.0.0.1", 0, 0).unwrap();
        eng_to.start();
        let mut c5 = TcpStream::connect(("127.0.0.1", tnc_to.bound_ctrl_port())).unwrap();
        c5.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        c5.write_all(b"CONNECT KG9NI-2 K5DAT-7\r").unwrap();
        let mut b5 = Vec::new();
        let ev5 = read_ctrl_lines_until(&mut c5, &mut b5, Duration::from_secs(6), |l| {
            l.iter().any(|x| x == "DISCONNECTED")
        });
        assert!(ev5.iter().any(|x| x == "PENDING"), "expected PENDING, got {ev5:?}");
        assert!(
            ev5.iter().any(|x| x == "CANCELPENDING"),
            "CONNECT timeout through DISCONNECTING (EOT CW ID) must still emit CANCELPENDING, got {ev5:?}"
        );
        assert!(ev5.iter().any(|x| x == "DISCONNECTED"), "expected DISCONNECTED, got {ev5:?}");
        drop(c5);
        tnc_to.stop();
        eng_to.stop();

        tnc.stop();
        eng.abort();
    }

    #[test]
    fn vara_version_override_and_cqframe_tx_rx_over_air_issue_67() {
        // 1. Version formatter defaults to 4.9.3 (>= VarAC 4.8.8) and sanitizes overrides.
        assert_eq!(
            format_vara_version_reply(""),
            "VERSION VARA HF 4.9.3 (open-hf-2800)"
        );
        assert_eq!(
            format_vara_version_reply("5.0.1"),
            "VERSION VARA HF 5.0.1 (open-hf-2800)"
        );
        assert_eq!(
            format_vara_version_reply("VARA HF 5.0.1"),
            "VERSION VARA HF 5.0.1"
        );
        assert_eq!(
            format_vara_version_reply("VERSION VARA HF 5.0.1"),
            "VERSION VARA HF 5.0.1"
        );
        assert_eq!(
            format_vara_version_reply("4.9.9\r\nOK"),
            "VERSION VARA HF 4.9.9 (open-hf-2800)"
        );

        // 2. Two-station simulated RF test: Station A sends `CQFRAME NT7S-B 500`,
        //    Station B receives `SN <snr>` + `CQFRAME NT7S-B 500` when listening, and
        //    suppresses it when LISTEN OFF.
        let hub = SimChannelHub::new();
        let rig_a = hub.attach("NT7S");
        let rig_b = hub.attach("W7AW");
        let eng_a = Arc::new(OpenHFLinkEngine::new(EngineConfig::new("NT7S"), rig_a, None, None).unwrap());
        let eng_b = Arc::new(OpenHFLinkEngine::new(EngineConfig::new("W7AW"), rig_b, None, None).unwrap());

        let tnc_a = WinlinkTncShim::start_with_version(
            Arc::clone(&eng_a),
            "127.0.0.1",
            0,
            0,
            Some("4.9.9"),
        )
        .unwrap();
        let tnc_b = WinlinkTncShim::start(Arc::clone(&eng_b), "127.0.0.1", 0, 0).unwrap();

        eng_a.start();
        eng_b.start();

        let mut ca = TcpStream::connect(("127.0.0.1", tnc_a.bound_ctrl_port())).unwrap();
        ca.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let mut cb = TcpStream::connect(("127.0.0.1", tnc_b.bound_ctrl_port())).unwrap();
        cb.set_read_timeout(Some(Duration::from_millis(500))).unwrap();

        // Check custom vs default VERSION replies over TCP
        ca.write_all(b"VERSION\r").unwrap();
        let mut ba = Vec::new();
        let ev_a = read_ctrl_lines_until(&mut ca, &mut ba, Duration::from_secs(2), |l| {
            l.iter().any(|x| x.starts_with("VERSION "))
        });
        assert!(
            ev_a.iter().any(|x| x == "VERSION VARA HF 4.9.9 (open-hf-2800)"),
            "expected overridden VERSION, got {ev_a:?}"
        );

        cb.write_all(b"VERSION\rLISTEN CQ\r").unwrap();
        let mut bb = Vec::new();
        let ev_b = read_ctrl_lines_until(&mut cb, &mut bb, Duration::from_secs(2), |l| {
            l.iter().any(|x| x == "OK")
        });
        assert!(
            ev_b.iter().any(|x| x == "VERSION VARA HF 4.9.3 (open-hf-2800)"),
            "expected default 4.9.3 VERSION, got {ev_b:?}"
        );

        // Station A transmits a VarAC beacon/CQ frame -> Station B decodes SN + CQFRAME
        ca.write_all(b"CQFRAME NT7S-B 500\r").unwrap();
        let ev_a2 = read_ctrl_lines_until(&mut ca, &mut ba, Duration::from_secs(2), |l| {
            l.iter().any(|x| x == "OK")
        });
        assert!(ev_a2.iter().any(|x| x == "OK"), "expected OK on CQFRAME TX, got {ev_a2:?}");

        let ev_cq = read_ctrl_lines_until(&mut cb, &mut bb, Duration::from_secs(8), |l| {
            l.iter().any(|x| x == "CQFRAME NT7S-B 500")
        });
        assert!(
            ev_cq.iter().any(|x| x == "CQFRAME NT7S-B 500"),
            "expected CQFRAME NT7S-B 500 on Station B, got {ev_cq:?}"
        );
        assert!(
            ev_cq.iter().any(|x| x.starts_with("SN ")),
            "expected SN report ahead of CQFRAME, got {ev_cq:?}"
        );

        // A CQFRAME whose text names another station than the sender is never shown to VarAC.
        // (Sent straight through the engine: the shim itself refuses to transmit one.)
        eng_a
            .send_datagram("CQ", b"CQFRAME K1ABC 500", None, StreamId::RawCq as u8, None, 0, false, None, 0.0)
            .unwrap();
        let ev_spoof = read_ctrl_lines_until(&mut cb, &mut bb, Duration::from_secs(4), |l| {
            l.iter().any(|x| x.starts_with("CQFRAME K1ABC"))
        });
        assert!(
            !ev_spoof.iter().any(|x| x.starts_with("CQFRAME K1ABC")),
            "CQFRAME naming a callsign other than the sender must be dropped, got {ev_spoof:?}"
        );

        // LISTEN OFF on Station B must suppress CQFRAME notifications.
        cb.write_all(b"LISTEN OFF\r").unwrap();
        let _ = read_ctrl_lines_until(&mut cb, &mut bb, Duration::from_secs(2), |l| {
            l.iter().any(|x| x == "OK")
        });
        ca.write_all(b"CQFRAME NT7S 2300\r").unwrap();
        let _ = read_ctrl_lines_until(&mut ca, &mut ba, Duration::from_secs(2), |l| {
            l.iter().any(|x| x == "OK")
        });
        let ev_suppressed = read_ctrl_lines_until(&mut cb, &mut bb, Duration::from_millis(800), |l| {
            l.iter().any(|x| x.starts_with("CQFRAME "))
        });
        assert!(
            !ev_suppressed.iter().any(|x| x.starts_with("CQFRAME ")),
            "LISTEN OFF must suppress CQFRAME RX, got {ev_suppressed:?}"
        );

        drop(ca);
        drop(cb);
        tnc_a.stop();
        tnc_b.stop();
        eng_a.stop();
        eng_b.stop();
    }

    #[test]
    fn winlink_bind_retries_transient_addr_in_use_and_degrades_cleanly_on_persistent_conflict() {
        let hub = SimChannelHub::new();
        let rig = hub.attach("NT7S-1");
        let eng = Arc::new(
            OpenHFLinkEngine::new(EngineConfig::new("NT7S-1"), rig, None, None).unwrap(),
        );

        // 1. Persistent AddrInUse on an ephemeral port returns Err without advertising "winlink".
        let blocker = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral blocker");
        let busy_port = blocker.local_addr().unwrap().port();
        let err = WinlinkTncShim::start_with_version_and_retry(
            Arc::clone(&eng),
            "127.0.0.1",
            busy_port,
            0,
            None,
            Duration::from_millis(120),
        )
        .err()
        .expect("persistent AddrInUse must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
        assert!(
            !eng.get_status().capabilities.iter().any(|c| c == "winlink"),
            "failed Winlink bind must not advertise winlink capability"
        );

        // 2. Transient AddrInUse that clears within the retry window succeeds.
        let dropper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            drop(blocker);
        });
        let shim = WinlinkTncShim::start_with_version_and_retry(
            Arc::clone(&eng),
            "127.0.0.1",
            busy_port,
            0,
            None,
            Duration::from_millis(1000),
        )
        .expect("transient AddrInUse should succeed once previous listener releases");
        dropper.join().unwrap();
        assert_eq!(shim.bound_ctrl_port(), busy_port);
        assert!(eng.get_status().capabilities.iter().any(|c| c == "winlink"));
        shim.stop();
        eng.stop();
    }
}
