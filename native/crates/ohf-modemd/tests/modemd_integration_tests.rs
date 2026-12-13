//! End-to-end integration tests for the compiled `ohf-modemd` daemon binary:
//! - `--supervised` launch + `OHF_READY` handshake + stdin-EOF clean shutdown
//! - Two live `ohf-modemd` daemons linked over UDP 48 kHz audio
//! - `:7350` JSON-lines API (`STATUS`, `SET_BUSY_SETTINGS`, `SET_TX_EXPIRE`, `SET_CW_ID`,
//!   `CONNECT`, `STREAM_OPEN`, `STREAM_DATA`, `AutoFileReceiver` Stream #2 `FILE_RX`, `DGRAM_TX`, `DISCONNECT`)
//! - `:7351` `OHFT` binary telemetry (`ClientHello`, `FftRow`, `Constellation`, `WaterfallTag`)
//! - `:8300/:8301` Winlink VARA-HF TNC shim (`MYCALL`, `VERSION`, `BW500`, `BW2750`, `CONNECT`, `BUFFER`, B2F transfer)
//! - `:8100` KISS-over-TCP framing round-trip over Stream #12 DGRAMs
//! - `--list-serial-json` and `--busy-replay` CLI modes

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use ohf_l2::{pack_file_bytes_payload, FILE_STREAM_ID};
use ohf_proto::telemetry::{subscribe_mask, ClientHello, TelemetryFrame};
use ohf_proto::ReadyHandshake;
use serde_json::{json, Value};

fn modemd_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ohf-modemd"))
}

struct RunningDaemon {
    child: Child,
    stdin: Option<ChildStdin>,
    ready: ReadyHandshake,
    kiss_port: Option<u16>,
}

