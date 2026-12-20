//! Wire-compatible UDP 48 kHz burst audio backend (`UdpAudioBackend`) for live two-daemon
//! Rust <-> Rust and Rust <-> Python integration testing.
//!
//! Packet wire format (identical to `modem/open_hf_l2/rig_io.py`):
//! - 6-byte big-endian header: `msg_id: u16`, `chunk_idx: u16`, `total_chunks: u16`
//! - Body: up to `8192` bytes of little-endian 16-bit signed mono PCM at 48 kHz
//!   (<= macOS's default 9216-byte `net.inet.udp.maxdgram` limit; receiver accepts any chunk size)

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use num_complex::Complex64;
use ohf_l2::{ContinuousTxResult, L2RigBackend, RxBurstPacket};
use ohf_phy::DecodeMode;
use ohf_proto::{AUDIO_FS_HZ, USB_CARRIER_HZ};

use crate::AudioTapFn;

/// Keep each UDP datagram below macOS's default `net.inet.udp.maxdgram` (9216 bytes).
const UDP_CHUNK_BYTES: usize = 8_192;

/// Raise UDP socket buffers to 2 MiB on Windows (where the default `SO_RCVBUF` is only 64 KiB,
/// smaller than a single 2.66 s `G0` burst of ~256 KiB).
#[cfg(windows)]
fn tune_udp_socket_buffers(sock: &UdpSocket) {
    use std::os::windows::io::AsRawSocket;
    const SOL_SOCKET: i32 = 0xffff;
    const SO_SNDBUF: i32 = 0x1001;
    const SO_RCVBUF: i32 = 0x1002;
    #[link(name = "ws2_32")]
    extern "system" {
        fn setsockopt(s: usize, level: i32, optname: i32, optval: *const i8, optlen: i32) -> i32;
    }
    let sz: i32 = 2 * 1024 * 1024;
    let raw = sock.as_raw_socket() as usize;
    unsafe {
        let _ = setsockopt(raw, SOL_SOCKET, SO_RCVBUF, (&sz as *const i32).cast::<i8>(), 4);
        let _ = setsockopt(raw, SOL_SOCKET, SO_SNDBUF, (&sz as *const i32).cast::<i8>(), 4);
    }
}

#[cfg(not(windows))]
fn tune_udp_socket_buffers(_sock: &UdpSocket) {}

struct UdpRxQueue {
    queue: Mutex<VecDeque<RxBurstPacket>>,
    cv: Condvar,
}

impl UdpRxQueue {
    fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
        }
    }

    fn push(&self, pkt: RxBurstPacket) {
        let mut q = self.queue.lock().unwrap();
        if q.len() >= 32 {
            q.pop_front();
        }
        q.push_back(pkt);
        self.cv.notify_one();
    }

    fn pop_timeout(&self, timeout: Duration) -> Option<RxBurstPacket> {
        let mut q = self.queue.lock().unwrap();
        if let Some(p) = q.pop_front() {
            return Some(p);
        }
        let (mut q, _) = self.cv.wait_timeout(q, timeout).unwrap();
        q.pop_front()
    }
}

pub struct UdpAudioBackend {
    sock: Arc<UdpSocket>,
    peer_addr: String,
    rx_q: Arc<UdpRxQueue>,
    closed: Arc<AtomicBool>,
    tx_id: AtomicU16,
    tx_gain_bits: AtomicU64,
    manual_freq_hz: Mutex<Option<f64>>,
    tx_inhibit: AtomicBool,
    tx_stopped: AtomicBool,
    tx_active: AtomicBool,
    tx_abort: AtomicBool,
    last_tx_aborted: AtomicBool,
    last_tx_keyed: AtomicBool,
    on_audio_tap: Arc<Mutex<Option<AudioTapFn>>>,
    rx_thread: Mutex<Option<JoinHandle<()>>>,
}

