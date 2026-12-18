//! Universal PTT & CAT drivers (`VOX`, `rigctld`, `FLRIG`, Icom CI-V, Kenwood/Flex/Elecraft,
//! hardware serial RTS/DTR), independent TOT [`PttWatchdog`], and rate-limited [`CatPoller`].

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ohf_l2::CatStatusSnapshot;
use ohf_proto::SerialPortInfo;
use serialport::{SerialPort, SerialPortType};
use thiserror::Error;

/// Hamlib built-in test rigs (`1` = Dummy, `6` = Dummy without VFO).
pub const HAMLIB_DUMMY_MODELS: &[i64] = &[1, 6];

#[derive(Debug, Error)]
pub enum PttError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serial port error: {0}")]
    Serial(#[from] serialport::Error),
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
    #[error("protocol error: {0}")]
    Protocol(String),
}

/// Abstract PTT + optional CAT frequency control interface.
pub trait PttDriver: Send + Sync {
    fn supports_cat(&self) -> bool {
        false
    }

    fn set_ptt(&self, on: bool) -> Result<bool, PttError>;

    fn get_dial_freq_hz(&self) -> Option<f64> {
        None
    }

    fn set_dial_freq_hz(&self, _freq_hz: f64) -> bool {
        false
    }

    fn rig_info(&self) -> (Option<i64>, Option<String>) {
        (None, None)
    }

    fn close(&self) {}
}

/// No-op PTT driver for SignaLink USB / DATA-VOX interfaces.
#[derive(Debug, Default)]
pub struct VoxPtt;

impl PttDriver for VoxPtt {
    fn set_ptt(&self, _on: bool) -> Result<bool, PttError> {
        Ok(true)
    }
}

/// Lock that survives a panic elsewhere: the TOT must keep working (and still be able to unkey) even if some
/// other thread panicked while holding the lock.
fn lock_tolerant<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Independent hardware-style TX Time-Out Timer (TOT) wrapping any [`PttDriver`].
///
/// Like Python's `PttWatchdog`, a failing timeout callback or driver call never stops the monitor: both run under
/// `catch_unwind`, so a panic is logged and the PTT-off attempt (and later trips) still happen.
pub struct PttWatchdog {
    inner: Arc<dyn PttDriver>,
    max_tx_sec: f64,
    active_max_tx_bits: Arc<std::sync::atomic::AtomicU64>,
    timeout_leases: Arc<Mutex<Vec<(u64, f64)>>>,
    next_lease_id: AtomicU64,
    lock: Arc<Mutex<Option<Instant>>>,
    closed: Arc<AtomicBool>,
    trip_count: Arc<AtomicU64>,
    monitor_thread: Mutex<Option<JoinHandle<()>>>,
}

/// RAII guard releasing a temporary [`PttWatchdog`] timeout lease on drop (even on panic or
/// out-of-order release across concurrent callers).
pub struct WatchdogTimeoutGuard {
    active_max_tx_bits: Arc<std::sync::atomic::AtomicU64>,
    timeout_leases: Arc<Mutex<Vec<(u64, f64)>>>,
    base_max_tx_sec: f64,
    lease_id: u64,
}

impl Drop for WatchdogTimeoutGuard {
    fn drop(&mut self) {
        let mut leases = lock_tolerant(&self.timeout_leases);
        leases.retain(|&(id, _)| id != self.lease_id);
        let eff = leases
            .iter()
            .fold(self.base_max_tx_sec, |acc, &(_, v)| acc.max(v));
        self.active_max_tx_bits
            .store(eff.to_bits(), Ordering::SeqCst);
    }
}

impl PttWatchdog {
    /// Start the watchdog's monitor thread. Fails (rather than running without a TOT) if the thread cannot start.
    pub fn new(
        inner: Arc<dyn PttDriver>,
        max_tx_sec: f64,
        on_timeout: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<Self, PttError> {
        let max_tx = if max_tx_sec.is_finite() {
            max_tx_sec.max(0.2)
        } else {
            25.0
        };
        let active_max_tx_bits = Arc::new(std::sync::atomic::AtomicU64::new(max_tx.to_bits()));
        let timeout_leases = Arc::new(Mutex::new(Vec::<(u64, f64)>::new()));
        let next_lease_id = AtomicU64::new(1);
        let active_bg = Arc::clone(&active_max_tx_bits);
        let lock = Arc::new(Mutex::new(None::<Instant>));
        let closed = Arc::new(AtomicBool::new(false));
        let trip_count = Arc::new(AtomicU64::new(0));

        let inner_bg = Arc::clone(&inner);
        let lock_bg = Arc::clone(&lock);
        let closed_bg = Arc::clone(&closed);
        let trips_bg = Arc::clone(&trip_count);

        let handle = thread::Builder::new()
            .name("ohf-ptt-watchdog".into())
            .spawn(move || {
                while !closed_bg.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(50));
                    let mut tripped = false;
                    let mut tripped_max = max_tx;
                    {
                        let mut guard = lock_tolerant(&lock_bg);
                        let raw_max = f64::from_bits(active_bg.load(Ordering::SeqCst));
                        let cur_max = if raw_max.is_finite() {
                            raw_max.max(0.2)
                        } else {
                            max_tx
                        };
                        if let Some(started) = *guard {
                            if started.elapsed().as_secs_f64() >= cur_max {
                                tripped_max = cur_max;
                                *guard = None;
                                tripped = true;
                                if let Some(ref cb) = on_timeout {
                                    if catch_unwind(AssertUnwindSafe(|| cb())).is_err() {
                                        eprintln!("[WATCHDOG] on_timeout callback panicked; forcing PTT OFF anyway");
                                    }
                                }
                                if catch_unwind(AssertUnwindSafe(|| inner_bg.set_ptt(false))).is_err() {
                                    eprintln!("[WATCHDOG] PTT driver panicked while forcing PTT OFF");
                                }
                                // Increment after callback + forced unkey so observers polling
                                // `trip_count()` see the completed trip state without racing.
                                trips_bg.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                    }
                    if tripped {
                        eprintln!(
                            "[WATCHDOG] TX exceeded {:.1}s limit — FORCED PTT OFF! (trips={})",
                            tripped_max,
                            trips_bg.load(Ordering::SeqCst)
                        );
                    }
                }
            })?;

        Ok(Self {
            inner,
            max_tx_sec: max_tx,
            active_max_tx_bits,
            timeout_leases,
            next_lease_id,
            lock,
            closed,
            trip_count,
            monitor_thread: Mutex::new(Some(handle)),
        })
    }

    /// Temporarily extend the watchdog TOT (to at most `125.0` s, never below `max_tx_sec`) for a single
    /// bounded deep-SNR beacon transmission (`OHFD30`/`OHFD60`/`OHFD120`). Tracks concurrent
    /// leases so out-of-order drops always restore back to `max_tx_sec`. Non-finite inputs
    /// fall back to `max_tx_sec` so the TOT can never be disabled.
    pub fn with_extended_timeout(&self, temp_max_sec: f64) -> WatchdogTimeoutGuard {
        let clamped = if temp_max_sec.is_finite() {
            // Not `clamp(max_tx_sec, 125.0)`: that panics when the operator's `--tx-timeout`
            // exceeds 125 s. Cap the extension at 125 s, but never shorten the configured TOT.
            temp_max_sec.min(125.0).max(self.max_tx_sec)
        } else {
            self.max_tx_sec
        };
        let lease_id = self.next_lease_id.fetch_add(1, Ordering::SeqCst);
        let mut leases = lock_tolerant(&self.timeout_leases);
        leases.push((lease_id, clamped));
        let eff = leases
            .iter()
            .fold(self.max_tx_sec, |acc, &(_, v)| acc.max(v));
        self.active_max_tx_bits
            .store(eff.to_bits(), Ordering::SeqCst);
        drop(leases);
        WatchdogTimeoutGuard {
            active_max_tx_bits: Arc::clone(&self.active_max_tx_bits),
            timeout_leases: Arc::clone(&self.timeout_leases),
            base_max_tx_sec: self.max_tx_sec,
            lease_id,
        }
    }

    pub fn max_tx_sec(&self) -> f64 {
        self.max_tx_sec
    }

    pub fn trip_count(&self) -> u64 {
        self.trip_count.load(Ordering::SeqCst)
    }
}

impl PttDriver for PttWatchdog {
    fn supports_cat(&self) -> bool {
        self.inner.supports_cat()
    }