impl RunningDaemon {
    fn try_spawn(
        callsign: &str,
        udp_bind: &str,
        udp_peer: &str,
        rx_dir: &str,
        tnc_ctrl_port: u16,
        tnc_data_port: u16,
        kiss_port: u16,
    ) -> Option<Self> {
        let mut child = Command::new(modemd_bin())
            .args([
                "--supervised",
                "--callsign",
                callsign,
                "--backend",
                "udp",
                "--udp-bind",
                udp_bind,
                "--udp-peer",
                udp_peer,
                "--api-port",
                "0",
                "--telemetry-port",
                "0",
                "--tnc-ctrl-port",
                &tnc_ctrl_port.to_string(),
                "--tnc-data-port",
                &tnc_data_port.to_string(),
                "--kiss-port",
                &kiss_port.to_string(),
                "--rx-dir",
                rx_dir,
                "--no-cw-id",
                "--initial-gear",
                "G2",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn ohf-modemd");

        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("stdout pipe");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut ready: Option<ReadyHandshake> = None;
        let mut parsed_kiss: Option<u16> = None;

        while Instant::now() < deadline {
            line.clear();
            let n = reader.read_line(&mut line).expect("read stdout");
            if n == 0 {
                break;
            }
            if let Some(rest) = line.trim().strip_prefix("OHF_READY ") {
                let raw_val: Value = serde_json::from_str(rest).expect("valid ready json");
                parsed_kiss = raw_val
                    .get("kiss_port")
                    .and_then(Value::as_u64)
                    .map(|p| p as u16);
                ready = Some(serde_json::from_value(raw_val).expect("parse ReadyHandshake"));
                break;
            }
        }
        let Some(ready) = ready else {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        };
        // Drain stdout in background so the child never blocks on pipe fill
        std::thread::spawn(move || {
            let mut sink = String::new();
            while reader.read_line(&mut sink).unwrap_or(0) > 0 {
                sink.clear();
            }
        });

        Some(Self {
            child,
            stdin,
            ready,
            kiss_port: parsed_kiss,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn(
        callsign: &str,
        udp_bind: &str,
        udp_peer: &str,
        rx_dir: &str,
        tnc_ctrl_port: u16,
        tnc_data_port: u16,
        kiss_port: u16,
    ) -> Self {
        let _guard = spawn_lock();
        Self::try_spawn(
            callsign,
            udp_bind,
            udp_peer,
            rx_dir,
            tnc_ctrl_port,
            tnc_data_port,
            kiss_port,
        )
        .expect("daemon did not emit OHF_READY")
    }

    /// Spawn a daemon under `spawn_lock()`, allocating fresh Winlink/KISS TCP ports right before
    /// launch and retrying if an external socket or kernel ephemeral port races the bind window.
    fn spawn_auto(
        callsign: &str,
        udp_bind: &str,
        udp_peer: &str,
        rx_dir: &str,
        enable_tnc: bool,
        enable_kiss: bool,
    ) -> Self {
        let _guard = spawn_lock();
        for _ in 0..4 {
            let tnc_ctrl = if enable_tnc { free_tcp_port() } else { 0 };
            let tnc_data = if enable_tnc { free_tcp_port() } else { 0 };
            let kiss = if enable_kiss { free_tcp_port() } else { 0 };
            if let Some(d) = Self::try_spawn(
                callsign,
                udp_bind,
                udp_peer,
                rx_dir,
                tnc_ctrl,
                tnc_data,
                kiss,
            ) {
                return d;
            }
        }
        panic!("daemon {callsign} did not emit OHF_READY after 4 attempts");
    }

    /// Spawn a paired set of UDP-linked daemons under `spawn_lock()`, allocating fresh UDP and
    /// Winlink/KISS TCP ports on each attempt so a transient kernel ephemeral-port bind collision
    /// on wide `ip_local_port_range` hosts (e.g. Azure Ubuntu CI runners) cannot flake the test.
    fn spawn_udp_pair_auto(
        callsign_a: &str,
        rx_dir_a: &str,
        callsign_b: &str,
        rx_dir_b: &str,
        enable_tnc: bool,
        enable_kiss: bool,
    ) -> (Self, Self) {
        let _guard = spawn_lock();
        for _ in 0..4 {
            let udp_a = free_udp_port();
            let udp_b = free_udp_port();
            let addr_a = format!("127.0.0.1:{udp_a}");
            let addr_b = format!("127.0.0.1:{udp_b}");
            let tnc_ctrl_a = if enable_tnc { free_tcp_port() } else { 0 };
            let tnc_data_a = if enable_tnc { free_tcp_port() } else { 0 };
            let kiss_a = if enable_kiss { free_tcp_port() } else { 0 };
            let Some(d_a) = Self::try_spawn(
                callsign_a,
                &addr_a,
                &addr_b,
                rx_dir_a,
                tnc_ctrl_a,
                tnc_data_a,
                kiss_a,
            ) else {
                continue;
            };
            let tnc_ctrl_b = if enable_tnc { free_tcp_port() } else { 0 };
            let tnc_data_b = if enable_tnc { free_tcp_port() } else { 0 };
            let kiss_b = if enable_kiss { free_tcp_port() } else { 0 };
            if let Some(d_b) = Self::try_spawn(
                callsign_b,
                &addr_b,
                &addr_a,
                rx_dir_b,
                tnc_ctrl_b,
                tnc_data_b,
                kiss_b,
            ) {
                return (d_a, d_b);
            }
            drop(d_a);
        }
        panic!("paired daemons {callsign_a}/{callsign_b} did not emit OHF_READY after 4 attempts");
    }

    fn shutdown_via_stdin_eof(mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(st)) = self.child.try_wait() {
                assert!(st.success(), "ohf-modemd exited non-zero: {st}");
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        panic!("ohf-modemd did not exit promptly after stdin EOF");
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct ApiClient {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    events: Vec<Value>,
}

impl ApiClient {
    fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect api");
        stream
            .set_read_timeout(Some(Duration::from_millis(250)))
            .unwrap();
        let writer = stream.try_clone().unwrap();
        Self {
            reader: BufReader::new(stream),
            writer,
            events: Vec::new(),
        }
    }

    fn send_cmd(&mut self, cmd: &Value) -> Value {
        let wire = format!("{cmd}\n");
        self.writer.write_all(wire.as_bytes()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut line = String::new();
        while Instant::now() < deadline {
            line.clear();
            match self.reader.read_line(&mut line) {
                Ok(0) => panic!("API connection closed"),
                Ok(_) => {
                    let v: Value = serde_json::from_str(line.trim()).unwrap();
                    if v.get("ok").is_some() {
                        return v;
                    }
                    self.events.push(v);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(e) => panic!("API read error: {e}"),
            }
        }
        panic!("timed out waiting for API command response to {cmd}");
    }

    fn wait_event<F: Fn(&Value) -> bool>(&mut self, timeout: Duration, pred: F) -> Value {
        if let Some(pos) = self.events.iter().position(&pred) {
            return self.events.remove(pos);
        }
        let deadline = Instant::now() + timeout;
        let mut line = String::new();
        while Instant::now() < deadline {
            line.clear();
            match self.reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if let Ok(v) = serde_json::from_str::<Value>(line.trim()) {
                        if pred(&v) {
                            return v;
                        }
                        self.events.push(v);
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
                Err(e) => panic!("API read error: {e}"),
            }
        }
        panic!("timed out waiting for matching event; buffered={:?}", self.events);
    }
}

fn claim_unique_port(is_udp: bool) -> u16 {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    // Stay below every OS's ephemeral port range (Linux 32768+, macOS/Windows 49152+)
    // so parallel child daemons using `--api-port 0` / `--telemetry-port 0` never steal
    // a port reserved here for another test's Winlink, KISS, or UDP listener.
    struct PortPool {
        next: u16,
        used: HashSet<(bool, u16)>,
    }
    const BASE: u16 = 20_000;
    const SPAN: u16 = 12_000; // 20_000..32_000
    static STATE: OnceLock<Mutex<PortPool>> = OnceLock::new();
    let state = STATE.get_or_init(|| {
        let seed = ((std::process::id()).wrapping_mul(2654435761) % (SPAN as u32)) as u16;
        Mutex::new(PortPool {
            next: seed,
            used: HashSet::new(),
        })
    });
    let mut guard = state.lock().unwrap();
    for _ in 0..SPAN {
        let offset = guard.next;
        guard.next = (offset + 1) % SPAN;
        let port = BASE + offset;
        if guard.used.contains(&(is_udp, port)) {
            continue;
        }
        let ok = if is_udp {
            UdpSocket::bind(("127.0.0.1", port)).is_ok()
        } else {
            std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
        };
        if ok {
            guard.used.insert((is_udp, port));
            return port;
        }
    }
    panic!("could not find a free non-ephemeral test port");
}

/// Serialize daemon port-claim + startup until `OHF_READY` so parallel tests cannot race each
/// other's `--api-port 0` / `--telemetry-port 0` binds against freshly selected Winlink/KISS ports.
fn spawn_lock() -> std::sync::MutexGuard<'static, ()> {
    use std::sync::{Mutex, OnceLock};
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn free_udp_port() -> u16 {
    claim_unique_port(true)
}

fn free_tcp_port() -> u16 {
    claim_unique_port(false)
}

#[test]
fn two_supervised_modemd_daemons_full_ipc_ohft_file_winlink_and_kiss() {
    let tmp = std::env::temp_dir().join(format!("ohf_modemd_it_{}", std::process::id()));
    let inbox_a = tmp.join("inbox_a");
    let inbox_b = tmp.join("inbox_b");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&inbox_a).unwrap();
    std::fs::create_dir_all(&inbox_b).unwrap();

    let (d_a, d_b) = RunningDaemon::spawn_udp_pair_auto(
        "NT7S",
        inbox_a.to_str().unwrap(),
        "W1AW",
        inbox_b.to_str().unwrap(),
        true,
        true,
    );

    assert!(d_a.ready.api_port > 0);
    assert!(d_a.ready.telemetry_port > 0);
    let tnc_ctrl_a = d_a.ready.winlink_ctrl_port.expect("winlink ctrl A");
    let tnc_data_a = d_a.ready.winlink_data_port.expect("winlink data A");
    let tnc_ctrl_b = d_b.ready.winlink_ctrl_port.expect("winlink ctrl B");
    let tnc_data_b = d_b.ready.winlink_data_port.expect("winlink data B");
    let kiss_a = d_a.kiss_port.expect("kiss A");
    let kiss_b = d_b.kiss_port.expect("kiss B");
    assert!(tnc_ctrl_a > 0 && tnc_data_a > 0 && tnc_ctrl_b > 0 && tnc_data_b > 0);
    assert!(kiss_a > 0 && kiss_b > 0);

    let mut api_a = ApiClient::connect(d_a.ready.api_port);
    let mut api_b = ApiClient::connect(d_b.ready.api_port);

    // 1. Verify live settings commands & STATUS
    let st = api_a.send_cmd(&json!({"cmd": "STATUS"}));
    assert_eq!(st["ok"], true);
    assert_eq!(st["callsign"], "NT7S");
    assert_eq!(st["cw_id_enabled"], false);

    let r_cw = api_a.send_cmd(&json!({"cmd": "SET_CW_ID", "enabled": true}));
    assert_eq!(r_cw["ok"], true);
    assert_eq!(r_cw["cw_id_enabled"], true);
    let _ = api_a.send_cmd(&json!({"cmd": "SET_CW_ID", "enabled": false}));

    let r_exp = api_a.send_cmd(&json!({"cmd": "SET_TX_EXPIRE", "tx_expire_sec": 45.0}));
    assert_eq!(r_exp["ok"], true);
    assert_eq!(r_exp["tx_expire_sec"], 45.0);

    let r_freq = api_a.send_cmd(&json!({"cmd": "QSY", "freq": "40m"}));
    assert_eq!(r_freq["ok"], true);
    assert_eq!(r_freq["freq_hz"], 7_088_000.0);

    // 2. Connect OHFT binary telemetry client to daemon B, send ClientHello, and wait for the
    // first FftRow so we know `accept_loop` has registered this subscriber before we transmit.
    let mut ohft_b = TcpStream::connect(("127.0.0.1", d_b.ready.telemetry_port)).unwrap();
    ohft_b
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    TelemetryFrame::ClientHello(ClientHello {
        requested_fps: 30,
        subscribe_mask: subscribe_mask::ALL,
    })
    .write_to(&mut ohft_b, 1, 0)
    .unwrap();

    let mut saw_fft = false;
    let ready_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < ready_deadline && !saw_fft {
        match TelemetryFrame::read_from(&mut ohft_b) {
            Ok((_, _, TelemetryFrame::FftRow(r))) => {
                assert_eq!(r.bins.len(), 308);
                saw_fft = true;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(saw_fft, "expected OHFT FftRow from telemetry server");

    // 3. Send a DGRAM from A -> B and verify both API DGRAM_RX and OHFT WaterfallTag/Constellation
    let r_dg = api_a.send_cmd(&json!({
        "cmd": "DGRAM_TX",
        "dst": "W1AW",
        "data_b64": B64.encode(b"CQ POTA DE NT7S"),
        "gear": "G2",
        "stream_id": 1,
    }));
    assert_eq!(r_dg["ok"], true);

    let dg_ev = api_b.wait_event(Duration::from_secs(8), |v| v["event"] == "DGRAM_RX");
    assert_eq!(dg_ev["src"], "NT7S");
    assert_eq!(
        B64.decode(dg_ev["data_b64"].as_str().unwrap()).unwrap(),
        b"CQ POTA DE NT7S"
    );

    // Verify OHFT delivered at least one WaterfallTag or Constellation for the decoded burst
    let mut saw_burst_meta = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !saw_burst_meta {
        match TelemetryFrame::read_from(&mut ohft_b) {
            Ok((_, _, TelemetryFrame::FftRow(r))) => {
                assert_eq!(r.bins.len(), 308);
            }
            Ok((_, _, TelemetryFrame::Constellation(_) | TelemetryFrame::WaterfallTag(_))) => {
                saw_burst_meta = true;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(
        saw_burst_meta,
        "expected OHFT Constellation/WaterfallTag on decoded burst"
    );

    // 4. KISS-over-TCP frame A -> B over Stream #12 DGRAM
    let mut kiss_s_a = TcpStream::connect(("127.0.0.1", kiss_a)).unwrap();
    let mut kiss_s_b = TcpStream::connect(("127.0.0.1", kiss_b)).unwrap();
    kiss_s_b
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    // Let d_b's KISS accept thread register kiss_s_b before d_a transmits.
    std::thread::sleep(Duration::from_millis(100));
    // FEND 0x00 "APRS-TEST" FEND
    let mut kiss_frame = vec![0xC0, 0x00];
    kiss_frame.extend_from_slice(b"APRS-TEST");
    kiss_frame.push(0xC0);
    kiss_s_a.write_all(&kiss_frame).unwrap();

    let mut kiss_rx = [0u8; 128];
    let kn = kiss_s_b.read(&mut kiss_rx).expect("read KISS frame");
    assert_eq!(&kiss_rx[..kn], kiss_frame.as_slice());

    // 5. Connected session + Stream #2 AutoFileReceiver transfer A -> B
    let r_conn = api_a.send_cmd(&json!({"cmd": "CONNECT", "peer": "W1AW", "gear": "G2"}));
    assert_eq!(r_conn["ok"], true);
    api_a.wait_event(Duration::from_secs(10), |v| {
        v["event"] == "STATE" && v["state"] == "CONNECTED"
    });
    api_b.wait_event(Duration::from_secs(10), |v| {
        v["event"] == "STATE" && v["state"] == "CONNECTED"
    });

    let file_body = b"Hello from Rust ohf-modemd Stream #2 AutoFileReceiver!".to_vec();
    let (stream_payload, _sha) = pack_file_bytes_payload("greeting.txt", &file_body);
    api_a.send_cmd(&json!({
        "cmd": "STREAM_OPEN",
        "stream_id": FILE_STREAM_ID,
        "name": "file",
        "compressible": true,
        "urgent": false,
    }));
    api_a.send_cmd(&json!({
        "cmd": "STREAM_DATA",
        "stream_id": FILE_STREAM_ID,
        "data_b64": B64.encode(&stream_payload),
        "fin": true,
    }));

    let file_done = api_b.wait_event(Duration::from_secs(12), |v| {
        v["event"] == "FILE_RX" && v["phase"] == "complete"
    });
    assert_eq!(file_done["sha_ok"], true);
    let saved_path = PathBuf::from(file_done["path"].as_str().unwrap());
    assert_eq!(std::fs::read(&saved_path).unwrap(), file_body);

    // 6. Winlink TNC shim check on live connected session (STATUS + Stream #5 B2F data + DISCONNECT)
    let mut wl_ctrl_a = TcpStream::connect(("127.0.0.1", tnc_ctrl_a)).unwrap();
    wl_ctrl_a
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    wl_ctrl_a.write_all(b"VERSION\r").unwrap();
    // Unsolicited status broadcasts (e.g. "SN 46.0\r", "BITRATE ...\r") can arrive
    // ahead of the VERSION reply on a live connected link, so read until we see it.
    let mut wl_ver = String::new();
    let wl_deadline = Instant::now() + Duration::from_secs(3);
    while !wl_ver.contains("VERSION VARA HF") && Instant::now() < wl_deadline {
        let mut wl_buf = [0u8; 256];
        match wl_ctrl_a.read(&mut wl_buf) {
            Ok(0) => break,
            Ok(wn) => wl_ver.push_str(&String::from_utf8_lossy(&wl_buf[..wn])),
            Err(e) => panic!("read VERSION failed after {wl_ver:?}: {e}"),
        }
    }
    assert!(wl_ver.contains("VERSION VARA HF"), "got {wl_ver:?}");

    let mut wl_data_a = TcpStream::connect(("127.0.0.1", tnc_data_a)).unwrap();
    let mut wl_data_b = TcpStream::connect(("127.0.0.1", tnc_data_b)).unwrap();
    wl_data_b
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    wl_data_a.write_all(b"FC EM 12345 100 100 0\r").unwrap();
    let mut b2f_rx = [0u8; 128];
    let bn = wl_data_b.read(&mut b2f_rx).expect("read Winlink B2F data");
    assert_eq!(&b2f_rx[..bn], b"FC EM 12345 100 100 0\r");

    wl_ctrl_a.write_all(b"DISCONNECT\r").unwrap();
    api_a.wait_event(Duration::from_secs(8), |v| {
        v["event"] == "STATE" && v["state"] == "IDLE"
    });
    api_b.wait_event(Duration::from_secs(8), |v| {
        v["event"] == "STATE" && v["state"] == "IDLE"
    });

    // 7. Clean supervised shutdown via stdin EOF
    d_a.shutdown_via_stdin_eof();
    d_b.shutdown_via_stdin_eof();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn modemd_cli_list_serial_json_and_busy_replay_work() {
    let out = Command::new(modemd_bin())
        .arg("--list-serial-json")
        .output()
        .expect("run --list-serial-json");
    assert!(out.status.success());
    let val: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert!(val.get("ports").and_then(Value::as_array).is_some());

    // Create a 2-second 48 kHz mono 16-bit WAV and test `--busy-replay`
    let wav_path = std::env::temp_dir().join(format!("ohf_modemd_replay_{}.wav", std::process::id()));
    let n_samples = 48_000 * 2;
    let data_len = (n_samples * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&48_000u32.to_le_bytes());
    wav.extend_from_slice(&(48_000u32 * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.resize(44 + data_len as usize, 0);
    std::fs::write(&wav_path, &wav).unwrap();

    let rep = Command::new(modemd_bin())
        .args([
            "--busy-replay",
            wav_path.to_str().unwrap(),
            "--sensitivity",
            "low",
            "--offset=-1.5",
        ])
        .output()
        .expect("run --busy-replay");
    let _ = std::fs::remove_file(&wav_path);
    assert!(rep.status.success(), "stderr={}", String::from_utf8_lossy(&rep.stderr));
    let stdout = String::from_utf8_lossy(&rep.stdout);
    assert!(stdout.contains("BUSY 0.0%"), "stdout={stdout}");
    assert!(stdout.contains("offset +1.5 dB"), "stdout={stdout}");
}

/// Supervised UDP-backend daemon for signal tests: stdout/stderr lines are collected in the background.
#[cfg(unix)]
struct SignalTestDaemon {
    child: Child,
    _stdin: ChildStdin,
    lines: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    err_lines: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

#[cfg(unix)]
impl Drop for SignalTestDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
impl SignalTestDaemon {
    fn spawn(under_nohup: bool) -> Self {
        let _guard = spawn_lock();
        let bin = modemd_bin();
        let mut cmd = if under_nohup {
            let mut c = Command::new("nohup");
            c.arg("--").arg(&bin);
            c
        } else {
            Command::new(&bin)
        };
        // Bind an OS-assigned ephemeral UDP port (`:0`) so there is no probe-drop-rebind
        // TOCTOU window (especially under `nohup`, which adds an extra fork/exec before bind).
        let mut child = cmd
            .args([
                "--supervised",
                "--callsign",
                "N0SIG",
                "--backend",
                "udp",
                "--udp-bind",
                "127.0.0.1:0",
                "--udp-peer",
                "127.0.0.1:9",
                "--api-port",
                "0",
                "--telemetry-port",
                "0",
                "--tnc-ctrl-port",
                "0",
                "--tnc-data-port",
                "0",
                "--kiss-port",
                "0",
                "--rx-dir",
                "",
                "--no-cw-id",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn ohf-modemd");
        let stdin = child.stdin.take().expect("stdin pipe");
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let lines_c = std::sync::Arc::clone(&lines);
        let mut reader = BufReader::new(child.stdout.take().expect("stdout pipe"));
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                lines_c.lock().unwrap().push(line.trim_end().to_owned());
                line.clear();
            }
        });
        let err_lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let err_c = std::sync::Arc::clone(&err_lines);
        let mut err_reader = BufReader::new(child.stderr.take().expect("stderr pipe"));
        std::thread::spawn(move || {
            let mut line = String::new();
            while err_reader.read_line(&mut line).unwrap_or(0) > 0 {
                err_c.lock().unwrap().push(line.trim_end().to_owned());
                line.clear();
            }
        });
        let mut d = Self {
            child,
            _stdin: stdin,
            lines,
            err_lines,
        };
        if !d.wait_for_line("OHF_READY", Duration::from_secs(15)) {
            let st = d.child.try_wait().ok().flatten();
            let out = d.lines.lock().unwrap().clone();
            let err = d.err_lines.lock().unwrap().clone();
            panic!(
                "daemon did not emit OHF_READY (under_nohup={under_nohup}, exit={st:?}, stdout={out:?}, stderr={err:?})"
            );
        }
        d
    }

    fn wait_for_line(&mut self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.lines.lock().unwrap().iter().any(|l| l.contains(needle)) {
                return true;
            }
            if self.child.try_wait().ok().flatten().is_some() {
                std::thread::sleep(Duration::from_millis(50));
                return self.lines.lock().unwrap().iter().any(|l| l.contains(needle));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    fn signal(&self, sig: &str) {
        let ok = Command::new("kill")
            .args([format!("-{sig}"), self.child.id().to_string()])
            .status()
            .expect("run kill")
            .success();
        assert!(ok, "kill -{sig} failed");
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(st) = self.child.try_wait().expect("try_wait") {
                return Some(st);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    fn assert_clean_shutdown_on(&mut self, sig: &str) {
        self.signal(sig);
        let st = self.wait_exit(Duration::from_secs(15));
        let lines = self.lines.lock().unwrap().clone();
        let Some(st) = st else {
            let _ = self.child.kill();
            panic!("daemon still running 15 s after SIG{sig}");
        };
        assert!(
            st.success(),
            "SIG{sig} must take the clean shutdown path (exit 0), got {st:?}; stdout: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.contains("Shutting down (signal")),
            "no clean shutdown line after SIG{sig}; stdout: {lines:?}"
        );
    }
}

/// SIGTERM (kill, systemd, OS shutdown) and SIGHUP must run the clean shutdown (engine stop, PTT off) instead of
/// killing the daemon on the spot, which could leave a CAT/CI-V/rigctld-keyed radio transmitting.
#[cfg(unix)]
#[test]
fn modemd_sigterm_and_sighup_take_the_clean_shutdown_path() {
    SignalTestDaemon::spawn(false).assert_clean_shutdown_on("TERM");
    SignalTestDaemon::spawn(false).assert_clean_shutdown_on("HUP");
    SignalTestDaemon::spawn(false).assert_clean_shutdown_on("INT");
}

/// Under `nohup` SIGHUP stays ignored (the daemon keeps running when its terminal closes); SIGTERM still stops it
/// cleanly.
#[cfg(unix)]
#[test]
fn modemd_under_nohup_ignores_sighup_but_stops_cleanly_on_sigterm() {
    let mut d = SignalTestDaemon::spawn(true);
    d.signal("HUP");
    assert!(
        d.wait_exit(Duration::from_millis(1500)).is_none(),
        "daemon started under nohup must ignore SIGHUP"
    );
    d.assert_clean_shutdown_on("TERM");
}

/// Boolean API fields are strict: a wrong-typed `enabled` must be rejected, never read as the default (for
/// SET_IGNORE_BUSY the default `true` would silently turn the busy override on).
#[test]
fn api_rejects_non_boolean_flags_instead_of_defaulting() {
    let tmp = std::env::temp_dir().join(format!("ohf_modemd_bool_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let d = RunningDaemon::spawn(
        "N0BOOL",
        "127.0.0.1:0",
        "127.0.0.1:9",
        tmp.to_str().unwrap(),
        0,
        0,
        0,
    );
    let mut api = ApiClient::connect(d.ready.api_port);
    let ignore_busy = |api: &mut ApiClient| -> bool {
        api.send_cmd(&json!({"cmd": "STATUS"}))["ignore_busy"]
            .as_bool()
            .expect("STATUS ignore_busy")
    };
    assert!(!ignore_busy(&mut api));

    for bad in [json!("false"), json!("true"), json!(0.0), json!(2), json!([]), json!({})] {
        let r = api.send_cmd(&json!({"cmd": "SET_IGNORE_BUSY", "enabled": bad}));
        assert_eq!(r["ok"], json!(false), "enabled={bad} must be rejected: {r}");
        assert!(
            r["error"].as_str().unwrap_or("").contains("'enabled' must be a boolean"),
            "{r}"
        );
        assert!(!ignore_busy(&mut api), "enabled={bad} must not change the override");
    }

    // Real booleans, 0/1, and a missing field (documented default: true) still work
    let r = api.send_cmd(&json!({"cmd": "SET_IGNORE_BUSY", "enabled": 1}));
    assert_eq!((r["ok"].clone(), r["ignore_busy"].clone()), (json!(true), json!(true)), "{r}");
    let r = api.send_cmd(&json!({"cmd": "SET_IGNORE_BUSY", "enabled": 0}));
    assert_eq!((r["ok"].clone(), r["ignore_busy"].clone()), (json!(true), json!(false)), "{r}");
    let r = api.send_cmd(&json!({"cmd": "SET_IGNORE_BUSY", "enabled": true}));
    assert_eq!(r["ignore_busy"], json!(true), "{r}");
    let r = api.send_cmd(&json!({"cmd": "SET_IGNORE_BUSY", "enabled": false}));
    assert_eq!(r["ignore_busy"], json!(false), "{r}");
    let r = api.send_cmd(&json!({"cmd": "SET_TX_HOLD", "enabled": "yes"}));
    assert_eq!(r["ok"], json!(false), "SET_TX_HOLD must also reject non-booleans: {r}");

    drop(api);
    d.shutdown_via_stdin_eof();
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Send `n_bytes` with no line terminator; return what the server sent before hanging up (FIN or RST).
fn flood_without_newline(port: u16, n_bytes: usize) -> Vec<u8> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_write_timeout(Some(Duration::from_secs(10))).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    // Read concurrently while flooding: on Windows, closing a socket with unread flood bytes sends
    // a TCP RST that discards any unread data sitting in the client's receive buffer.
    let mut reader = s.try_clone().expect("clone stream");
    let rx_handle = std::thread::spawn(move || {
        let mut got = Vec::new();
        let mut buf = [0u8; 65536];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => return got,
                Ok(n) => got.extend_from_slice(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    panic!(
                        "server did not close the connection; last bytes: {:?}",
                        String::from_utf8_lossy(&got[got.len().saturating_sub(200)..])
                    )
                }
                Err(_) => return got, // RST: closed with our unread flood still queued
            }
        }
    });
    let block = vec![b'x'; 65536];
    let mut sent = 0usize;
    while sent < n_bytes {
        match s.write(&block[..block.len().min(n_bytes - sent)]) {
            Ok(n) => sent += n,
            Err(_) => break, // server hung up as soon as the cap was hit
        }
    }
    let _ = s.shutdown(std::net::Shutdown::Write);
    rx_handle.join().expect("reader thread")
}

/// API and Winlink control lines are capped: a client that never sends a newline gets an error and is
/// disconnected instead of growing the daemon's memory without bound; other clients keep working.
#[test]
fn api_and_winlink_ctrl_line_buffers_are_capped() {
    const MAX_API_LINE_BYTES: usize = 32 * 1024 * 1024; // ohf-modemd api_srv.rs
    const MAX_TNC_CTRL_LINE_BYTES: usize = 4096; // ohf-modemd winlink.rs

    let tmp = std::env::temp_dir().join(format!("ohf_modemd_caps_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let d = RunningDaemon::spawn_auto(
        "N0CAP",
        "127.0.0.1:0",
        "127.0.0.1:9",
        tmp.to_str().unwrap(),
        true,
        false,
    );
    let tnc_ctrl = d.ready.winlink_ctrl_port.expect("winlink ctrl");

    let got = flood_without_newline(d.ready.api_port, MAX_API_LINE_BYTES + 200_000);
    let text = String::from_utf8_lossy(&got);
    let last: Value = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .next_back()
        .expect("an error line before hang-up");
    assert_eq!(last["ok"], json!(false), "{last}");
    assert!(last["error"].as_str().unwrap_or("").contains("exceeds"), "{last}");

    let mut api = ApiClient::connect(d.ready.api_port);
    let st = api.send_cmd(&json!({"cmd": "STATUS"}));
    assert_eq!(st["ok"], json!(true), "API must keep serving other clients: {st}");
    drop(api);

    let got = flood_without_newline(tnc_ctrl, MAX_TNC_CTRL_LINE_BYTES * 4);
    assert!(got.ends_with(b"WRONG\r"), "{:?}", String::from_utf8_lossy(&got));

    d.shutdown_via_stdin_eof();
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Mirror of `generate()` in native/scripts/export_busy_golden.py: xorshift64* PRNG, f32 sine tables from the
/// golden file, and only `+`/`*` in the same order, so the samples are bit-identical to Python's.
fn busy_golden_samples(golden: &Value) -> Vec<f32> {
    const FS: usize = 48_000;
    const SQRT3: f64 = 1.732_050_807_568_877_2;
    let tab = |key: &str| -> Vec<f64> {
        golden[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| f64::from(f32::from_bits(b.as_u64().unwrap() as u32)))
            .collect()
    };
    let (tab1500, tab800) = (tab("tab1500_f32_bits"), tab("tab800_f32_bits"));
    let n_total = golden["duration_sec"].as_u64().unwrap() as usize * FS;
    let mut state: u64 = golden["seed"].as_u64().unwrap();
    let mut uniform = move || -> f64 {
        let mut x = state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        state = x;
        (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 * (1.0 / 9_007_199_254_740_992.0)
    };
    let mut out = Vec::with_capacity(n_total);
    for n in 0..n_total {
        let mut u = uniform();
        u += uniform();
        u += uniform();
        u += uniform();
        let g = (u - 2.0) * SQRT3;
        let mut x = 0.0056 * g;
        if (25 * FS..40 * FS).contains(&n) {
            let m = n - 25 * FS;
            if m % (15 * FS) < 12 * FS {
                x += 0.02 * tab1500[m % 32];
            }
        } else if (40 * FS..50 * FS).contains(&n) {
            let m = n - 40 * FS;
            if (m / (2 * FS)).is_multiple_of(2) {
                x = 0.0224 * g;
            }
        } else if (50 * FS..60 * FS).contains(&n) {
            let m = n - 50 * FS;
            if m % 33_600 < 192 {
                x += 0.12 * g;
            }
        } else if n >= 60 * FS {
            let m = n - 60 * FS;
            if (m / 6000) % 3 != 2 {
                x += 0.015 * tab800[m % 60];
            }
        }
        out.push(x as f32);
    }
    out
}

fn write_f32_wav(path: &std::path::Path, samples: &[f32], fs: u32) {
    let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let mut w = Vec::with_capacity(44 + data.len());
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&fs.to_le_bytes());
    w.extend_from_slice(&(fs * 4).to_le_bytes());
    w.extend_from_slice(&4u16.to_le_bytes());
    w.extend_from_slice(&32u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&(data.len() as u32).to_le_bytes());
    w.extend_from_slice(&data);
    std::fs::write(path, w).unwrap();
}

/// The Rust BUSY detector (ohf-rig busy.rs, via `ohf-modemd --busy-replay`) must make the same decisions as the
/// Python reference on the golden signal: busy/branch/flags exactly, dB values within one 0.1 dB rounding step.
#[test]
fn busy_replay_matches_python_golden() {
    use sha2::{Digest, Sha256};

    let golden_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../test_vectors/busy_replay_golden.json");
    let golden: Value = serde_json::from_str(&std::fs::read_to_string(&golden_path).unwrap()).unwrap();
    let samples = busy_golden_samples(&golden);
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let digest: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        digest,
        golden["samples_f32_sha256"].as_str().unwrap(),
        "generator drifted from export_busy_golden.py (samples differ before the detector runs)"
    );

    let tmp = std::env::temp_dir().join(format!("ohf_busy_golden_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let wav = tmp.join("golden.wav");
    let csv = tmp.join("rows.csv");
    write_f32_wav(&wav, &samples, golden["fs_hz"].as_u64().unwrap() as u32);
    let out = Command::new(modemd_bin())
        .args(["--busy-replay", wav.to_str().unwrap(), "--csv", csv.to_str().unwrap()])
        .args(["--every", &golden["every_sec"].to_string()])
        .args(["--sensitivity", golden["sensitivity"].as_str().unwrap()])
        .output()
        .expect("run --busy-replay");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let text = std::fs::read_to_string(&csv).unwrap();
    let mut lines = text.lines();
    let header: Vec<&str> = lines.next().unwrap().split(',').collect();
    let rows: Vec<Vec<&str>> = lines.map(|l| l.split(',').collect()).collect();
    let want = golden["rows"].as_array().unwrap();
    assert_eq!(rows.len(), want.len(), "row count differs from Python");

    let mut mismatches = Vec::new();
    for (i, (row, exp)) in rows.iter().zip(want).enumerate() {
        for (key, exp_v) in exp.as_object().unwrap() {
            let col = header.iter().position(|h| h == key).unwrap_or_else(|| panic!("CSV lacks column {key}"));
            let got = row[col];
            let ok = match exp_v {
                Value::Null => got.is_empty(),
                Value::Bool(b) => got == if *b { "true" } else { "false" },
                Value::String(s) => got == s,
                Value::Number(nv) => match got.parse::<f64>() {
                    // Decisions exact; dB values may differ by one 0.1 dB rounding step (FFT last-bit noise).
                    Ok(g) if key == "busy" || key == "frame_busy" => g == nv.as_f64().unwrap(),
                    Ok(g) => (g - nv.as_f64().unwrap()).abs() <= 0.1 + 1e-9,
                    Err(_) => false,
                },
                _ => false,
            };
            if !ok {
                mismatches.push(format!("row {i} t={}: {key} rust={got:?} python={exp_v}", exp["t_sec"]));
            }
        }
    }
    let _ = std::fs::remove_dir_all(&tmp);
    assert!(
        mismatches.is_empty(),
        "{} mismatches vs Python golden, first: {:#?}",
        mismatches.len(),
        &mismatches[..mismatches.len().min(10)]
    );
}

/// Numeric API fields are strict: wrong-typed or out-of-range numbers must be rejected instead of falling back
/// to defaults (and bad SET_FREQ must never silently clear the manual dial frequency).
#[test]
fn api_rejects_non_numeric_fields_instead_of_defaulting() {
    let tmp = std::env::temp_dir().join(format!("ohf_modemd_num_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let d = RunningDaemon::spawn(
        "N0NUM",
        "127.0.0.1:0",
        "127.0.0.1:9",
        tmp.to_str().unwrap(),
        0,
        0,
        0,
    );
    let mut api = ApiClient::connect(d.ready.api_port);

    // Set a known manual dial frequency and confirm a bad SET_FREQ errors without clearing it
    let r = api.send_cmd(&json!({"cmd": "SET_FREQ", "freq_hz": 14_115_000.0}));
    assert_eq!(r["ok"], json!(true), "{r}");
    let r = api.send_cmd(&json!({"cmd": "SET_FREQ", "freq_hz": "bad"}));
    assert_eq!(r["ok"], json!(false), "bad freq_hz must be rejected: {r}");
    let st = api.send_cmd(&json!({"cmd": "STATUS"}));
    assert_eq!(
        st["dial_freq_hz"],
        json!(14_115_000.0),
        "bad SET_FREQ must not clear manual dial_freq_hz: {st}"
    );

    // Wrong types and out-of-range integers across numeric commands
    for req in [
        json!({"cmd": "SET_WATERFALL_FPS", "fps": "fast"}),
        json!({"cmd": "SET_WATERFALL_FPS", "fps": -5}),
        json!({"cmd": "SET_TX_EXPIRE", "tx_expire_sec": "never"}),
        json!({"cmd": "SET_TX_GAIN", "gain": "half"}),
        json!({"cmd": "SET_BUSY_SETTINGS", "extra_offset_db": "2.0"}),
        json!({"cmd": "STREAM_OPEN", "stream_id": 300}),
        json!({"cmd": "DGRAM_TX", "data_b64": "QQ==", "seq": 70_000}),
        json!({"cmd": "BEACON_CONFIG", "interval_sec": "300"}),
    ] {
        let r = api.send_cmd(&req);
        assert_eq!(r["ok"], json!(false), "expected error for {req}: {r}");
    }

    drop(api);
    d.shutdown_via_stdin_eof();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn modemd_session_log_writes_startup_and_shutdown_calibration_summary() {
    let _guard = spawn_lock();
    let tmp = std::env::temp_dir().join(format!("ohf_modemd_logtest_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let log_dir = tmp.join("logs");
    std::fs::create_dir_all(&log_dir).unwrap();

    let udp_a = free_udp_port();
    let udp_b = free_udp_port();
    let mut child = Command::new(modemd_bin())
        .args([
            "--callsign",
            "NT7S-9",
            "--backend",
            "udp",
            "--udp-bind",
            &format!("127.0.0.1:{udp_a}"),
            "--udp-peer",
            &format!("127.0.0.1:{udp_b}"),
            "--ptt",
            "vox",
            "--supervised",
            "--api-port",
            "0",
            "--telemetry-port",
            "0",
            "--tnc-ctrl-port",
            "0",
            "--tnc-data-port",
            "0",
            "--rx-dir",
            "",
            "--log-dir",
            log_dir.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ohf-modemd with --log-dir");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut saw_ready = false;
    while reader.read_line(&mut line).unwrap_or(0) > 0 {
        if line.starts_with("OHF_READY ") {
            saw_ready = true;
            break;
        }
        line.clear();
    }
    assert!(saw_ready, "ohf-modemd never emitted OHF_READY");

    // Clean shutdown via stdin EOF
    drop(stdin.flush());
    drop(stdin);
    let st = child.wait().expect("wait ohf-modemd");
    assert!(st.success(), "ohf-modemd exited non-zero: {st}");

    let jsonl = std::fs::read_dir(&log_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .expect("expected a session .jsonl file");
    let raw = std::fs::read_to_string(&jsonl).unwrap();
    let events: Vec<Value> = raw
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();

    let startup = events
        .iter()
        .find(|e| e["kind"] == "startup")
        .expect("startup event");
    assert_eq!(startup["callsign"], json!("NT7S-9"));
    assert_eq!(startup["daemon_core"], json!("native-rust"));
    assert_eq!(startup["narrow_only"], json!(false));

    let shutdown = events
        .iter()
        .find(|e| e["kind"] == "shutdown")
        .expect("shutdown event");
    assert!(shutdown.get("tx_check").is_some());
    assert!(shutdown.get("cat_rig_model").is_some());
    assert!(shutdown.get("cat_rig_name").is_some());
    assert_eq!(shutdown["status"]["callsign"], json!("NT7S-9"));

    assert!(
        events.iter().any(|e| e["kind"] == "shutdown_complete"),
        "expected shutdown_complete event"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}