impl UdpAudioBackend {
    pub fn bind(bind_addr: &str, peer_addr: &str) -> std::io::Result<Self> {
        let sock = UdpSocket::bind(bind_addr)?;
        tune_udp_socket_buffers(&sock);
        sock.set_read_timeout(Some(Duration::from_millis(200)))?;
        let sock = Arc::new(sock);
        let rx_q = Arc::new(UdpRxQueue::new());
        let closed = Arc::new(AtomicBool::new(false));
        let on_audio_tap: Arc<Mutex<Option<AudioTapFn>>> = Arc::new(Mutex::new(None));

        let sock_bg = Arc::clone(&sock);
        let rx_q_bg = Arc::clone(&rx_q);
        let closed_bg = Arc::clone(&closed);
        let tap_bg = Arc::clone(&on_audio_tap);

        let rx_thread = thread::Builder::new()
            .name("ohf-udp-rx".into())
            .spawn(move || {
                let mut assemblies: HashMap<u16, (u16, BTreeMap<u16, Vec<u8>>)> = HashMap::new();
                let mut buf = vec![0u8; 65_535];
                while !closed_bg.load(Ordering::Relaxed) {
                    let n = match sock_bg.recv(&mut buf) {
                        Ok(n) => n,
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock
                                    | std::io::ErrorKind::TimedOut
                                    | std::io::ErrorKind::ConnectionReset
                                    | std::io::ErrorKind::Interrupted
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => break,
                    };
                    if n < 6 {
                        continue;
                    }
                    let msg_id = u16::from_be_bytes([buf[0], buf[1]]);
                    let idx = u16::from_be_bytes([buf[2], buf[3]]);
                    let total = u16::from_be_bytes([buf[4], buf[5]]);
                    if total == 0 || idx >= total {
                        continue;
                    }
                    let entry = assemblies
                        .entry(msg_id)
                        .or_insert_with(|| (total, BTreeMap::new()));
                    entry.0 = total;
                    entry.1.insert(idx, buf[6..n].to_vec());
                    if entry.1.len() == (total as usize) {
                        let (_, parts) = assemblies.remove(&msg_id).unwrap();
                        let mut pcm = Vec::new();
                        for i in 0..total {
                            if let Some(chunk) = parts.get(&i) {
                                pcm.extend_from_slice(chunk);
                            }
                        }
                        let samples: Vec<f64> = pcm
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|&b| (i16::from_le_bytes(b) as f64) / 32768.0)
                            .collect();
                        if let Some(cb) = tap_bg.lock().unwrap().clone() {
                            cb(&samples, false);
                        }
                        let pad = (0.15 * (AUDIO_FS_HZ as f64)) as usize;
                        let mut full = vec![0.0_f64; pad + samples.len() + pad];
                        full[pad..pad + samples.len()].copy_from_slice(&samples);
                        rx_q_bg.push(RxBurstPacket::from_audio(
                            full,
                            AUDIO_FS_HZ as f64,
                            USB_CARRIER_HZ as f64,
                            DecodeMode::Auto,
                        ));
                    }
                    // Bound partial assembly map against lost UDP fragments
                    if assemblies.len() > 16 {
                        assemblies.clear();
                    }
                }
            })?;

