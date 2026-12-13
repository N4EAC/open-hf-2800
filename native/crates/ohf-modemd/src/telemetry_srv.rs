//! `OHFT` v1 Binary Telemetry Server (`:7351`) for high-refresh waterfall, audio meters,
//! equalized constellation scatter, and decoded waterfall tags.
//!
//! Direct Rust port of `modem/open_hf_l2/telemetry_stream.py` using `ohf_proto::TelemetryFrame`.
//! Strictly loss-tolerant (drop-oldest bounded queue per subscriber) so slow/minimized UI clients
//! never stall audio capture or L2 ARQ.

use std::collections::VecDeque;
use std::f64::consts::PI;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use num_complex::Complex64;
use ohf_proto::telemetry::{
    dbfs_to_u8, f32_to_q12, state_flags, subscribe_mask, AudioMeter, ConstellationFrame, FftRow,
    TelemetryFrame, WaterfallTag,
};
use ohf_proto::AUDIO_FS_HZ;
use realfft::RealFftPlanner;

const DEFAULT_FFT_SIZE: usize = 4096;
const DEFAULT_N_BINS: usize = 308;
const SUB_QUEUE_MAX: usize = 32;
const PENDING_AUDIO_MAX: usize = 64;

struct Subscriber {
    closed: AtomicBool,
    subscribe_mask: AtomicU16,
    queue: Mutex<VecDeque<TelemetryFrame>>,
    cv: Condvar,
}

impl Subscriber {
    fn new() -> Self {
        Self {
            closed: AtomicBool::new(false),
            subscribe_mask: AtomicU16::new(subscribe_mask::ALL),
            queue: Mutex::new(VecDeque::with_capacity(SUB_QUEUE_MAX)),
            cv: Condvar::new(),
        }
    }

    fn push_lossy(&self, frame: TelemetryFrame) {
        if self.closed.load(Ordering::Relaxed) {
            return;
        }
        let mut q = self.queue.lock().unwrap();
        if q.len() >= SUB_QUEUE_MAX {
            q.pop_front();
        }
        q.push_back(frame);
        self.cv.notify_one();
    }
}

pub type StateFlagsFn = Arc<dyn Fn() -> u8 + Send + Sync>;

struct Inner {
    fs_hz: u32,
    fft_size: usize,
    n_bins: usize,
    fps: AtomicU16,
    t0: Instant,
    running: AtomicBool,
    state_flags_fn: Option<StateFlagsFn>,
    subs: Mutex<Vec<Arc<Subscriber>>>,
    pending_audio: Mutex<VecDeque<(Vec<f32>, bool)>>,
    pending_cv: Condvar,
}

impl Inner {
    fn now_us(&self) -> u64 {
        self.t0.elapsed().as_micros() as u64
    }

    fn broadcast(&self, sub_bit: u16, frame: TelemetryFrame) {
        let subs = self.subs.lock().unwrap().clone();
        for sub in subs {
            if sub.closed.load(Ordering::Relaxed) {
                continue;
            }
            if (sub.subscribe_mask.load(Ordering::Relaxed) & sub_bit) == 0 {
                continue;
            }
            sub.push_lossy(frame.clone());
        }
    }
}

/// Multi-client non-blocking `OHFT` v1 binary telemetry server.
pub struct OhftTelemetryServer {
    inner: Arc<Inner>,
    bound_port: u16,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
    fft_thread: Mutex<Option<JoinHandle<()>>>,
}

impl OhftTelemetryServer {
    pub fn start(
        host: &str,
        port: u16,
        fps: u16,
        state_flags_fn: Option<StateFlagsFn>,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind((host, port))?;
        let bound_port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;

        let inner = Arc::new(Inner {
            fs_hz: AUDIO_FS_HZ,
            fft_size: DEFAULT_FFT_SIZE,
            n_bins: DEFAULT_N_BINS,
            fps: AtomicU16::new(fps.clamp(15, 240)),
            t0: Instant::now(),
            running: AtomicBool::new(true),
            state_flags_fn,
            subs: Mutex::new(Vec::new()),
            pending_audio: Mutex::new(VecDeque::with_capacity(PENDING_AUDIO_MAX)),
            pending_cv: Condvar::new(),
        });

        let inner_acc = Arc::clone(&inner);
        let accept_thread = thread::Builder::new()
            .name("ohf-ohft-accept".into())
            .spawn(move || Self::accept_loop(listener, inner_acc))?;

        let inner_fft = Arc::clone(&inner);
        let fft_thread = thread::Builder::new()
            .name("ohf-ohft-fft".into())
            .spawn(move || Self::fft_loop(inner_fft))?;

        Ok(Self {
            inner,
            bound_port,
            accept_thread: Mutex::new(Some(accept_thread)),
            fft_thread: Mutex::new(Some(fft_thread)),
        })
    }