    fn set_ptt(&self, on: bool) -> Result<bool, PttError> {
        let mut guard = lock_tolerant(&self.lock);
        if on {
            *guard = Some(Instant::now());
            match self.inner.set_ptt(true) {
                Ok(ok) => {
                    if !ok {
                        *guard = None;
                    }
                    Ok(ok)
                }
                Err(e) => {
                    *guard = None;
                    let _ = self.inner.set_ptt(false);
                    Err(e)
                }
            }
        } else {
            *guard = None;
            self.inner.set_ptt(false)
        }
    }

    fn get_dial_freq_hz(&self) -> Option<f64> {
        {
            let guard = lock_tolerant(&self.lock);
            if guard.is_some() {
                return None;
            }
        }
        self.inner.get_dial_freq_hz()
    }

    fn set_dial_freq_hz(&self, freq_hz: f64) -> bool {
        {
            let guard = lock_tolerant(&self.lock);
            if guard.is_some() {
                return false;
            }
        }
        self.inner.set_dial_freq_hz(freq_hz)
    }

    fn rig_info(&self) -> (Option<i64>, Option<String>) {
        self.inner.rig_info()
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        {
            let mut guard = lock_tolerant(&self.lock);
            if guard.take().is_some() {
                let _ = self.inner.set_ptt(false);
            }
        }
        self.inner.close();
        if let Some(h) = lock_tolerant(&self.monitor_thread).take() {
            let _ = h.join();
        }
    }
}

impl Drop for PttWatchdog {
    fn drop(&mut self) {
        self.close();
    }
}

/// Rate-limited CAT dial poller shared by live backends (1 Hz, exponential backoff up to 8 s,
/// marks CAT offline after `offline_after` consecutive failed polls).
pub struct CatPoller {
    ptt: Arc<dyn PttDriver>,
    interval_sec: f64,
    max_backoff_sec: f64,
    offline_after: u32,
    state: Mutex<CatPollState>,
}

struct CatPollState {
    freq_hz: Option<f64>,
    fails: u32,
    next_poll: Instant,
}

impl CatPoller {
    pub fn new(ptt: Arc<dyn PttDriver>) -> Self {
        Self::with_params(ptt, 1.0, 8.0, 2)
    }

    pub fn with_params(
        ptt: Arc<dyn PttDriver>,
        interval_sec: f64,
        max_backoff_sec: f64,
        offline_after: u32,
    ) -> Self {
        Self {
            ptt,
            interval_sec,
            max_backoff_sec,
            offline_after: offline_after.max(1),
            state: Mutex::new(CatPollState {
                freq_hz: None,
                fails: 0,
                next_poll: Instant::now() - Duration::from_secs(1),
            }),
        }
    }

    pub fn cached_freq_hz(&self) -> Option<f64> {
        self.state.lock().unwrap().freq_hz
    }

    pub fn refresh(&self, tx_active: bool) -> Option<f64> {
        if tx_active || !self.ptt.supports_cat() {
            return self.state.lock().unwrap().freq_hz;
        }
        let Ok(mut st) = self.state.try_lock() else {
            return self.state.lock().unwrap().freq_hz;
        };
        let now = Instant::now();
        if now < st.next_poll {
            return st.freq_hz;
        }
        let cat_f = self.ptt.get_dial_freq_hz();
        if let Some(hz) = cat_f.filter(|&f| f.is_finite() && f > 0.0) {
            st.freq_hz = Some(hz);
            st.fails = 0;
            st.next_poll = now + Duration::from_secs_f64(self.interval_sec);
        } else {
            st.fails = st.fails.saturating_add(1);
            if st.fails >= self.offline_after {
                st.freq_hz = None;
            }
            let exp = 1u32 << (st.fails.saturating_sub(1).min(6));
            let backoff = (self.interval_sec * (exp as f64)).min(self.max_backoff_sec);
            st.next_poll = now + Duration::from_secs_f64(backoff);
        }
        st.freq_hz
    }

    pub fn set_freq(&self, freq_hz: f64, tx_active: bool) -> bool {
        if tx_active || !self.ptt.supports_cat() {
            return false;
        }
        let mut st = self.state.lock().unwrap();
        let ok = self.ptt.set_dial_freq_hz(freq_hz);
        if ok {
            st.freq_hz = Some(freq_hz);
            st.fails = 0;
            st.next_poll = Instant::now() + Duration::from_secs_f64(self.interval_sec.min(0.25));
        }
        ok
    }