        Ok(Self {
            sock,
            peer_addr: peer_addr.to_owned(),
            rx_q,
            closed,
            tx_id: AtomicU16::new(0),
            tx_gain_bits: AtomicU64::new(1.0_f64.to_bits()),
            manual_freq_hz: Mutex::new(None),
            tx_inhibit: AtomicBool::new(false),
            tx_stopped: AtomicBool::new(false),
            tx_active: AtomicBool::new(false),
            tx_abort: AtomicBool::new(false),
            last_tx_aborted: AtomicBool::new(false),
            last_tx_keyed: AtomicBool::new(false),
            on_audio_tap,
            rx_thread: Mutex::new(Some(rx_thread)),
        })
    }

    pub fn local_addr(&self) -> std::io::Result<std::net::SocketAddr> {
        self.sock.local_addr()
    }

    pub fn set_audio_tap(&self, tap: Option<AudioTapFn>) {
        *self.on_audio_tap.lock().unwrap() = tap;
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.tx_stopped.store(true, Ordering::SeqCst);
        self.tx_abort.store(true, Ordering::SeqCst);
        if let Some(h) = self.rx_thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }

    /// Send one Deep-SNR `OHFD` beacon. Returns whether it was actually sent, and leaves the
    /// shared `last_tx_*` flags (the engine's per-frame status) untouched.
    ///
    /// PR #100 review: a UDP datagram burst is delivered in milliseconds, but a real rig is on air
    /// for the whole 27.5–110 s frame. The beacon therefore holds the transmitter for its air time
    /// first (so `ohfd_tx_active`, Stop TX and TX refusal match a real rig) and only delivers the
    /// audio once that time has elapsed, which is also when a real receiver could first decode it.
    /// An `abort` request, TX Hold or shutdown during the air time drops the frame, like an unkey.
    pub fn transmit_long_beacon(&self, usb_audio: &[f64], abort: &AtomicBool) -> bool {
        let refused_pre = |be: &Self| {
            abort.load(Ordering::SeqCst)
                || be.tx_inhibit.load(Ordering::SeqCst)
                || be.tx_stopped.load(Ordering::SeqCst)
                || be.closed.load(Ordering::SeqCst)
        };
        if usb_audio.is_empty() || refused_pre(self) {
            return false;
        }
        if self
            .tx_active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        // Clear any stale idle `tx_abort` once we own `tx_active`, then poll `self.tx_abort`
        // during the air-time wait so global ABORT (`F10`/`Ctrl+A`) also stops UDP OHFD beacons.
        self.tx_abort
            .store(self.tx_stopped.load(Ordering::SeqCst), Ordering::SeqCst);
        let refused_air = |be: &Self| refused_pre(be) || be.tx_abort.load(Ordering::SeqCst);
        let air = Duration::from_secs_f64(usb_audio.len() as f64 / AUDIO_FS_HZ as f64);
        let deadline = Instant::now() + air;
        while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
            if refused_air(self) {
                self.tx_active.store(false, Ordering::SeqCst);
                return false;
            }
            thread::sleep(rem.min(Duration::from_millis(20)));
        }
        if refused_air(self) {
            self.tx_active.store(false, Ordering::SeqCst);
            return false;
        }
        // `send_audio_burst` clears `tx_active` when it is done.
        self.send_audio_burst(usb_audio);
        true
    }

    fn send_audio_burst(&self, usb_audio: &[f64]) {
        self.tx_active.store(true, Ordering::SeqCst);
        if let Some(cb) = self.on_audio_tap.lock().unwrap().clone() {
            cb(usb_audio, true);
        }
        let mut pcm = Vec::with_capacity(usb_audio.len() * 2);
        for &s in usb_audio {
            let v = (s * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
            pcm.extend_from_slice(&v.to_le_bytes());
        }
        let msg_id = self.tx_id.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let chunks: Vec<&[u8]> = pcm.chunks(UDP_CHUNK_BYTES).collect();
        let total = chunks.len().min(u16::MAX as usize) as u16;
        let mut pkt = Vec::with_capacity(6 + UDP_CHUNK_BYTES);
        for (idx, ch) in chunks.into_iter().take(total as usize).enumerate() {
            pkt.clear();
            pkt.extend_from_slice(&msg_id.to_be_bytes());
            pkt.extend_from_slice(&(idx as u16).to_be_bytes());
            pkt.extend_from_slice(&total.to_be_bytes());
            pkt.extend_from_slice(ch);
            let _ = self.sock.send_to(&pkt, &self.peer_addr);
            // Gently pace multi-chunk bursts so receivers with small default OS UDP buffers
            // (41 KiB on macOS, 64 KiB on Windows) never drop fragments of a 256 KiB G0 burst.
            if total > 2 && idx % 2 == 1 && idx + 1 < (total as usize) {
                thread::sleep(Duration::from_millis(1));
            }
        }
        self.tx_active.store(false, Ordering::SeqCst);
    }

    fn begin_simple_tx(&self) -> bool {
        // Atomically claim `tx_active` so an engine frame and an OHFD beacon can never overlap
        // or clobber each other's `tx_active` flag (PR #100 review).
        if self.tx_inhibit.load(Ordering::SeqCst)
            || self.tx_stopped.load(Ordering::SeqCst)
            || self.closed.load(Ordering::SeqCst)
            || self
                .tx_active
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            self.last_tx_aborted.store(true, Ordering::SeqCst);
            self.last_tx_keyed.store(false, Ordering::SeqCst);
            return false;
        }
        self.last_tx_aborted.store(false, Ordering::SeqCst);
        self.last_tx_keyed.store(true, Ordering::SeqCst);
        true
    }
}

impl Drop for UdpAudioBackend {
    fn drop(&mut self) {
        self.close();
    }
}

impl L2RigBackend for UdpAudioBackend {
    fn transmit(&self, _baseband_iq: &[Complex64], usb_audio: &[f64]) {
        if !self.begin_simple_tx() {
            return;
        }
        self.send_audio_burst(usb_audio);
    }

    fn transmit_cw(&self, cw_audio: &[f64]) -> bool {
        if !self.begin_simple_tx() {
            return false;
        }
        if let Some(cb) = self.on_audio_tap.lock().unwrap().clone() {
            cb(cw_audio, true);
        }
        self.tx_active.store(false, Ordering::SeqCst);
        true
    }

