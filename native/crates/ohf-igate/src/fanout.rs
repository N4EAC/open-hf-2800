//! Non-blocking bounded fan-out worker routing `OHFD` decodes and `StreamId::Aprs` packets
//! to opt-in APRS-IS, SondeHub Amateur, and PSKReporter sinks.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::aprs::{
    format_ohfd_aprs_packet, format_tnc2_relay_packet, is_public_aprs_host, AprsIsTransport,
    TcpAprsIsTransport, DEFAULT_APRS_HOST, DEFAULT_APRS_PORT,
};
use crate::model::{same_base_call, OhfdDecodeEvent};
use crate::sondehub::{
    format_sondehub_payload, is_public_sondehub_url, CurlHttpPutTransport, HttpPutTransport,
    DEFAULT_SONDEHUB_URL,
};

pub const DEFAULT_DEDUPE_SEC: u64 = 120;
const CHANNEL_CAP: usize = 256;
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

pub type IgateEventSink = Arc<dyn Fn(Map<String, Value>) + Send + Sync>;
/// Returns `true` when the spot was accepted into the PSKReporter queue.
pub type PskForwardFn = Arc<dyn Fn(&OhfdDecodeEvent) -> bool + Send + Sync>;
/// Returns the station's current callsign (it can change live, e.g. via the TNC `MYCALL`).
pub type CallsignSourceFn = Arc<dyn Fn() -> String + Send + Sync>;

/// Destination of one fan-out delivery; duplicates are tracked per sink so a frame one sink
/// accepted is still retried on a sink that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Sink {
    Psk,
    Aprs,
    SondeHub,
}

#[derive(Clone)]
pub struct IgateConfig {
    pub local_callsign: String,
    pub local_grid: String,
    pub software_version: String,
    pub aprs_enabled: bool,
    pub aprs_host: String,
    pub aprs_port: u16,
    /// Explicit APRS-IS passcode (never logged or serialized into diagnostics).
    pub aprs_passcode: Option<String>,
    pub sondehub_enabled: bool,
    pub sondehub_url: String,
    pub pskreporter_ohfd_enabled: bool,
    pub min_dedupe_sec: u64,
    /// Block live public APRS-IS / SondeHub hosts when running simulated `--backend udp`.
    pub simulated_udp_block: bool,
    /// Live callsign source; when set it overrides `local_callsign` for every event (APRS-IS
    /// login and `qAO` path, self-skip, SondeHub uploader).
    pub callsign_source: Option<CallsignSourceFn>,
}

impl std::fmt::Debug for IgateConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IgateConfig")
            .field("local_callsign", &self.local_callsign)
            .field("local_grid", &self.local_grid)
            .field("software_version", &self.software_version)
            .field("aprs_enabled", &self.aprs_enabled)
            .field("aprs_host", &self.aprs_host)
            .field("aprs_port", &self.aprs_port)
            .field("aprs_passcode", &self.aprs_passcode.as_ref().map(|_| "<redacted>"))
            .field("sondehub_enabled", &self.sondehub_enabled)
            .field("sondehub_url", &self.sondehub_url)
            .field("pskreporter_ohfd_enabled", &self.pskreporter_ohfd_enabled)
            .field("min_dedupe_sec", &self.min_dedupe_sec)
            .field("simulated_udp_block", &self.simulated_udp_block)
            .field("callsign_source", &self.callsign_source.as_ref().map(|_| "<fn>"))
            .finish()
    }
}

