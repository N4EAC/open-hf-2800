//! AetherSDR TCI audio/control session. One worker owns the WebSocket; PCM is never
//! queued for later transmission. The server's TX_CHRONO clock pulls each block.
use crate::ptt::{PttDriver, PttError};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

const RATE: u32 = 48_000;
const LIMIT: usize = 16_384;
const TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) type RxHandler = Box<dyn FnMut(&[f64]) + Send>;
pub(crate) type TxHandler = Box<dyn FnMut(&mut [f32], usize) + Send>;

struct Command {
    text: String,
    expected: String,
    reply: mpsc::SyncSender<Result<String, String>>,
}
struct State {
    live: AtomicBool,
    stop: AtomicBool,
    rx: Mutex<Option<RxHandler>>,
    tx: Mutex<Option<TxHandler>>,
    error: Mutex<Option<String>>,
}
pub struct TciAudioSession {
    state: Arc<State>,
    commands: mpsc::SyncSender<Command>,
    serial: Mutex<()>,
    thread: Mutex<Option<JoinHandle<()>>>,
    receiver: u8,
}

#[derive(Debug)]
struct Header {
    receiver: u32,
    rate: u32,
    format: u32,
    length: usize,
    kind: u32,
    channels: usize,
}
impl Header {
    fn read(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 64 {
            return Err("short TCI audio header".into());
        }
        let word = |i: usize| u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap());
        let h = Self {
            receiver: word(0),
            rate: word(1),
            format: word(2),
            length: word(5) as usize,
            kind: word(6),
            channels: word(7) as usize,
        };
        if !matches!(h.kind, 1 | 3) {
            return Ok(h);
        }
        if h.rate != RATE
            || h.format != 3
            || word(3) != 0
            || !matches!(h.channels, 1 | 2)
            || h.length == 0
            || h.length > LIMIT
            || !h.length.is_multiple_of(h.channels)
        {
            return Err(
                "TCI audio requires 48000 Hz uncompressed float32 with valid channel/sample counts"
                    .into(),
            );
        }
        let expected = if h.kind == 3 { 64 } else { 64 + h.length * 4 };
        if bytes.len() != expected {
            return Err("TCI audio payload length mismatch".into());
        }
        Ok(h)
    }
}

impl TciAudioSession {
    pub fn connect(host: &str, port: u16, receiver: u8) -> Result<Arc<Self>, PttError> {
        if host.trim().is_empty() || port == 0 || receiver > 1 {
            return Err(PttError::InvalidConfig(
                "TCI requires host, port and receiver 0 or 1".into(),
            ));
        }
        let mut stream = None;
        for address in (host, port).to_socket_addrs()? {
            if let Ok(s) = TcpStream::connect_timeout(&address, TIMEOUT) {
                stream = Some(s);
                break;
            }
        }
        let stream =
            stream.ok_or_else(|| PttError::Protocol("cannot connect to TCI endpoint".into()))?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(Duration::from_millis(200)))?;
        let address = stream.peer_addr()?;
        let config = tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(64 + LIMIT * 4))
            .max_frame_size(Some(64 + LIMIT * 4));
        let (socket, _) = tungstenite::client::client_with_config(
            format!("ws://{address}/"),
            stream,
            Some(config),
        )
        .map_err(|e| PttError::Protocol(e.to_string()))?;
        socket
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(10)))?;
        let state = Arc::new(State {
            live: AtomicBool::new(true),
            stop: AtomicBool::new(false),
            rx: Mutex::new(None),
            tx: Mutex::new(None),
            error: Mutex::new(None),
        });
        let (sender, receiver_cmd) = mpsc::sync_channel(8);
        let worker_state = state.clone();
        let handle = thread::Builder::new()
            .name("ohf-tci-io".into())
            .spawn(move || run(socket, receiver_cmd, worker_state, receiver))?;
        let session = Arc::new(Self {
            state,
            commands: sender,
            serial: Mutex::new(()),
            thread: Mutex::new(Some(handle)),
            receiver,
        });
        let init = (|| {
            // Negotiate explicitly; do not infer format from server defaults.
            for command in [
                "audio_samplerate:48000;",
                "audio_stream_sample_type:float32;",
                "audio_stream_channels:2;",
            ] {
                session.request(command.into(), command.trim_end_matches(';').into())?;
            }
            session.request(
                format!("audio_start:{receiver};"),
                format!("audio_start:{receiver}"),
            )?;
            session
                .get_dial_freq_hz()
                .ok_or_else(|| PttError::Protocol("TCI selected receiver has no VFO".into()))?;
            Ok::<(), PttError>(())
        })();
        if let Err(error) = init {
            session.close();
            return Err(error);
        }
        Ok(session)
    }
    fn request(&self, text: String, expected: String) -> Result<String, PttError> {
        let _serial = self.serial.lock().unwrap();
        if !self.is_live() {
            return Err(PttError::Protocol(self.error()));
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        self.commands
            .try_send(Command {
                text,
                expected,
                reply: sender,
            })
            .map_err(|e| PttError::Protocol(e.to_string()))?;
        match receiver.recv_timeout(TIMEOUT + Duration::from_millis(500)) {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(error)) => Err(PttError::Protocol(error)),
            Err(error) => {
                self.state.stop.store(true, Ordering::Release);
                Err(PttError::Protocol(error.to_string()))
            }
        }
    }
    pub(crate) fn set_rx(&self, handler: Option<RxHandler>) {
        *self.state.rx.lock().unwrap() = handler;
    }
    pub(crate) fn set_tx(&self, handler: Option<TxHandler>) {
        *self.state.tx.lock().unwrap() = handler;
    }
    pub fn is_live(&self) -> bool {
        self.state.live.load(Ordering::Acquire) && !self.state.stop.load(Ordering::Acquire)
    }
    pub fn error(&self) -> String {
        self.state
            .error
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| "TCI disconnected; restart modem".into())
    }
}