    fn transmit_continuous(&self, loop_audio: &[f64], max_sec: f64) -> ContinuousTxResult {
        if loop_audio.is_empty() || !self.begin_simple_tx() {
            return ContinuousTxResult {
                keyed: false,
                aborted: true,
                elapsed_sec: 0.0,
                timed_out: false,
            };
        }
        self.tx_abort.store(false, Ordering::SeqCst);
        self.tx_active.store(true, Ordering::SeqCst);
        let limit = max_sec.max(0.2);
        let block = 1024usize;
        let mut pos = 0usize;
        let mut prev_gain = self.get_tx_gain();
        let t0 = Instant::now();
        let mut timed_out = false;
        let mut out = vec![0.0_f64; block];

        while !self.tx_abort.load(Ordering::Relaxed)
            && !self.tx_stopped.load(Ordering::Relaxed)
            && !self.closed.load(Ordering::Relaxed)
        {
            let elapsed = t0.elapsed().as_secs_f64();
            if elapsed >= limit {
                timed_out = true;
                break;
            }
            let target_gain = self.get_tx_gain();
            let denom = (block.saturating_sub(1)).max(1) as f64;
            for (i, slot) in out.iter_mut().enumerate() {
                let raw = loop_audio[pos];
                pos = (pos + 1) % loop_audio.len();
                let g = prev_gain + (target_gain - prev_gain) * ((i as f64) / denom);
                *slot = (raw * g).clamp(-0.99, 0.99);
            }
            prev_gain = target_gain;
            if let Some(cb) = self.on_audio_tap.lock().unwrap().clone() {
                cb(&out, true);
            }
            let dt = ((block as f64) / (AUDIO_FS_HZ as f64)).min((limit - t0.elapsed().as_secs_f64()).max(0.0));
            if dt > 0.0 {
                thread::sleep(Duration::from_secs_f64(dt));
            }
        }
        let aborted = self.tx_abort.load(Ordering::Relaxed)
            || self.tx_stopped.load(Ordering::Relaxed)
            || self.closed.load(Ordering::Relaxed);
        if aborted {
            self.last_tx_aborted.store(true, Ordering::SeqCst);
        }
        self.tx_active.store(false, Ordering::SeqCst);
        ContinuousTxResult {
            keyed: true,
            aborted,
            elapsed_sec: ((t0.elapsed().as_secs_f64() * 1000.0).round()) / 1000.0,
            timed_out,
        }
    }

    fn receive(&self, timeout: Duration) -> Option<RxBurstPacket> {
        self.rx_q.pop_timeout(timeout)
    }

    fn is_tx_active(&self) -> bool {
        self.tx_active.load(Ordering::SeqCst)
    }

    fn was_tx_aborted(&self) -> bool {
        self.last_tx_aborted.load(Ordering::SeqCst)
    }

    fn was_tx_keyed(&self) -> bool {
        self.last_tx_keyed.load(Ordering::SeqCst)
    }

    fn abort_tx(&self) {
        self.last_tx_aborted.store(true, Ordering::SeqCst);
        self.tx_abort.store(true, Ordering::SeqCst);
    }

    fn stop_tx(&self) {
        self.tx_stopped.store(true, Ordering::SeqCst);
        self.abort_tx();
    }

    fn clear_tx_stop(&self) {
        self.tx_stopped.store(false, Ordering::SeqCst);
        self.last_tx_aborted.store(false, Ordering::SeqCst);
        self.tx_abort.store(false, Ordering::SeqCst);
    }

    fn set_tx_inhibit(&self, enabled: bool) {
        self.tx_inhibit.store(enabled, Ordering::SeqCst);
        if enabled {
            self.tx_abort.store(true, Ordering::SeqCst);
        }
    }

    fn get_dial_freq_hz(&self) -> Option<f64> {
        *self.manual_freq_hz.lock().unwrap()
    }

    fn set_manual_freq_hz(&self, freq_hz: Option<f64>) {
        let valid = freq_hz.filter(|&f| f.is_finite() && f > 0.0);
        *self.manual_freq_hz.lock().unwrap() = valid;
    }

    fn set_dial_freq_hz(&self, freq_hz: f64) -> (bool, String) {
        if !freq_hz.is_finite() || !(100_000.0..=1_500_000_000.0).contains(&freq_hz) {
            return (
                false,
                format!("Frequency {freq_hz} Hz is outside valid 0.1-1500 MHz range"),
            );
        }
        *self.manual_freq_hz.lock().unwrap() = Some(freq_hz);
        (true, "manual".to_owned())
    }