    pub fn status(&self) -> CatStatusSnapshot {
        if !self.ptt.supports_cat() {
            return CatStatusSnapshot::default();
        }
        let live = self.state.lock().unwrap().freq_hz.is_some();
        // Report the rig's identity only while CAT is actually answering: some drivers (CI-V,
        // Kenwood) derive the name from settings, which says nothing when the radio is off.
        let (model, name) = if live { self.ptt.rig_info() } else { (None, None) };
        CatStatusSnapshot {
            cat_live: Some(live),
            cat_rig_model: model,
            cat_rig_name: name,
        }
    }
}

// ---------------------------------------------------------------------------
// Hamlib `rigctld` TCP PTT & CAT driver
// ---------------------------------------------------------------------------

fn connect_tcp_timeout(host: &str, port: u16, timeout: Duration) -> std::io::Result<TcpStream> {
    let addrs: Vec<SocketAddr> = (host, port).to_socket_addrs()?.collect();
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                let _ = s.set_read_timeout(Some(timeout));
                let _ = s.set_write_timeout(Some(timeout));
                return Ok(s);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "unable to resolve host")
    }))
}

/// Parse `(Hamlib model number, "Mfg Model")` out of `rigctld` `\dump_caps` response lines.
pub fn parse_rigctld_caps(lines: &[String]) -> (Option<i64>, Option<String>) {
    let mut model: Option<i64> = None;
    let mut name = String::new();
    let mut mfg = String::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "caps dump for model" {
                model = val.parse::<i64>().ok();
            } else if key == "model name" {
                name = val.to_owned();
            } else if key == "mfg name" {
                mfg = val.to_owned();
            }
        }
    }
    let label = match (mfg.is_empty(), name.is_empty()) {
        (true, true) => None,
        (false, true) => Some(mfg),
        (true, false) => Some(name),
        (false, false) => Some(format!("{mfg} {name}")),
    };
    (model, label)
}

struct RigctldPollConn {
    stream: Option<TcpStream>,
    buf: Vec<u8>,
    rig_model: Option<i64>,
    rig_name: Option<String>,
}

/// Hamlib `rigctld` TCP PTT (`T 1`/`T 0`) & extended-mode CAT (`+f`, `+F`, `+\dump_caps`).
pub struct RigctldPtt {
    host: String,
    port: u16,
    timeout: Duration,
    possibly_keyed: AtomicBool,
    poll: Mutex<RigctldPollConn>,
}

impl RigctldPtt {
    pub fn new(host: impl Into<String>, port: u16, timeout_sec: f64) -> Self {
        Self {
            host: host.into(),
            port,
            timeout: Duration::from_secs_f64(timeout_sec.max(0.2)),
            possibly_keyed: AtomicBool::new(false),
            poll: Mutex::new(RigctldPollConn {
                stream: None,
                buf: Vec::new(),
                rig_model: None,
                rig_name: None,
            }),
        }
    }

    fn find_rprt(buf: &[u8]) -> Option<(usize, usize, i32)> {
        let mut pos = 0usize;
        while pos < buf.len() {
            let line_start = pos;
            let nl = buf[pos..].iter().position(|&b| b == b'\n')?;
            let line_end = pos + nl;
            let line = &buf[line_start..line_end];
            let trimmed = line.strip_suffix(b"\r").unwrap_or(line);
            if let Some(rest) = trimmed.strip_prefix(b"RPRT ") {
                if let Ok(code_s) = std::str::from_utf8(rest) {
                    if let Ok(code) = code_s.trim().parse::<i32>() {
                        return Some((line_start, line_end + 1, code));
                    }
                }
            }
            pos = line_end + 1;
        }
        None
    }

    fn extended_locked(conn: &mut RigctldPollConn, cmd: &str) -> Result<Vec<String>, PttError> {
        let Some(ref mut s) = conn.stream else {
            return Err(PttError::Protocol("not connected".into()));
        };
        let wire = format!("+{cmd}\n");
        s.write_all(wire.as_bytes())?;
        let mut tmp = [0u8; 4096];
        loop {
            if let Some((start, end, code)) = Self::find_rprt(&conn.buf) {
                let block = String::from_utf8_lossy(&conn.buf[..start]).into_owned();
                conn.buf.drain(..end);
                if code != 0 {
                    return Err(PttError::Protocol(format!(
                        "rigctld returned RPRT {code} for {cmd}"
                    )));
                }
                return Ok(block
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(ToOwned::to_owned)
                    .collect());
            }
            let n = s.read(&mut tmp)?;
            if n == 0 {
                return Err(PttError::Protocol("rigctld closed connection".into()));
            }
            conn.buf.extend_from_slice(&tmp[..n]);
            if conn.buf.len() > 262_144 {
                return Err(PttError::Protocol("rigctld reply too long".into()));
            }
        }
    }

    fn connect_poll_locked(&self, conn: &mut RigctldPollConn) -> Result<(), PttError> {
        let s = connect_tcp_timeout(&self.host, self.port, self.timeout)?;
        conn.stream = Some(s);
        conn.buf.clear();
        conn.rig_model = None;
        conn.rig_name = None;
        if let Ok(lines) = Self::extended_locked(conn, "\\dump_caps") {
            let (m, n) = parse_rigctld_caps(&lines);
            conn.rig_model = m;
            conn.rig_name = n;
        }
        Ok(())
    }
}

impl PttDriver for RigctldPtt {
    fn supports_cat(&self) -> bool {
        true
    }

    fn set_ptt(&self, on: bool) -> Result<bool, PttError> {
        if on {
            self.possibly_keyed.store(true, Ordering::SeqCst);
            let mut s = connect_tcp_timeout(&self.host, self.port, self.timeout)?;
            s.write_all(b"T 1\n")?;
            let mut resp = [0u8; 128];
            let n = s.read(&mut resp)?;
            let ok = String::from_utf8_lossy(&resp[..n]).contains("RPRT 0");
            if !ok {
                self.possibly_keyed.store(false, Ordering::SeqCst);
            }
            return Ok(ok);
        }

        let attempts = if self.possibly_keyed.load(Ordering::SeqCst) {
            3
        } else {
            1
        };
        let mut last_err = None;
        for attempt in 0..attempts {
            match connect_tcp_timeout(&self.host, self.port, self.timeout).and_then(|mut s| {
                s.write_all(b"T 0\n")?;
                let mut resp = [0u8; 128];
                let n = s.read(&mut resp)?;
                Ok(String::from_utf8_lossy(&resp[..n]).contains("RPRT 0"))
            }) {
                Ok(true) => {
                    self.possibly_keyed.store(false, Ordering::SeqCst);
                    return Ok(true);
                }
                Ok(false) => {}
                Err(e) => last_err = Some(e),
            }
            if attempt + 1 < attempts {
                thread::sleep(Duration::from_millis(50));
            }
        }
        if let Some(e) = last_err {
            return Err(PttError::Io(e));
        }
        Ok(false)
    }