    pub fn bound_port(&self) -> u16 {
        self.bound_port
    }

    pub fn fps(&self) -> u16 {
        self.inner.fps.load(Ordering::Relaxed)
    }

    pub fn set_fps(&self, fps: u16) -> u16 {
        let clamped = fps.clamp(15, 240);
        self.inner.fps.store(clamped, Ordering::Relaxed);
        clamped
    }

    pub fn push_audio(&self, samples: &[f64], is_tx: bool) {
        if !self.inner.running.load(Ordering::Relaxed) || samples.is_empty() {
            return;
        }
        if self.inner.subs.lock().unwrap().is_empty() {
            return;
        }
        let f32s: Vec<f32> = samples.iter().map(|&v| v as f32).collect();
        let mut q = self.inner.pending_audio.lock().unwrap();
        if q.len() >= PENDING_AUDIO_MAX {
            q.pop_front();
        }
        q.push_back((f32s, is_tx));
        self.inner.pending_cv.notify_one();
    }

    pub fn emit_constellation(
        &self,
        gear_idx: u8,
        rv: u8,
        carrier_hz: f32,
        snr_db: f32,
        evm_db: f32,
        eq_symbols: &[Complex64],
    ) {
        if !self.inner.running.load(Ordering::Relaxed) || eq_symbols.is_empty() {
            return;
        }
        let step = (eq_symbols.len() / 512).max(1);
        let pts: Vec<(i16, i16)> = eq_symbols
            .iter()
            .step_by(step)
            .take(512)
            .map(|c| (f32_to_q12(c.re as f32), f32_to_q12(c.im as f32)))
            .collect();
        self.inner.broadcast(
            subscribe_mask::CONSTELLATION,
            TelemetryFrame::Constellation(ConstellationFrame {
                ts_us: self.inner.now_us(),
                gear_idx,
                rv,
                carrier_hz,
                snr_db,
                evm_db,
                pts,
            }),
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn emit_waterfall_tag(
        &self,
        duration_sec: f64,
        carrier_hz: f32,
        bw_hz: f32,
        snr_db: f32,
        gear_idx: u8,
        tag_flags: u8,
        callsign: &str,
        label: &str,
    ) {
        if !self.inner.running.load(Ordering::Relaxed) {
            return;
        }
        let t_end = self.inner.now_us();
        let dur_us = (duration_sec.max(0.05) * 1_000_000.0) as u64;
        let t_start = t_end.saturating_sub(dur_us);
        let cs: String = callsign.chars().take(255).collect();
        let lbl: String = label.chars().take(255).collect();
        self.inner.broadcast(
            subscribe_mask::WATERFALL_TAG,
            TelemetryFrame::WaterfallTag(WaterfallTag {
                t_start_us: t_start,
                t_end_us: t_end,
                carrier_hz,
                bw_hz,
                snr_db,
                gear_idx,
                tag_flags,
                callsign: cs,
                label: lbl,
            }),
        );
    }

    pub fn stop(&self) {
        self.inner.running.store(false, Ordering::SeqCst);
        self.inner.pending_cv.notify_all();
        {
            let mut subs = self.inner.subs.lock().unwrap();
            for s in subs.iter() {
                s.closed.store(true, Ordering::SeqCst);
                s.cv.notify_all();
            }
            subs.clear();
        }
        if let Some(h) = self.accept_thread.lock().unwrap().take() {
            let _ = h.join();
        }
        if let Some(h) = self.fft_thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }

    fn accept_loop(listener: TcpListener, inner: Arc<Inner>) {
        while inner.running.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nodelay(true);
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let sub = Arc::new(Subscriber::new());
                    inner.subs.lock().unwrap().push(Arc::clone(&sub));

                    if let Ok(reader_stream) = stream.try_clone() {
                        let inner_r = Arc::clone(&inner);
                        let sub_r = Arc::clone(&sub);
                        let _ = thread::Builder::new()
                            .name("ohf-ohft-sub-r".into())
                            .spawn(move || Self::sub_reader_loop(reader_stream, inner_r, sub_r));
                    }
                    let inner_w = Arc::clone(&inner);
                    let sub_w = Arc::clone(&sub);
                    let _ = thread::Builder::new()
                        .name("ohf-ohft-sub-w".into())
                        .spawn(move || Self::sub_writer_loop(stream, inner_w, sub_w));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
    }

    fn sub_reader_loop(mut stream: TcpStream, inner: Arc<Inner>, sub: Arc<Subscriber>) {
        while inner.running.load(Ordering::Relaxed) && !sub.closed.load(Ordering::Relaxed) {
            match TelemetryFrame::read_from(&mut stream) {
                Ok((_, _, TelemetryFrame::ClientHello(h))) => {
                    if h.requested_fps > 0 {
                        inner
                            .fps
                            .store(h.requested_fps.clamp(15, 240), Ordering::Relaxed);
                    }
                    sub.subscribe_mask
                        .store(h.subscribe_mask, Ordering::Relaxed);
                }
                Ok(_)
                | Err(ohf_proto::TelemetryError::MalformedPayload(_))
                | Err(ohf_proto::TelemetryError::UnknownMsgType(_)) => {}
                Err(ohf_proto::TelemetryError::Io(ref e))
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
        sub.closed.store(true, Ordering::SeqCst);
        sub.cv.notify_all();
    }

    fn sub_writer_loop(mut stream: TcpStream, inner: Arc<Inner>, sub: Arc<Subscriber>) {
        let mut seq: u32 = 0;
        while inner.running.load(Ordering::Relaxed) && !sub.closed.load(Ordering::Relaxed) {
            let frame_opt = {
                let mut q = sub.queue.lock().unwrap();
                if q.is_empty() {
                    let (ng, _) = sub
                        .cv
                        .wait_timeout(q, Duration::from_millis(250))
                        .unwrap();
                    q = ng;
                }
                q.pop_front()
            };
            let Some(frame) = frame_opt else {
                continue;
            };
            seq = seq.wrapping_add(1);
            let Ok(raw) = frame.encode(seq, 0) else {
                continue;
            };
            if stream.write_all(&raw).is_err() {
                break;
            }
        }
        sub.closed.store(true, Ordering::SeqCst);
        let mut subs = inner.subs.lock().unwrap();
        subs.retain(|s| !Arc::ptr_eq(s, &sub));
    }

    fn fft_loop(inner: Arc<Inner>) {
        let n = inner.fft_size;
        let mut planner = RealFftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(n);
        let mut scratch = fft.make_scratch_vec();
        let mut spec = fft.make_output_vec();

        // 4-term Blackman-Harris window (matching telemetry_stream.py)
        let (a0, a1, a2, a3) = (0.35875_f64, 0.48829_f64, 0.14128_f64, 0.01168_f64);
        let mut win = vec![0.0_f32; n];
        let mut wsum = 0.0_f64;
        for (i, w_slot) in win.iter_mut().enumerate() {
            let f = (i as f64) / (n as f64);
            let w = a0 - a1 * (2.0 * PI * f).cos() + a2 * (4.0 * PI * f).cos()
                - a3 * (6.0 * PI * f).cos();
            *w_slot = w as f32;
            wsum += w;
        }
        let win_scale = (2.0 / wsum.max(1e-12)) as f32;

        let mut ring = vec![0.0_f32; n];
        let mut fft_in = vec![0.0_f32; n];
        let idle_bins = vec![dbfs_to_u8(-110.0); inner.n_bins];
        let mut last_audio = Instant::now() - Duration::from_secs(1);
        // Persistent RX hop accumulator + pacing clock across audio callbacks (#52).
        // Without cross-block accumulation, 2400-sample (50 ms) blocks always emit >=20 Hz
        // even when configured for 15 Hz, and multi-block DAX/backlog bursts emit frames
        // <1 ms apart (inflating measured FPS to 800-2000 fps).
        let mut rx_since_emit: usize = 0;
        let mut rx_sum_sq: f64 = 0.0;
        let mut rx_peak: f32 = 0.0;
        let mut rx_meter_n: usize = 0;
        let mut last_rx_emit: Option<Instant> = None;

        while inner.running.load(Ordering::Relaxed) {
            let item = {
                let mut q = inner.pending_audio.lock().unwrap();
                if q.is_empty() {
                    let (ng, _) = inner
                        .pending_cv
                        .wait_timeout(q, Duration::from_millis(50))
                        .unwrap();
                    q = ng;
                }
                q.pop_front()
            };

            let Some((samples, is_tx)) = item else {
                let has_subs = !inner.subs.lock().unwrap().is_empty();
                if has_subs && last_audio.elapsed() > Duration::from_millis(120) {
                    let flags = inner.state_flags_fn.as_ref().map_or(0, |f| f());
                    inner.broadcast(
                        subscribe_mask::FFT_ROW,
                        TelemetryFrame::FftRow(FftRow {
                            ts_us: inner.now_us(),
                            fs_hz: inner.fs_hz,
                            fft_size: inner.fft_size as u16,
                            bin_start: 0,
                            state_flags: flags,
                            rx_rms_dbfs: -115.0,
                            rx_peak_dbfs: -115.0,
                            tx_rms_dbfs: -120.0,
                            bins: idle_bins.clone(),
                        }),
                    );
                }
                continue;
            };

            last_audio = Instant::now();
            let fps = inner.fps.load(Ordering::Relaxed).max(15) as f64;
            let hop = (((inner.fs_hz as f64) / fps).round() as usize).max(200);
            let n_total = samples.len();

            if !is_tx {
                let min_emit_interval = Duration::from_secs_f64(0.90 / fps);
                let mut pos = 0usize;
                while pos < n_total && inner.running.load(Ordering::Relaxed) {
                    let need = hop.saturating_sub(rx_since_emit).max(1);
                    let end = (pos + need).min(n_total);
                    let seg = &samples[pos..end];
                    let m = seg.len();
                    if m >= n {
                        ring.copy_from_slice(&seg[m - n..]);
                    } else {
                        ring.copy_within(m.., 0);
                        ring[n - m..].copy_from_slice(seg);
                    }
                    for &s in seg {
                        let a = s.abs();
                        if a > rx_peak {
                            rx_peak = a;
                        }
                        rx_sum_sq += (s as f64) * (s as f64);
                    }
                    rx_meter_n += m;
                    rx_since_emit += m;
                    pos = end;

                    if rx_since_emit < hop {
                        continue;
                    }
                    rx_since_emit = 0;

                    // If a large RX backlog accumulated during a CPU stall, skip redundant
                    // FFT emissions so we catch up to real time without firing an unpaced burst.
                    let backlog_len = inner.pending_audio.lock().unwrap().len();
                    if backlog_len > 6 {
                        rx_sum_sq = 0.0;
                        rx_peak = 0.0;
                        rx_meter_n = 0;
                        continue;
                    }

                    // Pace consecutive RX emissions when multi-block buffers arrive together
                    // (e.g. FlexRadio DAX WASAPI 100-200 ms bursts) so the waterfall scrolls
                    // smoothly at the requested FPS instead of bursting <1 ms apart.
                    if let Some(prev) = last_rx_emit {
                        if let Some(rem) = min_emit_interval.checked_sub(prev.elapsed()) {
                            let deadline = Instant::now() + rem;
                            while inner.running.load(Ordering::Relaxed) {
                                let now = Instant::now();
                                if now >= deadline {
                                    break;
                                }
                                // Abort wait early if TX audio preempts RX.
                                if inner
                                    .pending_audio
                                    .lock()
                                    .unwrap()
                                    .front()
                                    .is_some_and(|(_, tx)| *tx)
                                {
                                    break;
                                }
                                thread::sleep((deadline - now).min(Duration::from_millis(8)));
                            }
                            if !inner.running.load(Ordering::Relaxed) {
                                break;
                            }
                        }
                    }

                    let rms = if rx_meter_n > 0 {
                        (rx_sum_sq / (rx_meter_n as f64)).sqrt() as f32
                    } else {
                        0.0
                    };
                    let pk = rx_peak;
                    rx_sum_sq = 0.0;
                    rx_peak = 0.0;
                    rx_meter_n = 0;

                    for i in 0..n {
                        fft_in[i] = ring[i] * win[i];
                    }
                    let _ = fft.process_with_scratch(&mut fft_in, &mut spec, &mut scratch);
                    let mut bins = Vec::with_capacity(inner.n_bins);
                    for c in spec.iter().take(inner.n_bins) {
                        let mag = (c.re * c.re + c.im * c.im).sqrt() * win_scale;
                        let db = 20.0 * mag.max(1e-6).log10();
                        bins.push(dbfs_to_u8(db));
                    }

                    let mut flags = inner.state_flags_fn.as_ref().map_or(0, |f| f());
                    if pk >= 0.96 {
                        flags |= state_flags::RX_CLIP;
                    }
                    let rms_db = 20.0 * rms.max(1e-6).log10();
                    let peak_db = 20.0 * pk.max(1e-6).log10();
                    let ts_us = inner.now_us();
                    last_audio = Instant::now();
                    last_rx_emit = Some(last_audio);
                    inner.broadcast(
                        subscribe_mask::FFT_ROW,
                        TelemetryFrame::FftRow(FftRow {
                            ts_us,
                            fs_hz: inner.fs_hz,
                            fft_size: inner.fft_size as u16,
                            bin_start: 0,
                            state_flags: flags,
                            rx_rms_dbfs: rms_db,
                            rx_peak_dbfs: peak_db,
                            tx_rms_dbfs: -120.0,
                            bins,
                        }),
                    );
                }
                continue;
            }

            // TX audio path: reset RX hop accumulator so next RX starts clean.
            rx_since_emit = 0;
            rx_sum_sq = 0.0;
            rx_peak = 0.0;
            rx_meter_n = 0;
            last_rx_emit = None;

            let chunk_t0 = Instant::now();
            let mut pos = 0usize;

            while pos < n_total && inner.running.load(Ordering::Relaxed) {
                {
                    let q = inner.pending_audio.lock().unwrap();
                    if q.front().is_some_and(|(_, tx)| !*tx) {
                        break;
                    }
                }
                let end = (pos + hop).min(n_total);
                let seg = &samples[pos..end];
                let m = seg.len();
                if m >= n {
                    ring.copy_from_slice(&seg[m - n..]);
                } else {
                    ring.copy_within(m.., 0);
                    ring[n - m..].copy_from_slice(seg);
                }
                let mut sum_sq = 0.0_f64;
                let mut pk = 0.0_f32;
                for &s in seg {
                    let a = s.abs();
                    if a > pk {
                        pk = a;
                    }
                    sum_sq += (s as f64) * (s as f64);
                }
                let rms = if m > 0 {
                    (sum_sq / (m as f64)).sqrt() as f32
                } else {
                    0.0
                };

                for i in 0..n {
                    fft_in[i] = ring[i] * win[i];
                }
                let _ = fft.process_with_scratch(&mut fft_in, &mut spec, &mut scratch);
                let mut bins = Vec::with_capacity(inner.n_bins);
                for c in spec.iter().take(inner.n_bins) {
                    let mag = (c.re * c.re + c.im * c.im).sqrt() * win_scale;
                    let db = 20.0 * mag.max(1e-6).log10();
                    bins.push(dbfs_to_u8(db));
                }

                let flags = inner.state_flags_fn.as_ref().map_or(0, |f| f()) | state_flags::PTT;
                let rms_db = 20.0 * rms.max(1e-6).log10();
                let peak_db = 20.0 * pk.max(1e-6).log10();
                let ts_us = inner.now_us();

                last_audio = Instant::now();
                inner.broadcast(
                    subscribe_mask::FFT_ROW,
                    TelemetryFrame::FftRow(FftRow {
                        ts_us,
                        fs_hz: inner.fs_hz,
                        fft_size: inner.fft_size as u16,
                        bin_start: 0,
                        state_flags: flags,
                        rx_rms_dbfs: -120.0,
                        rx_peak_dbfs: -120.0,
                        tx_rms_dbfs: rms_db,
                        bins,
                    }),
                );
                inner.broadcast(
                    subscribe_mask::AUDIO_METER,
                    TelemetryFrame::AudioMeter(AudioMeter {
                        ts_us,
                        rx_rms_dbfs: -120.0,
                        rx_peak_dbfs: -120.0,
                        tx_rms_dbfs: rms_db,
                        tx_peak_dbfs: peak_db,
                        state_flags: flags,
                    }),
                );

                pos = end;
                if pos < n_total {
                    let target_sec = (pos as f64) / (inner.fs_hz as f64);
                    let rem = target_sec - chunk_t0.elapsed().as_secs_f64();
                    if rem > 0.001 {
                        let q = inner.pending_audio.lock().unwrap();
                        let _ = inner
                            .pending_cv
                            .wait_timeout(q, Duration::from_secs_f64(rem));
                    }
                }
            }
        }
    }
}

impl Drop for OhftTelemetryServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_proto::telemetry::{OHFT_MAGIC, OHFT_VERSION};

    #[test]
    fn telemetry_server_tolerates_non_4b_client_hello_like_python() {
        let srv = OhftTelemetryServer::start("127.0.0.1", 0, 30, None).unwrap();
        let mut s = TcpStream::connect(("127.0.0.1", srv.bound_port())).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        // Send a 6-byte ClientHello (as older/buggy clients might) and confirm the server keeps
        // streaming idle FftRow frames instead of closing the subscriber.
        let mut bad_hello = Vec::new();
        bad_hello.extend_from_slice(&OHFT_MAGIC);
        bad_hello.push(OHFT_VERSION);
        bad_hello.push(0x10); // ClientHello
        bad_hello.extend_from_slice(&0u16.to_le_bytes());
        bad_hello.extend_from_slice(&1u32.to_le_bytes());
        bad_hello.extend_from_slice(&6u32.to_le_bytes());
        bad_hello.extend_from_slice(&[60, 0, 0x0F, 0, 0, 0]);
        s.write_all(&bad_hello).unwrap();

        let mut received = 0usize;
        for _ in 0..3 {
            let (_seq, _flags, frame) = TelemetryFrame::read_from(&mut s).expect("must keep streaming");
            if matches!(frame, TelemetryFrame::FftRow(_)) {
                received += 1;
            }
        }
        assert_eq!(received, 3);
        drop(s);
        srv.stop();
    }

    #[test]
    fn rx_fft_accumulates_hop_and_paces_multi_block_bursts_at_15hz() {
        let srv = OhftTelemetryServer::start("127.0.0.1", 0, 15, None).unwrap();
        let mut s = TcpStream::connect(("127.0.0.1", srv.bound_port())).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        // Wait until subscriber is registered before pushing audio.
        let reg_deadline = Instant::now() + Duration::from_secs(2);
        while srv.inner.subs.lock().unwrap().is_empty() && Instant::now() < reg_deadline {
            thread::sleep(Duration::from_millis(5));
        }

        // Push 4 back-to-back 2400-sample (50 ms) RX blocks = 200 ms total audio,
        // mirroring a FlexRadio DAX multi-block WASAPI burst (#52).
        // At 15 Hz (hop = 3200 samples), 9600 samples must yield exactly 3 FftRows
        // spaced >= ~50 ms apart rather than 4 unpaced rows <1 ms apart.
        let blk = vec![0.05_f64; 2400];
        for _ in 0..4 {
            srv.push_audio(&blk, false);
        }

        let mut timestamps = Vec::new();
        while timestamps.len() < 3 {
            let (_seq, _flags, frame) = TelemetryFrame::read_from(&mut s).unwrap();
            if let TelemetryFrame::FftRow(row) = frame {
                // Skip any idle keepalive row emitted before the real audio burst.
                if row.rx_rms_dbfs > -60.0 {
                    timestamps.push(row.ts_us);
                }
            }
        }
        assert_eq!(timestamps.len(), 3);
        let dt1_ms = (timestamps[1].saturating_sub(timestamps[0])) as f64 / 1000.0;
        let dt2_ms = (timestamps[2].saturating_sub(timestamps[1])) as f64 / 1000.0;
        assert!(
            dt1_ms >= 45.0 && dt2_ms >= 45.0,
            "expected paced ~60 ms spacing at 15 Hz, got dt1={dt1_ms:.2} ms dt2={dt2_ms:.2} ms"
        );
        drop(s);
        srv.stop();
    }
}
