//! Test helpers shared by frontend crates (`ohf-tui`, `ohf-gui`): a scripted fake daemon that
//! records every control command it receives. Not part of the supported API.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::Value;

use crate::client::OhfConnection;

/// Commands received by a [`FakeDaemon`], in order.
pub type CmdLog = Arc<Mutex<Vec<Value>>>;

pub struct FakeDaemon;

impl FakeDaemon {
    /// Start a one-connection fake daemon on 127.0.0.1 and return a client connected to it plus
    /// the command log. `reply` builds each response from the received command (its `cmd` field
    /// is echoed if the reply has none).
    pub fn spawn(reply: impl Fn(&Value) -> Value + Send + 'static) -> (OhfConnection, CmdLog) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake daemon");
        let port = listener.local_addr().unwrap().port();
        let log: CmdLog = Arc::new(Mutex::new(Vec::new()));
        let log_c = Arc::clone(&log);
        thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let mut writer = stream.try_clone().unwrap();
            let reader = BufReader::new(stream);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let Ok(cmd) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let mut resp = reply(&cmd);
                if resp.get("cmd").is_none() {
                    resp["cmd"] = cmd.get("cmd").cloned().unwrap_or(Value::Null);
                }
                log_c.lock().unwrap().push(cmd);
                if writeln!(writer, "{resp}").is_err() {
                    break;
                }
            }
        });
        let conn = OhfConnection::connect(
            "127.0.0.1",
            port,
            0,
            0,
            Arc::new(|_| {}),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        )
        .expect("connect to fake daemon");
        (conn, log)
    }

    /// Wait up to 5 s for a command named `name` to arrive.
    pub fn wait_for_cmd(log: &CmdLog, name: &str) -> Option<Value> {
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(5) {
            if let Some(v) = log
                .lock()
                .unwrap()
                .iter()
                .find(|v| v.get("cmd").and_then(Value::as_str) == Some(name))
            {
                return Some(v.clone());
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        None
    }
}