impl Default for IgateConfig {
    fn default() -> Self {
        Self {
            local_callsign: String::new(),
            local_grid: String::new(),
            software_version: env!("CARGO_PKG_VERSION").to_owned(),
            aprs_enabled: false,
            aprs_host: DEFAULT_APRS_HOST.to_owned(),
            aprs_port: DEFAULT_APRS_PORT,
            aprs_passcode: None,
            sondehub_enabled: false,
            sondehub_url: DEFAULT_SONDEHUB_URL.to_owned(),
            pskreporter_ohfd_enabled: false,
            min_dedupe_sec: DEFAULT_DEDUPE_SEC,
            simulated_udp_block: false,
            callsign_source: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct IgateStatsSnapshot {
    pub aprs_sent: u64,
    pub aprs_errors: u64,
    pub sondehub_sent: u64,
    pub sondehub_errors: u64,
    pub psk_forwarded: u64,
    pub dropped: u64,
    pub last_error: Option<String>,
}

enum IgateMsg {
    Ohfd(Box<OhfdDecodeEvent>),
    Tnc2 { src: String, payload: Vec<u8> },
    Shutdown,
}

struct Stats {
    aprs_sent: AtomicU64,
    aprs_errors: AtomicU64,
    sondehub_sent: AtomicU64,
    sondehub_errors: AtomicU64,
    psk_forwarded: AtomicU64,
    dropped: AtomicU64,
    last_error: Mutex<Option<String>>,
}

impl Stats {
    fn new() -> Self {
        Self {
            aprs_sent: AtomicU64::new(0),
            aprs_errors: AtomicU64::new(0),
            sondehub_sent: AtomicU64::new(0),
            sondehub_errors: AtomicU64::new(0),
            psk_forwarded: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            last_error: Mutex::new(None),
        }
    }

    fn set_err(&self, msg: String) {
        *self.last_error.lock().unwrap() = Some(msg);
    }

    fn snap(&self) -> IgateStatsSnapshot {
        IgateStatsSnapshot {
            aprs_sent: self.aprs_sent.load(Ordering::Relaxed),
            aprs_errors: self.aprs_errors.load(Ordering::Relaxed),
            sondehub_sent: self.sondehub_sent.load(Ordering::Relaxed),
            sondehub_errors: self.sondehub_errors.load(Ordering::Relaxed),
            psk_forwarded: self.psk_forwarded.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            last_error: self.last_error.lock().unwrap().clone(),
        }
    }
}

/// Non-blocking multi-sink gateway worker (`APRS-IS`, `SondeHub Amateur`, `PSKReporter`).
pub struct OhfIgate {
    tx: SyncSender<IgateMsg>,
    stop_flag: Arc<AtomicBool>,
    stats: Arc<Stats>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl OhfIgate {
    /// Start the gateway with default OS TCP (APRS-IS) and `curl` (SondeHub) transports.
    /// Returns `None` if no sink is enabled (spawns zero threads and opens zero sockets).
    pub fn start(
        cfg: IgateConfig,
        psk_forward: Option<PskForwardFn>,
        event_sink: Option<IgateEventSink>,
    ) -> Option<Self> {
        let aprs_udp_blocked =
            cfg.aprs_enabled && cfg.simulated_udp_block && is_public_aprs_host(&cfg.aprs_host);
        let sondehub_udp_blocked =
            cfg.sondehub_enabled && cfg.simulated_udp_block && is_public_sondehub_url(&cfg.sondehub_url);
        if aprs_udp_blocked {
            eprintln!("[ohf-igate] APRS-IS skipped: --backend udp blocks public APRS-IS hosts");
            if let Some(ref sink) = event_sink {
                let mut m = Map::new();
                m.insert("event".into(), json!("aprs_skipped_udp"));
                m.insert("host".into(), json!(cfg.aprs_host));
                sink(m);
            }
        }
        if sondehub_udp_blocked {
            eprintln!("[ohf-igate] SondeHub skipped: --backend udp blocks public SondeHub API");
            if let Some(ref sink) = event_sink {
                let mut m = Map::new();
                m.insert("event".into(), json!("sondehub_skipped_udp"));
                sink(m);
            }
        }
        let aprs_live = cfg.aprs_enabled
            && cfg
                .aprs_passcode
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty())
            && !aprs_udp_blocked;
        let sondehub_live = cfg.sondehub_enabled && !sondehub_udp_blocked;
        let psk_live = cfg.pskreporter_ohfd_enabled && psk_forward.is_some();

        if !aprs_live && !sondehub_live && !psk_live {
            if let Some(ref sink) = event_sink {
                if cfg.aprs_enabled && cfg.aprs_passcode.as_deref().is_none_or(|p| p.trim().is_empty()) {
                    let mut m = Map::new();
                    m.insert("event".into(), json!("aprs_paused"));
                    m.insert("reason".into(), json!("missing OHF_APRS_PASSCODE / --aprs-passcode"));
                    sink(m);
                }
                if cfg.pskreporter_ohfd_enabled && psk_forward.is_none() {
                    let mut m = Map::new();
                    m.insert("event".into(), json!("psk_ohfd_paused"));
                    m.insert("reason".into(), json!("--pskreporter-ohfd requires --pskreporter to be enabled"));
                    sink(m);
                }
            }
            return None;
        }
        if cfg.pskreporter_ohfd_enabled && psk_forward.is_none() {
            if let Some(ref sink) = event_sink {
                let mut m = Map::new();
                m.insert("event".into(), json!("psk_ohfd_paused"));
                m.insert("reason".into(), json!("--pskreporter-ohfd requires --pskreporter to be enabled"));
                sink(m);
            }
        }

        let aprs_tx: Option<Box<dyn AprsIsTransport>> = if aprs_live {
            Some(Box::new(TcpAprsIsTransport::new(
                cfg.aprs_host.clone(),
                cfg.aprs_port,
                cfg.local_callsign.clone(),
                cfg.aprs_passcode.clone().unwrap_or_default(),
                cfg.software_version.clone(),
            )))
        } else {
            None
        };
        let sh_tx: Option<Box<dyn HttpPutTransport>> = if sondehub_live {
            Some(Box::new(CurlHttpPutTransport::new(&cfg.software_version, 15)))
        } else {
            None
        };
        Some(Self::start_with_transports(
            cfg,
            aprs_tx,
            sh_tx,
            if psk_live { psk_forward } else { None },
            event_sink,
        ))
    }

    /// Start the gateway with injected transports (for offline unit & integration tests).
    pub fn start_with_transports(
        cfg: IgateConfig,
        mut aprs: Option<Box<dyn AprsIsTransport>>,
        mut sondehub: Option<Box<dyn HttpPutTransport>>,
        psk_forward: Option<PskForwardFn>,
        event_sink: Option<IgateEventSink>,
    ) -> Self {
        let (tx, rx) = mpsc::sync_channel::<IgateMsg>(CHANNEL_CAP);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Stats::new());

        let stop_bg = Arc::clone(&stop_flag);
        let stats_bg = Arc::clone(&stats);
        let dedupe_dur = Duration::from_secs(cfg.min_dedupe_sec.max(1));

        let worker = thread::Builder::new()
            .name("ohf-igate".into())
            .spawn(move || {
                // Keyed per sink on (call, schema, seq, band): OHFD RX already drops repeat decodes
                // of one frame, so this only suppresses re-reports, never distinct telemetry.
                let mut dedup: HashMap<(Sink, String, u8, u8, String), Instant> = HashMap::new();
                let mut tnc2_dedup: HashMap<(String, Vec<u8>), Instant> = HashMap::new();
                let mut login_call = cfg.local_callsign.clone();
                while !stop_bg.load(Ordering::Relaxed) {
                    let msg = match rx.recv_timeout(Duration::from_millis(250)) {
                        Ok(m) => m,
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => break,
                    };
                    if let Some(ref src_fn) = cfg.callsign_source {
                        let cur = src_fn().trim().to_ascii_uppercase();
                        if !cur.is_empty() && cur != login_call {
                            login_call = cur;
                            if let Some(ref mut a) = aprs {
                                a.set_login_callsign(&login_call);
                            }
                        }
                    }
                    let local_call = login_call.clone();
                    match msg {
                        IgateMsg::Shutdown => break,
                        IgateMsg::Ohfd(ev) => {
                            let band_key = ev
                                .rf_freq_hz
                                .and_then(ohf_proto::amateur_band_for_freq_hz)
                                .map(ToOwned::to_owned)
                                .unwrap_or_else(|| {
                                    ev.rf_freq_hz
                                        .map(|f| format!("{}mhz", (f / 1_000_000.0) as u32))
                                        .unwrap_or_default()
                                });
                            let now = Instant::now();
                            if dedup.len() > 2048 {
                                dedup.retain(|_, ts| now.duration_since(*ts) < dedupe_dur);
                            }
                            let key = |sink: Sink| {
                                (sink, ev.full_callsign.to_ascii_uppercase(), ev.schema, ev.seq, band_key.clone())
                            };
                            let fresh = |dedup: &HashMap<(Sink, String, u8, u8, String), Instant>, sink: Sink| {
                                dedup
                                    .get(&key(sink))
                                    .is_none_or(|prev| now.duration_since(*prev) >= dedupe_dur)
                            };

                            // 1. PSKReporter fan-out (propagation spot)
                            if let Some(ref fwd) = psk_forward {
                                if fresh(&dedup, Sink::Psk) && fwd(&ev) {
                                    stats_bg.psk_forwarded.fetch_add(1, Ordering::Relaxed);
                                    dedup.insert(key(Sink::Psk), now);
                                }
                            }

                            // 2. APRS-IS fan-out (Beacon / Balloon / WX / T# / Text / Ext / Pos)
                            if let Some(ref mut a) = aprs {
                                if fresh(&dedup, Sink::Aprs) {
                                    if let Some(pkt) = format_ohfd_aprs_packet(&ev, &local_call) {
                                        match a.send_packet(&pkt) {
                                            Ok(()) => {
                                                stats_bg.aprs_sent.fetch_add(1, Ordering::Relaxed);
                                                dedup.insert(key(Sink::Aprs), now);
                                                emit_event(&event_sink, "aprs_sent", &ev.full_callsign, &ev.mode, None);
                                            }
                                            Err(e) => {
                                                stats_bg.aprs_errors.fetch_add(1, Ordering::Relaxed);
                                                stats_bg.set_err(e.clone());
                                                emit_event(&event_sink, "aprs_error", &ev.full_callsign, &ev.mode, Some(&e));
                                            }
                                        }
                                    }
                                }
                            }

                            // 3. SondeHub Amateur fan-out (Schema 1 Balloon)
                            if let Some(ref mut sh) = sondehub {
                                if fresh(&dedup, Sink::SondeHub) {
                                    if let Some(body) = format_sondehub_payload(
                                        &ev,
                                        &local_call,
                                        &cfg.local_grid,
                                        &cfg.software_version,
                                    ) {
                                        let body_s = body.to_string();
                                        match sh.put_json(&cfg.sondehub_url, &body_s) {
                                            Ok(()) => {
                                                stats_bg.sondehub_sent.fetch_add(1, Ordering::Relaxed);
                                                dedup.insert(key(Sink::SondeHub), now);
                                                emit_event(&event_sink, "sondehub_sent", &ev.full_callsign, &ev.mode, None);
                                            }
                                            Err(e) => {
                                                stats_bg.sondehub_errors.fetch_add(1, Ordering::Relaxed);
                                                stats_bg.set_err(e.clone());
                                                emit_event(&event_sink, "sondehub_error", &ev.full_callsign, &ev.mode, Some(&e));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        IgateMsg::Tnc2 { src, payload } => {
                            if same_base_call(&src, &local_call) {
                                continue;
                            }
                            if let Some(ref mut a) = aprs {
                                let tkey = (src.to_ascii_uppercase(), payload.clone());
                                let now = Instant::now();
                                if let Some(prev) = tnc2_dedup.get(&tkey) {
                                    if now.duration_since(*prev) < dedupe_dur {
                                        continue;
                                    }
                                }
                                if let Some(pkt) = format_tnc2_relay_packet(&src, &payload, &local_call) {
                                    match a.send_packet(&pkt) {
                                        Ok(()) => {
                                            stats_bg.aprs_sent.fetch_add(1, Ordering::Relaxed);
                                            tnc2_dedup.insert(tkey, now);
                                            if tnc2_dedup.len() > 1024 {
                                                tnc2_dedup.retain(|_, ts| now.duration_since(*ts) < dedupe_dur * 2);
                                            }
                                            emit_event(&event_sink, "aprs_tnc2_sent", &src, "APRS", None);
                                        }
                                        Err(e) => {
                                            stats_bg.aprs_errors.fetch_add(1, Ordering::Relaxed);
                                            stats_bg.set_err(e.clone());
                                            emit_event(&event_sink, "aprs_tnc2_error", &src, "APRS", Some(&e));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(ref mut a) = aprs {
                    a.close();
                }
            })
            .expect("spawn ohf-igate worker thread");

        Self {
            tx,
            stop_flag,
            stats,
            worker: Mutex::new(Some(worker)),
        }
    }

    /// Non-blocking enqueue of a decoded OHFD frame for fan-out.
    pub fn submit_ohfd(&self, ev: OhfdDecodeEvent) {
        if self.stop_flag.load(Ordering::Relaxed) {
            return;
        }
        if self.tx.try_send(IgateMsg::Ohfd(Box::new(ev))).is_err() {
            self.stats.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Non-blocking enqueue of an incoming `StreamId::Aprs` TNC2 datagram.
    pub fn submit_tnc2(&self, src: &str, payload: &[u8]) {
        if self.stop_flag.load(Ordering::Relaxed) {
            return;
        }
        if self
            .tx
            .try_send(IgateMsg::Tnc2 {
                src: src.to_owned(),
                payload: payload.to_vec(),
            })
            .is_err()
        {
            self.stats.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn stats(&self) -> IgateStatsSnapshot {
        self.stats.snap()
    }

    /// Stop the worker thread, waiting up to 2 seconds before detaching.
    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let _ = self.tx.try_send(IgateMsg::Shutdown);
        if let Some(h) = self.worker.lock().unwrap().take() {
            let deadline = Instant::now() + STOP_TIMEOUT;
            while !h.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(15));
            }
            if h.is_finished() {
                let _ = h.join();
            } else {
                drop(h);
            }
        }
    }
}

impl Drop for OhfIgate {
    fn drop(&mut self) {
        self.stop();
    }
}

fn emit_event(sink: &Option<IgateEventSink>, event: &str, call: &str, mode: &str, err: Option<&str>) {
    if let Some(ref s) = sink {
        let mut m = Map::new();
        m.insert("event".into(), json!(event));
        m.insert("src".into(), json!(call));
        m.insert("mode".into(), json!(mode));
        if let Some(e) = err {
            m.insert("error".into(), json!(e));
        }
        s(m);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct MockAprs(Arc<Mutex<Vec<String>>>);
    impl AprsIsTransport for MockAprs {
        fn send_packet(&mut self, packet_line: &str) -> Result<(), String> {
            self.0.lock().unwrap().push(packet_line.to_owned());
            Ok(())
        }
    }

    struct MockHttp(Arc<Mutex<Vec<(String, String)>>>);
    impl HttpPutTransport for MockHttp {
        fn put_json(&mut self, url: &str, body_json: &str) -> Result<(), String> {
            self.0.lock().unwrap().push((url.to_owned(), body_json.to_owned()));
            Ok(())
        }
    }

    #[test]
    fn fanout_routes_balloon_to_all_three_sinks_and_dedups() {
        let aprs_out = Arc::new(Mutex::new(Vec::new()));
        let sh_out = Arc::new(Mutex::new(Vec::new()));
        let psk_out = Arc::new(Mutex::new(Vec::new()));
        let psk_c = Arc::clone(&psk_out);

        let cfg = IgateConfig {
            local_callsign: "K7RX".into(),
            local_grid: "CN85".into(),
            aprs_enabled: true,
            sondehub_enabled: true,
            pskreporter_ohfd_enabled: true,
            min_dedupe_sec: 120,
            ..Default::default()
        };
        let igate = OhfIgate::start_with_transports(
            cfg,
            Some(Box::new(MockAprs(Arc::clone(&aprs_out)))),
            Some(Box::new(MockHttp(Arc::clone(&sh_out)))),
            Some(Arc::new(move |ev| {
                psk_c.lock().unwrap().push(ev.full_callsign.clone());
                true
            })),
            None,
        );

        let ev = OhfdDecodeEvent {
            ts_utc: "2026-12-18T20:00:00Z".into(),
            frame_start_utc: None,
            reporter_callsign: "K7RX".into(),
            reporter_grid: "CN85".into(),
            mode: "OHFD60".into(),
            rf_freq_hz: Some(14_074_000.0),
            carrier_hz: 2600.0,
            snr_2500_db: -23.0,
            drift_hz_per_min: 0.1,
            decoder_stage: "BP".into(),
            full_callsign: "NT7S-11".into(),
            grid: Some("CN85kb".into()),
            power_dbm: Some(10),
            seq: 1,
            schema: 1,
            payload: json!({"kind":"balloon","altitude_m":11000,"temp_c":-30}),
            raw_hex: "00".repeat(15),
        };
        igate.submit_ohfd(ev.clone());
        igate.submit_ohfd(ev); // duplicate inside 120 s window
        igate.submit_tnc2("W7AW-9", b"!4530.00N/12240.00W>test");

        thread::sleep(Duration::from_millis(120));
        igate.stop();

        assert_eq!(aprs_out.lock().unwrap().len(), 2); // 1 balloon + 1 TNC2
        assert_eq!(sh_out.lock().unwrap().len(), 1);
        assert_eq!(psk_out.lock().unwrap().len(), 1);
        assert_eq!(igate.stats().aprs_sent, 2);
        assert_eq!(igate.stats().sondehub_sent, 1);
        assert_eq!(igate.stats().psk_forwarded, 1);
    }

    #[test]
    fn disabled_or_missing_passcode_starts_no_thread() {
        assert!(OhfIgate::start(IgateConfig::default(), None, None).is_none());
        let cfg = IgateConfig {
            aprs_enabled: true,
            aprs_passcode: None,
            ..Default::default()
        };
        assert!(OhfIgate::start(cfg, None, None).is_none());
    }

    #[test]
    fn fanout_redacts_passcode_dedups_tnc2_skips_self_and_retries_on_error() {
        let cfg_dbg = IgateConfig {
            aprs_passcode: Some("98765".into()),
            ..Default::default()
        };
        let dbg = format!("{cfg_dbg:?}");
        assert!(!dbg.contains("98765") && dbg.contains("<redacted>"));

        struct FlakyAprs {
            fail_first: bool,
            sent: Arc<Mutex<Vec<String>>>,
        }
        impl AprsIsTransport for FlakyAprs {
            fn send_packet(&mut self, packet_line: &str) -> Result<(), String> {
                if self.fail_first {
                    self.fail_first = false;
                    return Err("transient".into());
                }
                self.sent.lock().unwrap().push(packet_line.to_owned());
                Ok(())
            }
        }

        let sent = Arc::new(Mutex::new(Vec::new()));
        let cfg = IgateConfig {
            local_callsign: "K7RX".into(),
            aprs_enabled: true,
            min_dedupe_sec: 120,
            ..Default::default()
        };
        let igate = OhfIgate::start_with_transports(
            cfg,
            Some(Box::new(FlakyAprs {
                fail_first: true,
                sent: Arc::clone(&sent),
            })),
            None,
            None,
            None,
        );
        let ev = OhfdDecodeEvent {
            ts_utc: "2026-12-18T20:00:00Z".into(),
            frame_start_utc: None,
            reporter_callsign: "K7RX".into(),
            reporter_grid: "CN85".into(),
            mode: "OHFD30".into(),
            rf_freq_hz: Some(7_074_000.0),
            carrier_hz: 2600.0,
            snr_2500_db: -20.0,
            drift_hz_per_min: 0.0,
            decoder_stage: "BP".into(),
            full_callsign: "NT7S".into(),
            grid: Some("CN85kb".into()),
            power_dbm: Some(20),
            seq: 1,
            schema: 0,
            payload: json!({"kind":"beacon","caps":0,"tag":""}),
            raw_hex: "00".repeat(15),
        };
        // First fails transiently -> must NOT be suppressed in dedup; second succeeds!
        igate.submit_ohfd(ev.clone());
        igate.submit_ohfd(ev);
        // Self-originated TNC2 skipped; duplicate remote TNC2 sent only once.
        igate.submit_tnc2("K7RX-1", b">self");
        igate.submit_tnc2("W7AW", b">remote");
        igate.submit_tnc2("W7AW", b">remote");
        thread::sleep(Duration::from_millis(120));
        igate.stop();
        assert_eq!(sent.lock().unwrap().len(), 2);
        assert_eq!(igate.stats().aprs_errors, 1);
        assert_eq!(igate.stats().aprs_sent, 2);
    }

    fn balloon_event(seq: u8) -> OhfdDecodeEvent {
        OhfdDecodeEvent {
            ts_utc: "2026-12-18T20:00:00Z".into(),
            frame_start_utc: None,
            reporter_callsign: "K7RX".into(),
            reporter_grid: "CN85".into(),
            mode: "OHFD30".into(),
            rf_freq_hz: Some(14_074_000.0),
            carrier_hz: 2600.0,
            snr_2500_db: -20.0,
            drift_hz_per_min: 0.0,
            decoder_stage: "BP".into(),
            full_callsign: "NT7S-11".into(),
            grid: Some("CN85kb".into()),
            power_dbm: Some(10),
            seq,
            schema: 1,
            payload: json!({"kind":"balloon","altitude_m":1000 + u64::from(seq) * 100}),
            raw_hex: "00".repeat(15),
        }
    }

    /// PR #87 review: consecutive balloon frames (new seq, new telemetry) inside the dedupe
    /// window must all be delivered; only a re-report of the same frame is suppressed.
    #[test]
    fn distinct_seq_frames_inside_window_are_all_delivered() {
        let sh_out = Arc::new(Mutex::new(Vec::new()));
        let cfg = IgateConfig {
            local_callsign: "K7RX".into(),
            sondehub_enabled: true,
            ..Default::default()
        };
        let igate = OhfIgate::start_with_transports(
            cfg,
            None,
            Some(Box::new(MockHttp(Arc::clone(&sh_out)))),
            None,
            None,
        );
        for seq in [0u8, 1, 2, 3, 3] {
            igate.submit_ohfd(balloon_event(seq));
        }
        thread::sleep(Duration::from_millis(150));
        igate.stop();
        assert_eq!(sh_out.lock().unwrap().len(), 4, "seq 0..=3 delivered once each");
    }

    /// PR #87 review: when PSKReporter accepts a frame but APRS-IS fails, the APRS-IS upload
    /// must still be retried on the next report (duplicates are tracked per sink).
    #[test]
    fn failed_sink_is_retried_even_when_another_sink_accepted() {
        struct FailOnce {
            failed: bool,
            sent: Arc<Mutex<Vec<String>>>,
        }
        impl AprsIsTransport for FailOnce {
            fn send_packet(&mut self, line: &str) -> Result<(), String> {
                if !self.failed {
                    self.failed = true;
                    return Err("down".into());
                }
                self.sent.lock().unwrap().push(line.to_owned());
                Ok(())
            }
        }
        let sent = Arc::new(Mutex::new(Vec::new()));
        let psk_n = Arc::new(AtomicU64::new(0));
        let psk_c = Arc::clone(&psk_n);
        let cfg = IgateConfig {
            local_callsign: "K7RX".into(),
            aprs_enabled: true,
            pskreporter_ohfd_enabled: true,
            ..Default::default()
        };
        let igate = OhfIgate::start_with_transports(
            cfg,
            Some(Box::new(FailOnce { failed: false, sent: Arc::clone(&sent) })),
            None,
            Some(Arc::new(move |_ev| {
                psk_c.fetch_add(1, Ordering::SeqCst);
                true
            })),
            None,
        );
        let mut ev = balloon_event(5);
        ev.schema = 0;
        ev.payload = json!({"kind":"beacon","caps":0,"tag":""});
        igate.submit_ohfd(ev.clone());
        igate.submit_ohfd(ev);
        thread::sleep(Duration::from_millis(150));
        igate.stop();
        assert_eq!(psk_n.load(Ordering::SeqCst), 1, "PSKReporter gets the frame once");
        assert_eq!(sent.lock().unwrap().len(), 1, "APRS-IS retried after its own failure");
    }

    /// PR #87 review: a live callsign change (e.g. TNC `MYCALL`) must reach the APRS-IS login
    /// and the `qAO` path instead of the startup callsign.
    #[test]
    fn live_callsign_change_updates_login_and_qao_path() {
        struct Rec {
            logins: Arc<Mutex<Vec<String>>>,
            sent: Arc<Mutex<Vec<String>>>,
        }
        impl AprsIsTransport for Rec {
            fn send_packet(&mut self, line: &str) -> Result<(), String> {
                self.sent.lock().unwrap().push(line.to_owned());
                Ok(())
            }
            fn set_login_callsign(&mut self, c: &str) {
                self.logins.lock().unwrap().push(c.to_owned());
            }
        }
        let logins = Arc::new(Mutex::new(Vec::new()));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let live = Arc::new(Mutex::new("N0CALL-10".to_owned()));
        let live_c = Arc::clone(&live);
        let cfg = IgateConfig {
            local_callsign: "N0CALL-10".into(),
            aprs_enabled: true,
            callsign_source: Some(Arc::new(move || live_c.lock().unwrap().clone())),
            ..Default::default()
        };
        let igate = OhfIgate::start_with_transports(
            cfg,
            Some(Box::new(Rec { logins: Arc::clone(&logins), sent: Arc::clone(&sent) })),
            None,
            None,
            None,
        );
        *live.lock().unwrap() = "NT7S-10".into();
        igate.submit_tnc2("W7AW", b">hello");
        thread::sleep(Duration::from_millis(150));
        igate.stop();
        assert_eq!(*logins.lock().unwrap(), vec!["NT7S-10".to_owned()]);
        assert_eq!(sent.lock().unwrap()[0], "W7AW>APOHF1,qAO,NT7S-10:>hello");
    }
}