    fn get_tx_gain(&self) -> f64 {
        f64::from_bits(self.tx_gain_bits.load(Ordering::Relaxed))
    }

    fn set_tx_gain(&self, gain: f64) -> f64 {
        if !gain.is_finite() {
            return self.get_tx_gain();
        }
        let clamped = gain.clamp(0.05, 1.0);
        self.tx_gain_bits.store(clamped.to_bits(), Ordering::Relaxed);
        clamped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deep-SNR review: the OHFD beacon path must report a refused send (TX Hold) instead of
    /// claiming success, and must leave the engine's `last_tx_*` frame status alone.
    #[test]
    fn ohfd_beacon_reports_tx_hold_and_keeps_engine_tx_status() {
        let be = UdpAudioBackend::bind("127.0.0.1:0", "127.0.0.1:9").expect("bind loopback");
        be.last_tx_keyed.store(false, Ordering::SeqCst);
        be.last_tx_aborted.store(true, Ordering::SeqCst);
        let no_abort = AtomicBool::new(false);
        assert!(be.transmit_long_beacon(&[0.1; 480], &no_abort), "idle backend sends the beacon");
        assert!(!be.was_tx_keyed() && be.was_tx_aborted(), "engine status must be untouched");

        be.set_tx_inhibit(true);
        assert!(!be.transmit_long_beacon(&[0.1; 480], &no_abort), "TX Hold must refuse the beacon");
        assert!(!be.transmit_long_beacon(&[], &no_abort), "empty audio is not a sent beacon");
    }

    /// PR #100 review: the UDP beacon must stay "on air" for its real duration (so OHFD Stop TX
    /// has something to stop) and an abort during that time must drop the frame undelivered.
    #[test]
    fn ohfd_beacon_holds_air_time_and_abort_drops_it_pr100() {
        let rx = UdpAudioBackend::bind("127.0.0.1:0", "127.0.0.1:9").expect("bind rx");
        let rx_addr = rx.local_addr().unwrap().to_string();
        let got = Arc::new(AtomicU64::new(0));
        let got_c = Arc::clone(&got);
        rx.set_audio_tap(Some(Arc::new(move |_s: &[f64], is_tx: bool| {
            if !is_tx {
                got_c.fetch_add(1, Ordering::SeqCst);
            }
        })));
        let be = Arc::new(UdpAudioBackend::bind("127.0.0.1:0", &rx_addr).expect("bind tx"));

        // 0.5 s of audio: held on air ~0.5 s, then delivered.
        let audio = vec![0.1; AUDIO_FS_HZ as usize / 2];
        let t0 = Instant::now();
        assert!(be.transmit_long_beacon(&audio, &AtomicBool::new(false)));
        assert!(t0.elapsed() >= Duration::from_millis(450), "beacon must hold its air time");
        assert!(!be.is_tx_active());
        let t1 = Instant::now();
        while got.load(Ordering::SeqCst) == 0 {
            assert!(t1.elapsed() < Duration::from_secs(3), "completed beacon must be delivered");
            thread::sleep(Duration::from_millis(10));
        }

        // 3 s beacon aborted after 200 ms: returns early, not delivered, transmitter released.
        let long = vec![0.1; AUDIO_FS_HZ as usize * 3];
        let flag = Arc::new(AtomicBool::new(false));
        let (b2, f2) = (Arc::clone(&be), Arc::clone(&flag));
        let before = got.load(Ordering::SeqCst);
        let t0 = Instant::now();
        let h = thread::spawn(move || b2.transmit_long_beacon(&long, &f2));
        thread::sleep(Duration::from_millis(200));
        assert!(be.is_tx_active(), "beacon must report active while on air");
        be.transmit(&[], &[0.1; 480]);
        assert!(
            !be.was_tx_keyed() && be.was_tx_aborted(),
            "engine frame must be refused (and retried) while the beacon is on air"
        );
        assert!(be.is_tx_active(), "a refused engine frame must not end the beacon's air time");
        flag.store(true, Ordering::SeqCst);
        assert!(!h.join().unwrap(), "aborted beacon must not report sent");
        assert!(t0.elapsed() < Duration::from_secs(1), "abort must end the beacon promptly");
        assert!(!be.is_tx_active());
        thread::sleep(Duration::from_millis(200));
        assert_eq!(got.load(Ordering::SeqCst), before, "aborted beacon must not be delivered");
        rx.close();
        be.close();
    }
}