impl PttDriver for TciAudioSession {
    fn supports_cat(&self) -> bool {
        true
    }
    fn set_ptt(&self, on: bool) -> Result<bool, PttError> {
        self.request(
            format!(
                "trx:{},{on}{};",
                self.receiver,
                if on { ",tci" } else { "" }
            ),
            format!("trx:{},{on}", self.receiver),
        )
        .map(|_| true)
    }
    fn get_dial_freq_hz(&self) -> Option<f64> {
        let text = self
            .request(
                format!("vfo:{},0;", self.receiver),
                format!("vfo:{},0,", self.receiver),
            )
            .ok()?;
        let hz = text.rsplit(',').next()?.parse::<f64>().ok()?;
        (hz.is_finite() && hz > 0.0).then_some(hz)
    }
    fn set_dial_freq_hz(&self, hz: f64) -> bool {
        if !hz.is_finite() || hz <= 0.0 {
            return false;
        }
        let command = format!("vfo:{},0,{:.0}", self.receiver, hz);
        self.request(format!("{command};"), command).is_ok()
    }
    fn rig_info(&self) -> (Option<i64>, Option<String>) {
        (None, Some("AetherSDR TCI audio + control".into()))
    }
    fn close(&self) {
        self.state.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}
impl Drop for TciAudioSession {
    fn drop(&mut self) {
        self.close();
    }
}

fn run(
    mut socket: WebSocket<TcpStream>,
    commands: mpsc::Receiver<Command>,
    state: Arc<State>,
    receiver: u8,
) {
    let mut pending: Option<(Command, Instant)> = None;
    let mut keyed = false;
    let mut last_chrono = Instant::now();
    let result = (|| -> Result<(), String> {
        while !state.stop.load(Ordering::Acquire) {
            if pending.is_none() {
                if let Ok(command) = commands.try_recv() {
                    socket
                        .send(Message::Text(command.text.clone().into()))
                        .map_err(|e| e.to_string())?;
                    pending = Some((command, Instant::now() + TIMEOUT));
                }
            }
            if pending
                .as_ref()
                .is_some_and(|(_, deadline)| Instant::now() >= *deadline)
            {
                return Err("TCI command acknowledgement timed out".into());
            }
            if keyed && last_chrono.elapsed() > TIMEOUT {
                return Err("TCI TX_CHRONO stalled".into());
            }
            match socket.read() {
                Ok(Message::Text(text)) => {
                    for response in text.split(';').map(str::trim) {
                        let lower = response.to_ascii_lowercase();
                        if let Some((command, _)) = &pending {
                            let matches = if command.expected.ends_with(',') {
                                lower.starts_with(&command.expected)
                            } else {
                                lower == command.expected
                            };
                            if matches {
                                let (command, _) = pending.take().unwrap();
                                if command.text.starts_with("trx:") {
                                    keyed = command.text.contains(",true");
                                    last_chrono = Instant::now();
                                }
                                let _ = command.reply.send(Ok(lower.clone()));
                            }
                        }
                        if keyed && lower == format!("trx:{receiver},false") {
                            return Err("TCI transmitter unkeyed by server".into());
                        }
                    }
                }
                Ok(Message::Binary(bytes)) => {
                    // Ignore other receivers before enforcing our negotiated stream format.
                    if bytes.len() >= 4
                        && u32::from_le_bytes(bytes[..4].try_into().unwrap()) != u32::from(receiver)
                    {
                        continue;
                    }
                    let h = Header::read(&bytes)?;
                    if h.receiver != u32::from(receiver) {
                        continue;
                    }
                    if h.kind == 1 {
                        let mut mono = Vec::with_capacity(h.length / h.channels);
                        for frame in bytes[64..].chunks_exact(4 * h.channels) {
                            let mut sum = 0.0;
                            for sample in frame.as_chunks::<4>().0 {
                                let value = f32::from_le_bytes(*sample);
                                if !value.is_finite() {
                                    return Err("non-finite TCI RX audio".into());
                                }
                                sum += f64::from(value);
                            }
                            mono.push(sum / h.channels as f64);
                        }
                        if let Some(handler) = state.rx.lock().unwrap().as_mut() {
                            handler(&mono);
                        }
                    } else if h.kind == 3 {
                        // TCI 2.0 reserves words 8..15; released AetherSDR zero-fills
                        // them. TCP/WebSocket already preserves message ordering. Each
                        // valid chrono is a new tick, even with an identical header.
                        last_chrono = Instant::now();
                        let mut samples = vec![0.0_f32; h.length];
                        if keyed && !state.stop.load(Ordering::Acquire) {
                            if let Some(handler) = state.tx.lock().unwrap().as_mut() {
                                handler(&mut samples, h.channels);
                            }
                        }
                        let mut reply = bytes[..64].to_vec();
                        reply[24..28].copy_from_slice(&2_u32.to_le_bytes());
                        for sample in samples {
                            if !sample.is_finite() {
                                return Err("non-finite TCI TX audio".into());
                            }
                            reply.extend_from_slice(&sample.to_le_bytes());
                        }
                        socket
                            .send(Message::Binary(reply.into()))
                            .map_err(|e| e.to_string())?;
                    }
                }
                Ok(Message::Ping(_)) => socket.flush().map_err(|e| e.to_string())?,
                Ok(Message::Close(_)) => return Err("TCI server closed connection".into()),
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) => {}
                Err(error) => return Err(error.to_string()),
                _ => {}
            }
        }
        Ok(())
    })();
    let error = result.err().unwrap_or_else(|| "TCI session closed".into());
    *state.error.lock().unwrap() = Some(error.clone());
    state.live.store(false, Ordering::Release);
    let _ = socket.send(Message::Text(
        format!("trx:{receiver},false;audio_stop:{receiver};").into(),
    ));
    let _ = socket.get_mut().shutdown(Shutdown::Both);
    if let Some((command, _)) = pending {
        let _ = command.reply.send(Err(error));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SoundcardConfig, SoundcardRigBackend};
    use ohf_l2::L2RigBackend;
    use std::net::TcpListener;

