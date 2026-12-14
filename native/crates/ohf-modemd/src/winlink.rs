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

use ohf_l2::OpenHFLinkEngine;
use ohf_proto::StreamId;

struct WinlinkState {
    bw_mode: u16,
    listen_enabled: bool,
    compression_enabled: bool,
    last_buffer_sent: Option<u64>,
    last_busy: bool,
    last_state: String,
    rx_pending: bool,
    rx_pending_since: Option<Instant>,
    rx_burst_cleared_at: Option<Instant>,
    rx_pending_suppressed_until_clear: bool,
    last_snr_sent: Option<f64>,
    last_bps_sent: Option<u32>,
    pending_ping_seqs: HashSet<u16>,
    ctrl_clients: Vec<TcpStream>,
    data_clients: Vec<TcpStream>,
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

pub struct WinlinkTncShim {
    bound_ctrl_port: u16,
    bound_data_port: u16,
    running: Arc<AtomicBool>,
    state: Arc<Mutex<WinlinkState>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl WinlinkTncShim {
    const STREAM_ID: u8 = StreamId::Winlink as u8;

    pub fn start(
        engine: Arc<OpenHFLinkEngine>,
        host: &str,
        ctrl_port: u16,
        data_port: u16,
    ) -> std::io::Result<Self> {
        engine.add_capability("winlink");

        let ctrl_srv = TcpListener::bind((host, ctrl_port))?;
        let bound_ctrl_port = ctrl_srv.local_addr()?.port();
        ctrl_srv.set_nonblocking(true)?;

        let data_srv = TcpListener::bind((host, data_port))?;
        let bound_data_port = data_srv.local_addr()?.port();
        data_srv.set_nonblocking(true)?;

        let running = Arc::new(AtomicBool::new(true));
        let state = Arc::new(Mutex::new(WinlinkState {
            bw_mode: if engine.is_narrow_only() { 500 } else { 2750 },
            listen_enabled: true,
            compression_enabled: true,
            last_buffer_sent: None,
            last_busy: false,
            last_state: engine.link_state().as_str().to_owned(),
            rx_pending: false,
            rx_pending_since: None,
            rx_burst_cleared_at: None,
            rx_pending_suppressed_until_clear: false,
            last_snr_sent: None,
            last_bps_sent: None,
            pending_ping_seqs: HashSet::new(),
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
            let st_ack = Arc::clone(&state);
            let st_rx_done = Arc::clone(&state);
            let eng_rx_done = Arc::clone(&engine);

            engine.update_callbacks(|cbs| {
                let prev_stream = cbs.on_stream_data.take();
                cbs.on_stream_data = Some(Arc::new(move |stream_id, offset, data, fin| {
                    if stream_id == Self::STREAM_ID && !data.is_empty() {
                        let mut st = st_stream.lock().unwrap();
                        st.data_clients.retain_mut(|c| c.write_all(&data).is_ok());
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
                        let prev = std::mem::replace(&mut st.last_state, new_state.to_owned());
                        if new_state == "CONNECTING" {
                            let was_rx_pending = std::mem::take(&mut st.rx_pending);
                            st.rx_pending_since = None;
                            st.rx_burst_cleared_at = None;
                            if !was_rx_pending {
                                lines.push("PENDING".to_owned());
                            }
                        } else if new_state == "CONNECTED" {
                            st.rx_pending = false;
                            st.rx_pending_since = None;
                            st.rx_burst_cleared_at = None;
                            if let Some(peer_s) = peer {
                                let local = eng_state.active_called_callsign();
                                let (caller, callee) = if eng_state.connect_originator() == "remote"
                                {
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
                            st.last_buffer_sent = None;
                            let was_rx_pending = std::mem::take(&mut st.rx_pending);
                            st.rx_pending_since = None;
                            st.rx_burst_cleared_at = None;
                            if prev == "CONNECTING" || was_rx_pending {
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
                                    if let Ok(w) = stream.try_clone() {
                                        st.lock().unwrap().ctrl_clients.push(w);
                                    }
                                    let eng_c = Arc::clone(&eng);
                                    let run_c = Arc::clone(&run);
                                    let st_c = Arc::clone(&st);
                                    let _ = thread::Builder::new()
                                        .name("ohf-tnc-ctrl-c".into())
                                        .spawn(move || {
                                            Self::handle_ctrl_client(stream, eng_c, run_c, st_c)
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
                                    if let Ok(w) = stream.try_clone() {
                                        st.lock().unwrap().data_clients.push(w);
                                    }
                                    let eng_c = Arc::clone(&eng);
                                    let run_c = Arc::clone(&run);
                                    let st_c = Arc::clone(&st);
                                    let _ = thread::Builder::new()
                                        .name("ohf-tnc-data-c".into())
                                        .spawn(move || {
                                            Self::handle_data_client(stream, eng_c, run_c, st_c)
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
        st.ctrl_clients.retain_mut(|c| c.write_all(bytes).is_ok());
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
    fn forget_client(state: &Arc<Mutex<WinlinkState>>, stream: &TcpStream, data: bool) {
        let key = (stream.peer_addr().ok(), stream.local_addr().ok());
        {
            let mut st = state.lock().unwrap();
            let list = if data { &mut st.data_clients } else { &mut st.ctrl_clients };
            list.retain(|c| (c.peer_addr().ok(), c.local_addr().ok()) != key);
        }
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }

    fn handle_ctrl_client(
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
        Self::forget_client(&state, &stream, false);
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
            "VERSION" => ("VERSION VARA HF 4.8.0 (open-hf-2800)".into(), None),
            "REGISTERED" => (format!("REGISTERED {}", engine.local_callsign()), None),
            "LISTEN" => {
                let arg = parts.get(1).copied().unwrap_or("ON").to_ascii_uppercase();
                let en = arg != "OFF";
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
            "CHAT" | "PUBLIC" | "CWID" | "WINLINK" | "P2P" | "TUNE" | "CQFRAME" => {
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
                if dst.is_empty() {
                    return ("WRONG".into(), None);
                }
                let comp = state.lock().unwrap().compression_enabled;
                engine.open_stream(Self::STREAM_ID, "winlink-b2f", comp, false, 0);
                let eng = Arc::clone(engine);
                let dst_owned = dst.to_owned();
                (
                    "OK".into(),
                    Some(Box::new(move || {
                        let _ = eng.connect(&dst_owned, None, None);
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
        Self::forget_client(&state, &stream, true);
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
            listen_enabled: true,
            compression_enabled: true,
            last_buffer_sent: None,
            last_busy: false,
            last_state: engine.link_state().as_str().to_owned(),
            rx_pending: false,
            rx_pending_since: None,
            rx_burst_cleared_at: None,
            rx_pending_suppressed_until_clear: false,
            last_snr_sent: None,
            last_bps_sent: None,
            pending_ping_seqs: HashSet::new(),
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
            "VERSION VARA HF 4.8.0 (open-hf-2800)"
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

        // No-op compatibility commands and unknown command
        for noop in ["CHAT", "PUBLIC", "CWID", "WINLINK", "P2P", "TUNE", "CQFRAME"] {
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
}