    fn get_dial_freq_hz(&self) -> Option<f64> {
        let mut conn = self.poll.lock().unwrap();
        for attempt in 0..2 {
            if conn.stream.is_none() && self.connect_poll_locked(&mut conn).is_err() {
                conn.stream = None;
                conn.buf.clear();
                if attempt == 0 {
                    continue;
                }
                break;
            }
            match Self::extended_locked(&mut conn, "f") {
                Ok(lines) => {
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("frequency") {
                                if let Ok(hz) = v.trim().parse::<f64>() {
                                    return if hz > 0.0 { Some(hz) } else { None };
                                }
                            }
                        }
                    }
                    return None;
                }
                Err(_) => {
                    conn.stream = None;
                    conn.buf.clear();
                }
            }
        }
        conn.rig_model = None;
        conn.rig_name = None;
        None
    }

    fn set_dial_freq_hz(&self, freq_hz: f64) -> bool {
        let hz_int = freq_hz.round() as i64;
        if !(100_000..=1_500_000_000).contains(&hz_int) {
            return false;
        }
        let mut conn = self.poll.lock().unwrap();
        let cmd = format!("F {hz_int}");
        for attempt in 0..2 {
            if conn.stream.is_none() && self.connect_poll_locked(&mut conn).is_err() {
                conn.stream = None;
                conn.buf.clear();
                if attempt == 0 {
                    continue;
                }
                break;
            }
            match Self::extended_locked(&mut conn, &cmd) {
                Ok(_) => return true,
                Err(_) => {
                    conn.stream = None;
                    conn.buf.clear();
                }
            }
        }
        false
    }

    fn rig_info(&self) -> (Option<i64>, Option<String>) {
        let conn = self.poll.lock().unwrap();
        (conn.rig_model, conn.rig_name.clone())
    }

    fn close(&self) {
        if self.possibly_keyed.load(Ordering::SeqCst) {
            let _ = self.set_ptt(false);
        }
        let mut conn = self.poll.lock().unwrap();
        conn.stream = None;
        conn.buf.clear();
    }
}

// ---------------------------------------------------------------------------
// FLRIG XML-RPC PTT & CAT driver (zero external HTTP dependencies)
// ---------------------------------------------------------------------------

pub struct FlrigPtt {
    host: String,
    port: u16,
    timeout: Duration,
    possibly_keyed: AtomicBool,
    rig_name: Mutex<Option<String>>,
    /// `rig.get_xcvr` got an answer (or gave up): don't ask again until the link drops.
    rig_probed: AtomicBool,
    /// Failed `rig.get_xcvr` calls (timeouts, HTTP errors) since the link came up.
    rig_probe_failures: std::sync::atomic::AtomicU8,
}

/// Give up on `rig.get_xcvr` after this many failed calls, so a FLRIG that hangs on it costs at
/// most a few poll timeouts per connection.
const FLRIG_XCVR_MAX_TRIES: u8 = 3;

impl FlrigPtt {
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            timeout: Duration::from_millis(1500),
            possibly_keyed: AtomicBool::new(false),
            rig_name: Mutex::new(None),
            rig_probed: AtomicBool::new(false),
            rig_probe_failures: std::sync::atomic::AtomicU8::new(0),
        }
    }

    fn xmlrpc_call(&self, method: &str, params_xml: &str) -> Result<String, PttError> {
        let body = format!(
            "<?xml version=\"1.0\"?><methodCall><methodName>{method}</methodName><params>{params_xml}</params></methodCall>"
        );
        let req = format!(
            "POST /RPC2 HTTP/1.1\r\nHost: {}:{}\r\nContent-Type: text/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            self.host,
            self.port,
            body.len(),
            body
        );
        let mut s = connect_tcp_timeout(&self.host, self.port, self.timeout)?;
        s.write_all(req.as_bytes())?;
        let mut resp = Vec::new();
        let mut chunk = [0u8; 2048];
        while let Ok(n) = s.read(&mut chunk) {
            if n == 0 {
                break;
            }
            resp.extend_from_slice(&chunk[..n]);
            if resp.len() > 65_536 {
                break;
            }
        }
        let text = String::from_utf8_lossy(&resp).into_owned();
        if !text.starts_with("HTTP/1.") {
            return Err(PttError::Protocol("invalid FLRIG HTTP response".into()));
        }
        let status_line = text.lines().next().unwrap_or("");
        if !status_line.contains(" 200 ") {
            return Err(PttError::Protocol(format!(
                "FLRIG HTTP error: {status_line}"
            )));
        }
        Ok(text)
    }

    fn extract_xml_value(resp: &str) -> Option<String> {
        for tag in ["string", "double", "i4", "int", "value"] {
            let open = format!("<{tag}>");
            let close = format!("</{tag}>");
            if let Some(s) = resp.find(&open) {
                let start = s + open.len();
                if let Some(e) = resp[start..].find(&close) {
                    let inner = resp[start..start + e].trim();
                    if !inner.starts_with('<') {
                        return Some(inner.to_owned());
                    }
                }
            }
        }
        None
    }

    /// The transceiver name in a `rig.get_xcvr` reply: `None` for a fault, an empty or numeric
    /// value, or a non-string type.
    pub(crate) fn extract_xml_string(resp: &str) -> Option<String> {
        if resp.contains("<fault>") {
            return None;
        }
        for tag in ["string", "value"] {
            let open = format!("<{tag}>");
            let close = format!("</{tag}>");
            if let Some(s) = resp.find(&open) {
                let start = s + open.len();
                if let Some(e) = resp[start..].find(&close) {
                    let inner = resp[start..start + e].trim();
                    if !inner.is_empty()
                        && !inner.starts_with('<')
                        && !inner.chars().all(|c| c.is_ascii_digit())
                    {
                        return Some(inner.to_owned());
                    }
                }
            }
        }
        None
    }

    fn probe_rig_name_once(&self) {
        if self.rig_probed.load(Ordering::Relaxed) {
            return;
        }
        match self.xmlrpc_call("rig.get_xcvr", "") {
            Ok(resp) => {
                // An answer, even a fault (older FLRIG without get_xcvr), settles it.
                *self.rig_name.lock().unwrap() = Self::extract_xml_string(&resp);
                self.rig_probed.store(true, Ordering::Relaxed);
            }
            Err(_) => {
                let tries = self.rig_probe_failures.fetch_add(1, Ordering::Relaxed) + 1;
                if tries >= FLRIG_XCVR_MAX_TRIES {
                    self.rig_probed.store(true, Ordering::Relaxed);
                }
            }
        }
    }
}