    fn packet(kind: u32, receiver: u32, count: u32, samples: &[f32]) -> Vec<u8> {
        let mut bytes = vec![0; 64];
        for (i, value) in [
            (0, receiver),
            (1, RATE),
            (2, 3),
            (5, samples.len() as u32),
            (6, kind),
            (7, 2),
            (8, count),
        ] {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        if kind != 3 {
            for sample in samples {
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
        }
        bytes
    }
    enum Action {
        Rx(Vec<f32>),
        RxPaced(Vec<f32>),
        Close,
        Stall,
        Malformed,
    }
    struct Mock {
        port: u16,
        action: mpsc::Sender<Action>,
        audio: mpsc::Receiver<Vec<f32>>,
        commands: mpsc::Receiver<String>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }
    impl Mock {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let (action, actions) = mpsc::channel();
            let (audio_tx, audio) = mpsc::sync_channel(256);
            let (cmd_tx, commands) = mpsc::channel();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_worker = stop.clone();
            let thread = thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_millis(5)))
                    .unwrap();
                stream.set_write_timeout(Some(TIMEOUT)).unwrap();
                let mut socket = tungstenite::accept(stream).unwrap();
                let mut keyed = false;
                let mut chrono = true;
                let mut last = Instant::now();
                while !stop_worker.load(Ordering::Acquire) {
                    if let Ok(action) = actions.try_recv() {
                        match action {
                            Action::Rx(samples) => {
                                for chunk in samples.chunks(2048) {
                                    if socket
                                        .send(Message::Binary(packet(1, 0, 0, chunk).into()))
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                            }
                            Action::RxPaced(samples) => {
                                for chunk in samples.chunks(2048) {
                                    if socket
                                        .send(Message::Binary(packet(1, 0, 0, chunk).into()))
                                        .is_err()
                                    {
                                        return;
                                    }
                                    thread::sleep(Duration::from_millis(21));
                                }
                            }
                            Action::Close => {
                                let _ = socket.close(None);
                                return;
                            }
                            Action::Stall => chrono = false,
                            Action::Malformed => {
                                let _ = socket.send(Message::Binary(vec![0; 10].into()));
                            }
                        }
                    }
                    if keyed && chrono && last.elapsed() >= Duration::from_millis(20) {
                        // AetherSDR header-only chrono: 2048 scalar float samples, 1024 stereo frames.
                        if socket
                            .send(Message::Binary(packet(3, 0, 0, &vec![0.0; 2048]).into()))
                            .is_err()
                        {
                            return;
                        }
                        last = Instant::now();
                    }
                    match socket.read() {
                        Ok(Message::Text(text)) => {
                            for command in text.split(';').filter(|c| !c.is_empty()) {
                                let _ = cmd_tx.send(command.to_string());
                                let response = if command == "vfo:0,0" {
                                    "vfo:0,0,14105000".to_string()
                                } else if command.starts_with("trx:") {
                                    keyed = command.contains(",true");
                                    command.trim_end_matches(",tci").to_string()
                                } else {
                                    command.to_string()
                                };
                                if socket
                                    .send(Message::Text(format!("{response};").into()))
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                        Ok(Message::Binary(bytes)) => {
                            assert_eq!(bytes.len(), 64 + 2048 * 4);
                            assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 2);
                            let samples = bytes[64..]
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .map(|v| f32::from_le_bytes(*v))
                                .collect();
                            let _ = audio_tx.try_send(samples);
                        }
                        Ok(Message::Close(_)) => return,
                        Err(tungstenite::Error::Io(e))
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                            ) => {}
                        Err(_) => return,
                        _ => {}
                    }
                }
            });
            Self {
                port,
                action,
                audio,
                commands,
                stop,
                thread: Some(thread),
            }
        }
        fn session(&self) -> Arc<TciAudioSession> {
            TciAudioSession::connect("127.0.0.1", self.port, 0).unwrap()
        }
        fn nonzero(&self) -> Vec<f32> {
            let deadline = Instant::now() + TIMEOUT;
            while Instant::now() < deadline {
                if let Ok(samples) = self.audio.recv_timeout(Duration::from_millis(100)) {
                    if samples.iter().any(|v| v.abs() > 0.001) {
                        return samples;
                    }
                }
            }
            panic!("no nonzero TX audio received");
        }
    }
    impl Drop for Mock {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.thread.take() {
                h.join().unwrap();
            }
        }
    }

    #[test]
    fn header_validates_aethersdr_layout_and_bounds() {
        let frame = packet(3, 1, 77, &[0.0; 2048]);
        let header = Header::read(&frame).unwrap();
        assert_eq!(header.receiver, 1);
        assert_eq!(header.length, 2048);
        for (offset, value) in [
            (4, 24000_u32),
            (8, 0),
            (12, 1),
            (20, u32::MAX),
            (28, 0),
            (20, 3),
        ] {
            let mut bad = frame.clone();
            bad[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            assert!(Header::read(&bad).is_err());
        }
        assert!(Header::read(&frame[..32]).is_err());
        assert!(Header::read(&packet(1, 0, 0, &[0.0; 16])[..80]).is_err());
    }

    #[test]
    fn session_negotiates_rx_and_chrono_driven_tx_then_disconnects() {
        let mock = Mock::start();
        let session = mock.session();
        let (rx_tx, rx) = mpsc::channel();
        session.set_rx(Some(Box::new(move |samples| {
            let _ = rx_tx.send(samples.to_vec());
        })));
        mock.action
            .send(Action::Rx(vec![0.25, 0.75, -0.5, 0.5]))
            .unwrap();
        assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), vec![0.5, 0.0]);
        session.set_tx(Some(Box::new(|samples, channels| {
            assert_eq!(channels, 2);
            samples.fill(0.125);
        })));
        assert!(session.set_ptt(true).unwrap());
        assert!(mock.nonzero().iter().all(|v| *v == 0.125));
        assert!(mock.commands.try_iter().any(|c| c == "trx:0,true,tci"));
        assert!(session.set_ptt(false).unwrap());
        mock.action.send(Action::Close).unwrap();
        let deadline = Instant::now() + TIMEOUT;
        while session.is_live() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!session.is_live());
        assert!(session.set_ptt(true).is_err());
        session.close();
    }

    #[test]
    fn backend_uses_tci_without_devices_and_applies_gain_abort_and_rx_tap() {
        let mock = Mock::start();
        let session = mock.session();
        let backend = Arc::new(
            SoundcardRigBackend::open(SoundcardConfig {
                tci_audio: Some(session.clone()),
                ptt: Some(session.clone()),
                input_device: Some("NONEXISTENT INPUT".into()),
                output_device: Some("NONEXISTENT OUTPUT".into()),
                tx_gain: 0.25,
                ptt_lead_ms: 0.0,
                ptt_tail_ms: 0.0,
                ..Default::default()
            })
            .unwrap(),
        );
        let (tap_tx, tap) = mpsc::channel();
        backend.set_audio_tap(Some(Arc::new(move |samples, is_tx| {
            if !is_tx {
                let _ = tap_tx.send(samples.to_vec());
            }
        })));
        mock.action.send(Action::Rx(vec![0.125; 4800])).unwrap();
        assert!(tap
            .recv_timeout(TIMEOUT)
            .unwrap()
            .iter()
            .all(|v| *v == 0.125));
        let tx_backend = backend.clone();
        let tx = thread::spawn(move || tx_backend.transmit_continuous(&[0.5; 480], 5.0));
        let samples = mock.nonzero();
        let peak = samples
            .iter()
            .fold(0.0_f32, |peak, value| peak.max(value.abs()));
        assert!((peak - 0.125).abs() < 1e-6);
        backend.abort_tx();
        let outcome = tx.join().unwrap();
        assert!(outcome.keyed && outcome.aborted);
        // No audio from the aborted job can survive into a later over.
        session.set_ptt(true).unwrap();
        while mock.audio.try_recv().is_ok() {}
        let silence = mock.audio.recv_timeout(TIMEOUT).unwrap();
        assert!(silence.iter().all(|v| *v == 0.0));
        session.set_ptt(false).unwrap();
        backend.close();
    }

    #[test]
    fn rx_stream_delivers_an_encoded_modem_burst_to_detector_and_decoder() {
        let mock = Mock::start();
        let session = mock.session();
        let backend = SoundcardRigBackend::open(SoundcardConfig {
            tci_audio: Some(session.clone()),
            ptt: Some(session),
            ..Default::default()
        })
        .unwrap();
        let mut phy = ohf_phy::HarqPhyModem::default();
        let encoded = phy
            .encode_harq_burst(
                b"TCI RX TEST",
                ohf_proto::GearId::G2,
                "N4EAC",
                7,
                0,
                1500.0,
                -3.0,
            )
            .unwrap();
        let mut mono = vec![0.0; 48000];
        mono.extend_from_slice(&encoded.usb_audio);
        mono.resize(mono.len() + 48000, 0.0);
        let stereo = mono.iter().flat_map(|v| [*v as f32, *v as f32]).collect();
        mock.action.send(Action::RxPaced(stereo)).unwrap();
        let received = backend
            .receive(Duration::from_secs(8))
            .expect("TCI waveform should reach burst detector");
        let decoded = phy.decode_harq_usb_audio(
            &received.audio,
            received.fs_hz,
            received.carrier_hz,
            received.mode_hint,
            250.0,
            None,
            3,
        );
        assert!(decoded.payload_ok);
        assert_eq!(decoded.payload, b"TCI RX TEST");
        backend.close();
    }

    #[test]
    fn oneshot_tx_completes_and_disconnect_during_tx_aborts() {
        let mock = Mock::start();
        let session = mock.session();
        let backend = Arc::new(
            SoundcardRigBackend::open(SoundcardConfig {
                tci_audio: Some(session.clone()),
                ptt: Some(session.clone()),
                ptt_lead_ms: 0.0,
                tx_gain: 0.25,
                ..Default::default()
            })
            .unwrap(),
        );
        backend.transmit(&[], &[0.4; 2400]);
        assert!(backend.was_tx_keyed());
        assert!(!backend.was_tx_aborted());
        let samples = mock.nonzero();
        let peak = samples
            .iter()
            .fold(0.0_f32, |peak, value| peak.max(value.abs()));
        assert!((peak - 0.1).abs() < 1e-6);
        let b = backend.clone();
        let tx = thread::spawn(move || b.transmit_continuous(&[0.5; 480], 5.0));
        mock.nonzero();
        mock.action.send(Action::Close).unwrap();
        let outcome = tx.join().unwrap();
        assert!(outcome.aborted);
        backend.transmit(&[], &[0.4; 2400]);
        assert!(!backend.was_tx_keyed());
        assert!(backend.was_tx_aborted());
        backend.close();
    }

    #[test]
    fn gain_five_reaches_tci_audio_at_startup_and_after_live_adjustment() {
        let mock = Mock::start();
        let session = mock.session();
        let backend = SoundcardRigBackend::open(SoundcardConfig {
            tci_audio: Some(session),
            tx_gain: 5.0,
            ptt_lead_ms: 0.0,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(backend.get_tx_gain(), 5.0);
        for (gain, peak_expected) in [(5.0, 0.1_f32), (2.0, 0.04_f32)] {
            assert_eq!(backend.set_tx_gain(gain), gain);
            while mock.audio.try_recv().is_ok() {}
            backend.transmit(&[], &[0.02; 2400]);
            assert!(!backend.was_tx_aborted());
            let peak = mock.nonzero().iter().fold(0.0_f32, |p, v| p.max(v.abs()));
            assert!((peak - peak_expected).abs() < 1e-6);
        }
        assert_eq!(backend.set_tx_gain(8.0), 5.0);
        backend.close();
    }

    #[test]
    fn aethersdr_26_12_3_zero_reserved_chrono_streams_beyond_stall_timeout() {
        // Released AetherSDR 26.12.3 zero-fills words 8..15. Every chrono is
        // a new clock tick even though the entire header can be identical.
        let mock = Mock::start();
        let session = mock.session();
        let backend = SoundcardRigBackend::open(SoundcardConfig {
            tci_audio: Some(session),
            ptt_lead_ms: 120.0,
            ..Default::default()
        })
        .unwrap();
        let result = backend.transmit_continuous(&[0.5; 480], 3.0);
        assert!(result.keyed);
        assert!(
            !result.aborted,
            "identical valid chrono headers must continue pacing TX"
        );
        assert!(result.timed_out && result.elapsed_sec >= 3.0);
        assert!(mock.nonzero().iter().any(|v| v.abs() > 0.01));
        backend.close();
    }

    #[test]
    fn stalled_chrono_and_malformed_frames_fail_closed() {
        for action in [Action::Stall, Action::Malformed] {
            let mock = Mock::start();
            let session = mock.session();
            session.set_ptt(true).unwrap();
            mock.action.send(action).unwrap();
            let deadline = Instant::now() + TIMEOUT + Duration::from_secs(1);
            while session.is_live() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(!session.is_live());
            assert!(session.set_ptt(true).is_err());
            session.close();
        }
    }
}
