//! TCI WebSocket CAT/PTT control. Audio remains on the selected soundcard.
//! A lost or unresponsive session is latched closed; restarting the modem is required.
//! No reconnect can replay a previous PTT request.

use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::ptt::{PttDriver, PttError};
use tungstenite::{Message, WebSocket};

const TIMEOUT: Duration = Duration::from_millis(1000);

pub struct TciPtt {
    socket: Mutex<Option<WebSocket<TcpStream>>>,
    receiver: u8,
}

impl TciPtt {
    pub fn connect(host: &str, port: u16, receiver: u8) -> Result<Self, PttError> {
        if host.trim().is_empty() || port == 0 || receiver > 1 {
            return Err(PttError::InvalidConfig(
                "TCI requires host, nonzero port and receiver 0 or 1".into(),
            ));
        }
        let addr = (host, port)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| PttError::InvalidConfig("TCI host has no addresses".into()))?;
        let stream = TcpStream::connect_timeout(&addr, TIMEOUT)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        let config = tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(1024 * 1024))
            .max_frame_size(Some(1024 * 1024));
        let (socket, _) =
            tungstenite::client::client_with_config(format!("ws://{addr}/"), stream, Some(config))
                .map_err(|e| PttError::Protocol(e.to_string()))?;
        let driver = Self {
            socket: Mutex::new(Some(socket)),
            receiver,
        };
        // Verify the selected receiver answers before allowing the daemon to start.
        if driver.get_dial_freq_hz().is_none() {
            driver.close();
            return Err(PttError::Protocol(
                "TCI receiver did not report a valid VFO frequency".into(),
            ));
        }
        Ok(driver)
    }

    fn request<T>(
        &self,
        command: String,
        mut parse: impl FnMut(&str) -> Option<T>,
    ) -> Result<T, PttError> {
        let mut guard = self.socket.lock().unwrap_or_else(|e| e.into_inner());
        let socket = guard
            .as_mut()
            .ok_or_else(|| PttError::Protocol("TCI disconnected; restart modem".into()))?;
        let result = (|| {
            socket
                .send(Message::Text(command.into()))
                .map_err(protocol_error)?;
            let deadline = Instant::now() + TIMEOUT;
            while Instant::now() < deadline {
                socket.get_mut().set_read_timeout(Some(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .max(Duration::from_millis(1)),
                ))?;
                match socket.read().map_err(protocol_error)? {
                    Message::Text(text) => {
                        for command in text.split(';') {
                            if let Some(value) = parse(command.trim()) {
                                return Ok(value);
                            }
                        }
                    }
                    Message::Ping(_) => socket.flush().map_err(protocol_error)?,
                    Message::Close(_) => {
                        return Err(PttError::Protocol("TCI server closed connection".into()))
                    }
                    _ => {}
                }
            }
            Err(PttError::Protocol("TCI response timed out".into()))
        })();
        if result.is_err() {
            // Best effort unkey before discarding a failed session. Do not reconnect and key.
            let _ = socket.send(Message::Text(
                format!("trx:{},false;", self.receiver).into(),
            ));
            let _ = socket.get_mut().shutdown(Shutdown::Both);
            *guard = None;
        }
        result
    }
}

fn protocol_error(e: tungstenite::Error) -> PttError {
    PttError::Protocol(e.to_string())
}

fn arguments<'a>(command: &'a str, name: &str) -> Option<Vec<&'a str>> {
    let (key, args) = command.split_once(':')?;
    key.eq_ignore_ascii_case(name)
        .then(|| args.split(',').map(str::trim).collect())
}

fn frequency(command: &str, receiver: u8) -> Option<f64> {
    let args = arguments(command, "vfo")?;
    if args.len() != 3 || args[0].parse::<u8>().ok()? != receiver || args[1] != "0" {
        return None;
    }
    let hz = args[2].parse::<f64>().ok()?;
    (hz.is_finite() && hz > 0.0).then_some(hz)
}

impl PttDriver for TciPtt {
    fn supports_cat(&self) -> bool {
        true
    }