impl PttDriver for FlrigPtt {
    fn supports_cat(&self) -> bool {
        true
    }

    fn set_ptt(&self, on: bool) -> Result<bool, PttError> {
        if on {
            self.possibly_keyed.store(true, Ordering::SeqCst);
            let res = self.xmlrpc_call("rig.set_ptt", "<param><value><i4>1</i4></value></param>");
            if res.is_err() {
                self.possibly_keyed.store(false, Ordering::SeqCst);
            }
            return res.map(|_| true);
        }
        let attempts = if self.possibly_keyed.load(Ordering::SeqCst) {
            3
        } else {
            1
        };
        let mut last_err = None;
        for attempt in 0..attempts {
            match self.xmlrpc_call("rig.set_ptt", "<param><value><i4>0</i4></value></param>") {
                Ok(_) => {
                    self.possibly_keyed.store(false, Ordering::SeqCst);
                    return Ok(true);
                }
                Err(e) => last_err = Some(e),
            }
            if attempt + 1 < attempts {
                thread::sleep(Duration::from_millis(50));
            }
        }
        Err(last_err.unwrap_or_else(|| PttError::Protocol("FLRIG unkey failed".into())))
    }

    fn get_dial_freq_hz(&self) -> Option<f64> {
        let Ok(resp) = self.xmlrpc_call("rig.get_vfo", "") else {
            // Ask for the rig name again once FLRIG answers (the operator may have switched rigs).
            // The old name stays until then; CatPoller hides it while CAT is offline.
            self.rig_probed.store(false, Ordering::Relaxed);
            self.rig_probe_failures.store(0, Ordering::Relaxed);
            return None;
        };
        let val_s = Self::extract_xml_value(&resp)?;
        let hz = val_s.parse::<f64>().ok()?;
        if hz.is_finite() && hz > 0.0 {
            self.probe_rig_name_once();
            Some(hz)
        } else {
            None
        }
    }

    fn rig_info(&self) -> (Option<i64>, Option<String>) {
        (None, self.rig_name.lock().unwrap().clone())
    }

    fn set_dial_freq_hz(&self, freq_hz: f64) -> bool {
        let f = freq_hz.round();
        if !f.is_finite() || !(100_000.0..=1_500_000_000.0).contains(&f) {
            return false;
        }
        let param = format!("<param><value><double>{f:.1}</double></value></param>");
        self.xmlrpc_call("rig.set_vfo", &param).is_ok()
    }

    fn close(&self) {
        if self.possibly_keyed.load(Ordering::SeqCst) {
            let _ = self.set_ptt(false);
        }
    }
}

// ---------------------------------------------------------------------------
// Serial helpers & hardware RTS/DTR PTT
// ---------------------------------------------------------------------------

fn open_serial_lines_low(port: &str, baud: u32, timeout_ms: u64) -> Result<Box<dyn SerialPort>, PttError> {
    let mut ser = serialport::new(port, baud)
        .timeout(Duration::from_millis(timeout_ms))
        .flow_control(serialport::FlowControl::None)
        .open()?;
    let _ = ser.write_data_terminal_ready(false);
    let _ = ser.write_request_to_send(false);
    Ok(ser)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerialPin {
    Rts,
    Dtr,
}

/// Hardware RTS or DTR serial-pin PTT (Digirig, SCU-17, COMx).
pub struct SerialPtt {
    line: SerialPin,
    port: Mutex<Option<Box<dyn SerialPort>>>,
}

impl SerialPtt {
    pub fn open(port: &str, line: SerialPin) -> Result<Self, PttError> {
        let ser = open_serial_lines_low(port, 9600, 50)?;
        Ok(Self {
            line,
            port: Mutex::new(Some(ser)),
        })
    }
}

impl PttDriver for SerialPtt {
    fn set_ptt(&self, on: bool) -> Result<bool, PttError> {
        let mut guard = self.port.lock().unwrap();
        let Some(ref mut ser) = *guard else {
            return Ok(false);
        };
        match self.line {
            SerialPin::Rts => ser.write_request_to_send(on)?,
            SerialPin::Dtr => ser.write_data_terminal_ready(on)?,
        }
        Ok(true)
    }

    fn close(&self) {
        let _ = self.set_ptt(false);
        *self.port.lock().unwrap() = None;
    }
}

// ---------------------------------------------------------------------------
// Icom CI-V Serial PTT & CAT driver
// ---------------------------------------------------------------------------

/// Encode frequency in Hz into Icom CI-V 5-byte LSB-first BCD (`100 kHz .. 1.5 GHz`).
pub fn encode_civ_bcd_freq(freq_hz: f64) -> Result<[u8; 5], PttError> {
    let hz = freq_hz.round() as i64;
    if !(100_000..=1_500_000_000).contains(&hz) {
        return Err(PttError::InvalidConfig(format!(
            "CI-V frequency out of range: {freq_hz}"
        )));
    }
    let mut out = [0u8; 5];
    let mut rem = hz as u64;
    for byte in &mut out {
        let lo = (rem % 10) as u8;
        rem /= 10;
        let hi = (rem % 10) as u8;
        rem /= 10;
        *byte = (hi << 4) | lo;
    }
    Ok(out)
}

/// Decode Icom CI-V 5-byte LSB-first BCD into Hz.
pub fn decode_civ_bcd_freq(bcd: &[u8; 5]) -> Option<f64> {
    let mut hz: u64 = 0;
    let mut mul: u64 = 1;
    for &byte in bcd {
        let lo = (byte & 0x0F) as u64;
        let hi = ((byte >> 4) & 0x0F) as u64;
        if lo > 9 || hi > 9 {
            return None;
        }
        hz += lo * mul + hi * (mul * 10);
        mul *= 100;
    }
    if hz > 0 {
        Some(hz as f64)
    } else {
        None
    }
}

pub struct CivPtt {
    rig_addr: u8,
    pc_addr: u8,
    ser: Mutex<Option<Box<dyn SerialPort>>>,
}

impl CivPtt {
    pub fn open(port: &str, baud: u32, rig_addr: u8, pc_addr: u8) -> Result<Self, PttError> {
        let ser = open_serial_lines_low(port, baud, 40)?;
        Ok(Self {
            rig_addr,
            pc_addr,
            ser: Mutex::new(Some(ser)),
        })
    }

    fn send_civ_once(
        ser: &mut dyn SerialPort,
        frame: &[u8],
        ack: &[u8],
        timeout: Duration,
    ) -> bool {
        let _ = ser.clear(serialport::ClearBuffer::Input);
        if ser.write_all(frame).is_err() {
            return false;
        }
        let _ = ser.flush();
        let deadline = Instant::now() + timeout;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 64];
        while Instant::now() < deadline {
            match ser.read(&mut tmp) {
                Ok(n) if n > 0 => {
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(ack.len()).any(|w| w == ack) {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }
}

impl PttDriver for CivPtt {
    fn supports_cat(&self) -> bool {
        true
    }

    fn set_ptt(&self, on: bool) -> Result<bool, PttError> {
        let frame = [
            0xFE,
            0xFE,
            self.rig_addr,
            self.pc_addr,
            0x1C,
            0x00,
            if on { 0x01 } else { 0x00 },
            0xFD,
        ];
        let ack = [0xFE, 0xFE, self.pc_addr, self.rig_addr, 0xFB, 0xFD];
        let attempts = if on { 1 } else { 3 };
        let timeout = Duration::from_millis(if on { 250 } else { 150 });
        for _ in 0..attempts {
            let ok = {
                let mut guard = self.ser.lock().unwrap();
                match guard.as_deref_mut() {
                    Some(ser) => Self::send_civ_once(ser, &frame, &ack, timeout),
                    None => false,
                }
            };
            if ok {
                return Ok(true);
            }
            if !on {
                thread::sleep(Duration::from_millis(30));
            }
        }
        Ok(false)
    }

    fn get_dial_freq_hz(&self) -> Option<f64> {
        let mut guard = self.ser.lock().unwrap();
        let ser = guard.as_deref_mut()?;
        let req = [0xFE, 0xFE, self.rig_addr, self.pc_addr, 0x03, 0xFD];
        let prefix = [0xFE, 0xFE, self.pc_addr, self.rig_addr, 0x03];
        let _ = ser.clear(serialport::ClearBuffer::Input);
        ser.write_all(&req).ok()?;
        let _ = ser.flush();
        let deadline = Instant::now() + Duration::from_millis(200);
        let mut buf = Vec::new();
        let mut tmp = [0u8; 64];
        while Instant::now() < deadline {
            if let Ok(n) = ser.read(&mut tmp) {
                if n > 0 {
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(prefix.len()).position(|w| w == prefix) {
                        if buf.len() >= pos + 11 && buf[pos + 10] == 0xFD {
                            let bcd: [u8; 5] = buf[pos + 5..pos + 10].try_into().ok()?;
                            return decode_civ_bcd_freq(&bcd);
                        }
                    }
                }
            }
        }
        None
    }

    fn set_dial_freq_hz(&self, freq_hz: f64) -> bool {
        let Ok(bcd) = encode_civ_bcd_freq(freq_hz) else {
            return false;
        };
        let mut frame = [0u8; 11];
        frame[0..5].copy_from_slice(&[0xFE, 0xFE, self.rig_addr, self.pc_addr, 0x05]);
        frame[5..10].copy_from_slice(&bcd);
        frame[10] = 0xFD;
        let ack = [0xFE, 0xFE, self.pc_addr, self.rig_addr, 0xFB, 0xFD];
        let mut guard = self.ser.lock().unwrap();
        match guard.as_deref_mut() {
            Some(ser) => Self::send_civ_once(ser, &frame, &ack, Duration::from_millis(350)),
            None => false,
        }
    }

    fn rig_info(&self) -> (Option<i64>, Option<String>) {
        (None, Some(civ_addr_rig_name(self.rig_addr)))
    }

    fn close(&self) {
        let _ = self.set_ptt(false);
        *self.ser.lock().unwrap() = None;
    }
}

/// Map common Icom CI-V default transceiver addresses to a descriptive rig label for telemetry.
pub fn civ_addr_rig_name(rig_addr: u8) -> String {
    match rig_addr {
        0x94 => "Icom IC-7300 (CI-V 0x94)".to_owned(),
        0xA4 => "Icom IC-705 (CI-V 0xA4)".to_owned(),
        0x98 => "Icom IC-7610 (CI-V 0x98)".to_owned(),
        0x88 => "Icom IC-7100 (CI-V 0x88)".to_owned(),
        0x70 => "Icom IC-7000 (CI-V 0x70)".to_owned(),
        0x76 => "Icom IC-7200 (CI-V 0x76)".to_owned(),
        0x7A => "Icom IC-7600 (CI-V 0x7A)".to_owned(),
        0x8E => "Icom IC-7850/7851 (CI-V 0x8E)".to_owned(),
        0x96 => "Icom IC-R8600 (CI-V 0x96)".to_owned(),
        0xA2 => "Icom IC-9700 (CI-V 0xA2)".to_owned(),
        other => format!("Icom CI-V (0x{other:02X})"),
    }
}

// ---------------------------------------------------------------------------
// Kenwood / Flex SmartSDR / Elecraft CAT + optional split RTS/DTR PTT
// ---------------------------------------------------------------------------

pub fn format_kenwood_fa_set(freq_hz: f64) -> Result<Vec<u8>, PttError> {
    let hz = freq_hz.round() as i64;
    if !(100_000..=1_500_000_000).contains(&hz) {
        return Err(PttError::InvalidConfig(format!(
            "Kenwood FA frequency out of range: {freq_hz}"
        )));
    }
    Ok(format!("FA{hz:011};").into_bytes())
}

pub fn parse_kenwood_fa_response(text: &str) -> Option<f64> {
    let mut search_end = text.len();
    while let Some(idx) = text[..search_end].rfind("FA") {
        if let Some(rel_end) = text[idx + 2..].find(';') {
            let digits = text[idx + 2..idx + 2 + rel_end].trim();
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(val) = digits.parse::<u64>() {
                    if val > 0 {
                        return Some(val as f64);
                    }
                }
            }
        }
        search_end = idx;
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KenwoodPttMode {
    Cat,
    Rts,
    Dtr,
}

pub struct KenwoodCatPtt {
    port_name: String,
    ptt_mode: KenwoodPttMode,
    cat_ser: Mutex<Option<Box<dyn SerialPort>>>,
    ptt_ser: Mutex<Option<Box<dyn SerialPort>>>,
}

impl KenwoodCatPtt {
    pub fn open(
        port: &str,
        baud: u32,
        ptt_mode: KenwoodPttMode,
        ptt_port: &str,
    ) -> Result<Self, PttError> {
        let cat = open_serial_lines_low(port, baud, 80)?;
        let ptt_port_trimmed = ptt_port.trim();
        let split_ptt = if matches!(ptt_mode, KenwoodPttMode::Rts | KenwoodPttMode::Dtr)
            && !ptt_port_trimmed.is_empty()
            && ptt_port_trimmed != port
        {
            Some(open_serial_lines_low(ptt_port_trimmed, 9600, 50)?)
        } else {
            None
        };
        Ok(Self {
            port_name: port.to_owned(),
            ptt_mode,
            cat_ser: Mutex::new(Some(cat)),
            ptt_ser: Mutex::new(split_ptt),
        })
    }

    fn set_line(ser: &mut dyn SerialPort, mode: KenwoodPttMode, on: bool) -> Result<bool, PttError> {
        match mode {
            KenwoodPttMode::Rts => ser.write_request_to_send(on)?,
            KenwoodPttMode::Dtr => ser.write_data_terminal_ready(on)?,
            KenwoodPttMode::Cat => return Ok(false),
        }
        Ok(true)
    }
}

impl PttDriver for KenwoodCatPtt {
    fn supports_cat(&self) -> bool {
        true
    }

    fn rig_info(&self) -> (Option<i64>, Option<String>) {
        (None, Some(format!("Kenwood/Flex CAT ({})", self.port_name)))
    }

    fn set_ptt(&self, on: bool) -> Result<bool, PttError> {
        if matches!(self.ptt_mode, KenwoodPttMode::Rts | KenwoodPttMode::Dtr) {
            let mut ptt_g = self.ptt_ser.lock().unwrap();
            if let Some(ref mut s) = *ptt_g {
                return Self::set_line(s.as_mut(), self.ptt_mode, on);
            }
            drop(ptt_g);
            let mut cat_g = self.cat_ser.lock().unwrap();
            return match cat_g.as_deref_mut() {
                Some(s) => Self::set_line(s, self.ptt_mode, on),
                None => Ok(false),
            };
        }
        let cmd: &[u8] = if on { b"TX;" } else { b"RX;" };
        let attempts = if on { 1 } else { 2 };
        for _ in 0..attempts {
            let res = {
                let mut cat_g = self.cat_ser.lock().unwrap();
                match cat_g.as_deref_mut() {
                    Some(s) => s.write_all(cmd).and_then(|_| s.flush()),
                    None => Ok(()),
                }
            };
            if res.is_ok() {
                if on {
                    return Ok(true);
                }
                thread::sleep(Duration::from_millis(20));
            } else if on {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn get_dial_freq_hz(&self) -> Option<f64> {
        let mut cat_g = self.cat_ser.lock().unwrap();
        let ser = cat_g.as_deref_mut()?;
        let _ = ser.clear(serialport::ClearBuffer::Input);
        ser.write_all(b"FA;").ok()?;
        let _ = ser.flush();
        let deadline = Instant::now() + Duration::from_millis(250);
        let mut buf = Vec::new();
        let mut tmp = [0u8; 64];
        while Instant::now() < deadline {
            if let Ok(n) = ser.read(&mut tmp) {
                if n > 0 {
                    buf.extend_from_slice(&tmp[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    if let Some(hz) = parse_kenwood_fa_response(&text) {
                        return Some(hz);
                    }
                }
            }
        }
        None
    }

    fn set_dial_freq_hz(&self, freq_hz: f64) -> bool {
        let Ok(cmd) = format_kenwood_fa_set(freq_hz) else {
            return false;
        };
        let mut cat_g = self.cat_ser.lock().unwrap();
        let Some(ser) = cat_g.as_deref_mut() else {
            return false;
        };
        let _ = ser.clear(serialport::ClearBuffer::Input);
        ser.write_all(&cmd).is_ok() && ser.flush().is_ok()
    }

    fn close(&self) {
        let _ = self.set_ptt(false);
        if let Some(mut s) = self.ptt_ser.lock().unwrap().take() {
            let _ = s.write_request_to_send(false);
            let _ = s.write_data_terminal_ready(false);
        }
        if let Some(mut s) = self.cat_ser.lock().unwrap().take() {
            let _ = s.write_request_to_send(false);
            let _ = s.write_data_terminal_ready(false);
        }
    }
}

/// Enumerate available serial COM / `/dev/tty*` ports matching `ohf_proto::SerialPortInfo`.
pub fn list_serial_ports() -> Vec<SerialPortInfo> {
    let Ok(ports) = serialport::available_ports() else {
        return Vec::new();
    };
    ports
        .into_iter()
        .map(|p| {
            let (description, vid, pid) = match p.port_type {
                SerialPortType::UsbPort(u) => {
                    let desc = match (u.manufacturer, u.product) {
                        (Some(m), Some(prod)) if !prod.is_empty() => format!("{m} {prod}"),
                        (_, Some(prod)) if !prod.is_empty() => prod,
                        (Some(m), _) if !m.is_empty() => m,
                        _ => "USB Serial".to_owned(),
                    };
                    (desc, Some(u.vid), Some(u.pid))
                }
                SerialPortType::BluetoothPort => ("Bluetooth Serial".to_owned(), None, None),
                SerialPortType::PciPort => ("PCI Serial".to_owned(), None, None),
                SerialPortType::Unknown => (String::new(), None, None),
            };
            SerialPortInfo {
                port: p.port_name,
                description,
                vid,
                pid,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flrig_xcvr_reply_parsing_rejects_faults_numbers_and_non_strings() {
        let wrap = |v: &str| {
            format!("<?xml version=\"1.0\"?><methodResponse><params><param><value>{v}</value></param></params></methodResponse>")
        };
        assert_eq!(
            FlrigPtt::extract_xml_string(&wrap("<string>Yaesu FT-710</string>")).as_deref(),
            Some("Yaesu FT-710")
        );
        // XML-RPC's default type is string, so a bare value counts.
        assert_eq!(
            FlrigPtt::extract_xml_string(&wrap("IC-7300")).as_deref(),
            Some("IC-7300")
        );
        assert_eq!(FlrigPtt::extract_xml_string(&wrap("<i4>0</i4>")), None);
        assert_eq!(FlrigPtt::extract_xml_string(&wrap("<string>14070000</string>")), None);
        assert_eq!(FlrigPtt::extract_xml_string(&wrap("<string>  </string>")), None);
        let fault = "<?xml version=\"1.0\"?><methodResponse><fault><value><struct><member><name>faultString</name><value><string>rig.get_xcvr: unknown method</string></value></member></struct></value></fault></methodResponse>";
        assert_eq!(FlrigPtt::extract_xml_string(fault), None);
    }

    #[test]
    fn parse_rigctld_caps_handles_full_partial_dummy_and_malformed() {
        let full: Vec<String> = [
            "Caps dump for model: 3073",
            "Model name:\tIC-7300",
            "Mfg name:\tIcom",
            "Backend version:\t20230101.0",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(parse_rigctld_caps(&full), (Some(3073), Some("Icom IC-7300".into())));

        // Dummy model 1 with model name only
        let dummy: Vec<String> = [
            "Caps dump for model: 1",
            "Model name: Dummy",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let (model, label) = parse_rigctld_caps(&dummy);
        assert_eq!(model, Some(1));
        assert!(HAMLIB_DUMMY_MODELS.contains(&model.unwrap()));
        assert_eq!(label, Some("Dummy".into()));

        // Mfg only + malformed model number
        let partial: Vec<String> = [
            "Caps dump for model: notanumber",
            "Mfg name: Elecraft",
            "line without colon",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(parse_rigctld_caps(&partial), (None, Some("Elecraft".into())));

        // Empty
        assert_eq!(parse_rigctld_caps(&[]), (None, None));
    }

    #[test]
    fn civ_bcd_freq_roundtrip_boundaries_and_invalid_inputs() {
        // Known Icom CI-V byte layout for 14.115000 MHz (0014115000 Hz):
        // LSB-first BCD pairs: 00, 50, 11, 14, 00
        let bcd_20m = encode_civ_bcd_freq(14_115_000.0).unwrap();
        assert_eq!(bcd_20m, [0x00, 0x50, 0x11, 0x14, 0x00]);
        assert_eq!(decode_civ_bcd_freq(&bcd_20m), Some(14_115_000.0));

        for hz in [
            100_000.0,
            1_842_000.0,
            3_581_000.0,
            5_330_500.0,
            7_088_000.0,
            14_115_000.0,
            50_320_000.0,
            144_390_000.0,
            1_500_000_000.0,
        ] {
            let bcd = encode_civ_bcd_freq(hz).unwrap_or_else(|e| panic!("{hz}: {e}"));
            assert_eq!(decode_civ_bcd_freq(&bcd), Some(hz), "round-trip failed for {hz}");
        }

        // Out-of-range / non-finite rejected
        for bad in [0.0, -7_000_000.0, 99_999.0, 1_500_000_001.0, f64::NAN, f64::INFINITY] {
            assert!(encode_civ_bcd_freq(bad).is_err(), "expected error for {bad}");
        }

        // Invalid BCD nibbles (>9) and all-zero rejected on decode
        assert_eq!(decode_civ_bcd_freq(&[0x00, 0x00, 0x00, 0x00, 0x00]), None);
        assert_eq!(decode_civ_bcd_freq(&[0x0A, 0x50, 0x11, 0x14, 0x00]), None);
        assert_eq!(decode_civ_bcd_freq(&[0x00, 0xF0, 0x11, 0x14, 0x00]), None);
    }

    #[test]
    fn kenwood_fa_format_and_parse_roundtrip_and_edge_cases() {
        assert_eq!(
            format_kenwood_fa_set(14_115_000.0).unwrap(),
            b"FA00014115000;"
        );
        for hz in [100_000.0, 3_581_000.0, 5_330_500.0, 7_088_000.0, 1_500_000_000.0] {
            let cmd = format_kenwood_fa_set(hz).unwrap();
            let text = std::str::from_utf8(&cmd).unwrap();
            assert_eq!(parse_kenwood_fa_response(text), Some(hz));
        }

        // Multiple responses in buffer -> returns the latest valid FA frame
        assert_eq!(
            parse_kenwood_fa_response("FA00007088000;AI0;FA00014115000;"),
            Some(14_115_000.0)
        );
        // Trailing incomplete/malformed FA -> falls back to earlier valid FA
        assert_eq!(
            parse_kenwood_fa_response("FA00007088000;FA00000000000;FA123"),
            Some(7_088_000.0)
        );
        // Zero, non-digit, unterminated, or absent -> None
        assert_eq!(parse_kenwood_fa_response("FA00000000000;"), None);
        assert_eq!(parse_kenwood_fa_response("FA0001411500X;"), None);
        assert_eq!(parse_kenwood_fa_response("FA00014115000"), None);
        assert_eq!(parse_kenwood_fa_response("IF00014115000;"), None);

        // Out-of-range rejected on format
        for bad in [0.0, 99_999.0, 1_500_000_001.0, f64::NAN] {
            assert!(format_kenwood_fa_set(bad).is_err(), "expected error for {bad}");
        }
    }

    #[test]
    fn watchdog_extended_timeout_handles_nan_and_out_of_order_drops() {
        let wd = PttWatchdog::new(Arc::new(VoxPtt), 25.0, None).unwrap();
        // NaN / Inf must never disable the TOT.
        {
            let _g_nan = wd.with_extended_timeout(f64::NAN);
            let cur = f64::from_bits(wd.active_max_tx_bits.load(Ordering::SeqCst));
            assert_eq!(cur, 25.0);
        }
        {
            let _g_inf = wd.with_extended_timeout(f64::INFINITY);
            let cur = f64::from_bits(wd.active_max_tx_bits.load(Ordering::SeqCst));
            assert_eq!(cur, 25.0);
        }
        // Out-of-order release: OHFD120 (115s) starts first, OHFD30 (35s) starts second,
        // OHFD120 drops first, OHFD30 drops second -> MUST restore to 25.0s, never stick at 115s.
        let g120 = wd.with_extended_timeout(115.0);
        let g30 = wd.with_extended_timeout(35.0);
        assert_eq!(
            f64::from_bits(wd.active_max_tx_bits.load(Ordering::SeqCst)),
            115.0
        );
        drop(g120);
        assert_eq!(
            f64::from_bits(wd.active_max_tx_bits.load(Ordering::SeqCst)),
            35.0
        );
        drop(g30);
        assert_eq!(
            f64::from_bits(wd.active_max_tx_bits.load(Ordering::SeqCst)),
            25.0
        );
        wd.close();
    }

    /// Deep-SNR review: an operator `--tx-timeout` above 125 s must not panic (`f64::clamp`
    /// with min > max) and must not be shortened by an OHFD beacon lease.
    #[test]
    fn watchdog_extended_timeout_with_tot_above_125s_keeps_configured_tot() {
        let wd = PttWatchdog::new(Arc::new(VoxPtt), 180.0, None).unwrap();
        {
            let _g = wd.with_extended_timeout(40.0);
            assert_eq!(f64::from_bits(wd.active_max_tx_bits.load(Ordering::SeqCst)), 180.0);
        }
        {
            let _g = wd.with_extended_timeout(300.0);
            assert_eq!(f64::from_bits(wd.active_max_tx_bits.load(Ordering::SeqCst)), 180.0);
        }
        assert_eq!(f64::from_bits(wd.active_max_tx_bits.load(Ordering::SeqCst)), 180.0);
        wd.close();
    }
}