    fn set_ptt(&self, on: bool) -> Result<bool, PttError> {
        self.request(format!("trx:{},{on};", self.receiver), |command| {
            let args = arguments(command, "trx")?;
            if args.len() < 2 || args[0].parse::<u8>().ok()? != self.receiver {
                return None;
            }
            args[1]
                .eq_ignore_ascii_case(if on { "true" } else { "false" })
                .then_some(true)
        })
    }

    fn get_dial_freq_hz(&self) -> Option<f64> {
        self.request(format!("vfo:{},0;", self.receiver), |c| {
            frequency(c, self.receiver)
        })
        .ok()
    }

    fn set_dial_freq_hz(&self, hz: f64) -> bool {
        if !hz.is_finite() || hz <= 0.0 {
            return false;
        }
        let hz = hz.round();
        self.request(format!("vfo:{},0,{hz:.0};", self.receiver), |c| {
            frequency(c, self.receiver).filter(|value| (*value - hz).abs() < 0.5)
        })
        .is_ok()
    }

    fn rig_info(&self) -> (Option<i64>, Option<String>) {
        (None, Some("TCI control".into()))
    }

    fn close(&self) {
        let mut guard = self.socket.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut socket) = guard.take() {
            let _ = socket.send(Message::Text(
                format!("trx:{},false;", self.receiver).into(),
            ));
            let _ = socket.close(None);
            let _ = socket.get_mut().shutdown(Shutdown::Both);
        }
    }
}

impl Drop for TciPtt {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn frequency_filters_receiver_channel_and_invalid_values() {
        assert_eq!(frequency("VFO:1,0,14105000", 1), Some(14105000.0));
        for command in [
            "vfo:0,0,14105000",
            "vfo:1,1,14105000",
            "vfo:1,0,NaN",
            "vfo:1,0,-1",
            "vfo:1,0",
        ] {
            assert_eq!(frequency(command, 1), None);
        }
    }

    #[test]
    fn mock_server_controls_selected_receiver_and_unkeys_on_close() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            for (request, response) in [
                (
                    "vfo:1,0;",
                    "protocol:ExpertSDR3,2.0;vfo:0,0,7000000;vfo:1,0,14105000;",
                ),
                ("vfo:1,0,14106000;", "vfo:1,0,14106000;"),
                ("trx:1,true;", "trx:0,true;trx:1,true;"),
                ("trx:1,false;", "trx:1,false;"),
            ] {
                assert_eq!(socket.read().unwrap().into_text().unwrap(), request);
                socket.send(Message::Text(response.into())).unwrap();
            }
            assert_eq!(socket.read().unwrap().into_text().unwrap(), "trx:1,false;");
        });
        let driver = TciPtt::connect("127.0.0.1", port, 1).unwrap();
        assert!(driver.set_dial_freq_hz(14106000.0));
        assert!(driver.set_ptt(true).unwrap());
        assert!(driver.set_ptt(false).unwrap());
        driver.close();
        server.join().unwrap();
    }

    #[test]
    fn missing_ack_times_out_unkeys_and_latches_session_closed() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            socket.read().unwrap();
            socket
                .send(Message::Text("vfo:0,0,14105000;".into()))
                .unwrap();
            assert_eq!(socket.read().unwrap().into_text().unwrap(), "trx:0,true;");
            // A different receiver's acknowledgement cannot complete this request.
            socket.send(Message::Text("trx:1,true;".into())).unwrap();
            assert_eq!(socket.read().unwrap().into_text().unwrap(), "trx:0,false;");
        });
        let driver = TciPtt::connect("127.0.0.1", port, 0).unwrap();
        assert!(driver.set_ptt(true).is_err());
        assert!(driver.set_ptt(true).is_err());
        server.join().unwrap();
    }

    #[test]
    fn disconnected_session_cannot_rekey() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            socket.read().unwrap();
            socket
                .send(Message::Text("vfo:0,0,14105000;".into()))
                .unwrap();
            socket.close(None).unwrap();
        });
        let driver = TciPtt::connect("127.0.0.1", port, 0).unwrap();
        server.join().unwrap();
        assert!(driver.set_ptt(true).is_err());
        assert!(driver.set_ptt(true).is_err());
    }
}
