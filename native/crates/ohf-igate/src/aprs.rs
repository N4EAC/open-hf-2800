//! Pure APRS-IS TNC2 packet formatters + blocking TCP transport with timeouts.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::model::{aprs_is_callsign, grid_to_lat_lon, sanitize_aprs_text, OhfdDecodeEvent};

pub const DEFAULT_APRS_HOST: &str = "rotate.aprs2.net";
pub const DEFAULT_APRS_PORT: u16 = 14580;
pub const APRS_TOCALL: &str = "APOHF1";
/// APRS-IS servers send a `# keepalive` comment about every 20 s; a verified connection that has
/// been silent for this long is treated as dead and re-established before the next packet.
const APRS_IS_RX_SILENCE_LIMIT: Duration = Duration::from_secs(90);

/// Returns `true` for the public APRS-IS tier-2 network (blocked under simulated `--backend udp`).
pub fn is_public_aprs_host(host: &str) -> bool {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    h == "aprs2.net" || h.ends_with(".aprs2.net") || h == "aprs.net" || h.ends_with(".aprs.net")
}

/// Format an APRS-IS login line (`user CALL pass CODE vers APP VER`).
pub fn format_aprs_login(
    callsign: &str,
    passcode: &str,
    app_name: &str,
    app_ver: &str,
    filter: Option<&str>,
) -> String {
    let call = sanitize_aprs_text(&callsign.trim().to_ascii_uppercase(), 15);
    let pass = sanitize_aprs_text(passcode.trim(), 16);
    let app = sanitize_aprs_text(app_name, 32);
    let ver = sanitize_aprs_text(app_ver, 32);
    match filter.map(str::trim).filter(|f| !f.is_empty()) {
        Some(f) => format!(
            "user {call} pass {pass} vers {app} {ver} filter {}\r\n",
            sanitize_aprs_text(f, 64)
        ),
        None => format!("user {call} pass {pass} vers {app} {ver}\r\n"),
    }
}

fn format_aprs_lat_lon(lat: f64, lon: f64) -> (String, String) {
    let lat_hem = if lat >= 0.0 { 'N' } else { 'S' };
    let lat_abs = if lat.is_finite() { lat.abs().min(90.0) } else { 0.0 };
    let lat_total = (lat_abs * 6000.0).round() as u32;
    let lat_deg = (lat_total / 6000).min(90);
    let lat_min_h = if lat_deg == 90 { 0 } else { lat_total % 6000 };
    let lat_s = format!(
        "{lat_deg:02}{:02}.{:02}{lat_hem}",
        lat_min_h / 100,
        lat_min_h % 100
    );

    let lon_hem = if lon >= 0.0 { 'E' } else { 'W' };
    let lon_abs = if lon.is_finite() { lon.abs().min(180.0) } else { 0.0 };
    let lon_total = (lon_abs * 6000.0).round() as u32;
    let lon_deg = (lon_total / 6000).min(180);
    let lon_min_h = if lon_deg == 180 { 0 } else { lon_total % 6000 };
    let lon_s = format!(
        "{lon_deg:03}{:02}.{:02}{lon_hem}",
        lon_min_h / 100,
        lon_min_h % 100
    );
    (lat_s, lon_s)
}

fn expand_grid_with_suffix(ev: &OhfdDecodeEvent) -> Option<String> {
    let base = ev.grid.as_deref()?.trim();
    if base.len() == 6 {
        if let Some(suf) = ev.payload.get("grid8_suffix").and_then(|v| v.as_u64()) {
            if suf <= 99 {
                return Some(format!("{base}{suf:02}"));
            }
        }
    }
    Some(base.to_owned())
}

fn common_comment(ev: &OhfdDecodeEvent) -> String {
    let mut parts = vec![
        sanitize_aprs_text(&ev.mode, 12),
        format!("{:+.1}dB", ev.snr_2500_db),
    ];
    if let Some(p) = ev.power_dbm {
        parts.push(format!("{p:+}dBm"));
    }
    if ev.drift_hz_per_min.abs() >= 0.05 {
        parts.push(format!("{:+.1}Hz/m", ev.drift_hz_per_min));
    }
    if let Some(f) = ev.rf_freq_hz.filter(|f| f.is_finite() && *f >= 100_000.0) {
        parts.push(format!("{:.4}MHz", f / 1e6));
    }
    parts.join(" ")
}

/// Convert a decoded [`OhfdDecodeEvent`] into an APRS-IS TNC2 packet line (without CRLF),
/// or `None` if the frame should not be injected (e.g., a source APRS-IS would reject, such as a
/// portable `/P` or >9-character call, or opaque schema `7`).
pub fn format_ohfd_aprs_packet(ev: &OhfdDecodeEvent, igate_call: &str) -> Option<String> {
    let src = aprs_is_callsign(&ev.full_callsign)?;
    let igate = aprs_is_callsign(igate_call)?;
    // Receive-only RF->IS IGate uses qAO (no TCPIP*, which marks internet-originated frames).
    let path = format!("qAO,{igate}");
    let base_cmt = common_comment(ev);

    let info = match ev.schema {
        // Schema 0: Beacon
        0 => {
            let tag = ev
                .payload
                .get("tag")
                .and_then(|v| v.as_str())
                .map(|s| sanitize_aprs_text(s.trim(), 12))
                .unwrap_or_default();
            let cmt = if tag.is_empty() {
                base_cmt
            } else {
                format!("{tag} {base_cmt}")
            };
            if let Some((lat, lon)) = ev.grid.as_deref().and_then(grid_to_lat_lon) {
                let (la, lo) = format_aprs_lat_lon(lat, lon);
                format!("!{la}/{lo}-{cmt}")
            } else {
                format!(">{cmt}")
            }
        }
        // Schema 1: Balloon (8-char grid refinement + altitude in ft + temp/V/kt)
        1 => {
            // Skip stale/pre-GPS-lock positions so APRS-IS doesn't plot an old fix as live.
            if ev.payload.get("gps_live").and_then(|v| v.as_bool()) == Some(false) {
                return None;
            }
            let grid_s = expand_grid_with_suffix(ev)?;
            let (lat, lon) = grid_to_lat_lon(&grid_s)?;
            let (la, lo) = format_aprs_lat_lon(lat, lon);
            let mut extras = Vec::new();
            let alt_part = ev
                .payload
                .get("altitude_m")
                .and_then(|v| v.as_u64())
                .map(|m| {
                    let ft = ((m as f64) * 3.28084).round().clamp(0.0, 999_999.0) as u32;
                    format!("/A={ft:06}")
                })
                .unwrap_or_default();
            if let Some(t) = ev.payload.get("temp_c").and_then(|v| v.as_i64()) {
                extras.push(format!("{t}C"));
            }
            if let Some(mv) = ev.payload.get("voltage_mv").and_then(|v| v.as_u64()) {
                extras.push(format!("{:.2}V", mv as f64 / 1000.0));
            }
            if let Some(kt) = ev.payload.get("speed_kt").and_then(|v| v.as_u64()) {
                extras.push(format!("{kt}kt"));
            }
            let tail = if extras.is_empty() {
                base_cmt
            } else {
                format!("{} {base_cmt}", extras.join(" "))
            };
            format!("!{la}/{lo}O{alt_part} {tail}")
        }
        // Schema 2: Weather station
        2 => {
            let (lat, lon) = ev.grid.as_deref().and_then(grid_to_lat_lon)?;
            let (la, lo) = format_aprs_lat_lon(lat, lon);
            let wind = ev
                .payload
                .get("wind_kt")
                .and_then(|v| v.as_u64())
                .map(|kt| {
                    let mph = ((kt as f64) * 1.15078).round().clamp(0.0, 999.0) as u32;
                    format!("{mph:03}")
                })
                .unwrap_or_else(|| "...".to_owned());
            let temp = ev
                .payload
                .get("temp_c")
                .and_then(|v| v.as_i64())
                .map(|c| {
                    let f = ((c as f64) * 9.0 / 5.0 + 32.0).round().clamp(-99.0, 999.0) as i32;
                    if f < 0 {
                        format!("-{:02}", (-f).min(99))
                    } else {
                        format!("{f:03}")
                    }
                })
                .unwrap_or_else(|| "...".to_owned());
            let hum = ev
                .payload
                .get("humidity_pct")
                .and_then(|v| v.as_u64())
                .map(|h| {
                    if h >= 100 {
                        "00".to_owned()
                    } else if h == 0 {
                        // In APRS 1.01 Ch. 12, h00 means 100% RH; report unavailable instead.
                        "..".to_owned()
                    } else {
                        format!("{h:02}")
                    }
                })
                .unwrap_or_else(|| "..".to_owned());
            let baro = ev
                .payload
                .get("pressure_hpa")
                .and_then(|v| v.as_u64())
                .map(|hp| format!("{:05}", (hp * 10).min(99_999)))
                .unwrap_or_else(|| ".....".to_owned());
            let vbat = ev
                .payload
                .get("voltage_v")
                .and_then(|v| v.as_f64())
                .map(|v| format!(" {v:.1}V"))
                .unwrap_or_default();
            format!("!{la}/{lo}_.../{wind}g...t{temp}h{hum}b{baro}{vbat} {base_cmt}")
        }
        // Schema 3: Native APRS T# telemetry
        3 => {
            let mut ch = [0u64; 4];
            if let Some(arr) = ev.payload.get("ch").and_then(|v| v.as_array()) {
                for (i, slot) in ch.iter_mut().enumerate() {
                    *slot = arr.get(i).and_then(|v| v.as_u64()).unwrap_or(0).min(255);
                }
            }
            let dbits = ev
                .payload
                .get("digital_bits")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                & 0x3f;
            format!(
                "T#{:03},{:03},{:03},{:03},{:03},000,{dbits:06b}00",
                ev.seq, ch[0], ch[1], ch[2], ch[3]
            )
        }
        // Schema 4: ShortText
        4 => {
            let txt = ev
                .payload
                .get("text")
                .and_then(|v| v.as_str())
                .map(|s| sanitize_aprs_text(s, 32))
                .unwrap_or_default();
            let cat = ev.payload.get("category").and_then(|v| v.as_u64()).unwrap_or(0);
            format!(">{base_cmt} [c{cat}] {txt}")
        }
        // Schema 5: ExtendedCall (`full_callsign` already includes the suffix)
        5 => format!(">{src} {base_cmt}"),
        // Schema 6: PrecisionPos (6-char coarse grid + sub-square offsets)
        6 => {
            let g_raw = ev.grid.as_deref()?.trim();
            if g_raw.len() != 6 {
                return None;
            }
            let (lat, lon) = grid_to_lat_lon(g_raw)?;
            let dlat = ev
                .payload
                .get("lat_sub7")
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite())
                .unwrap_or(64.0);
            let dlon = ev
                .payload
                .get("lon_sub7")
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite())
                .unwrap_or(64.0);
            let lat_adj = (lat - 1.0 / 48.0 + (dlat / 128.0) * (1.0 / 24.0)).clamp(-90.0, 90.0);
            let lon_adj = (lon - 1.0 / 24.0 + (dlon / 128.0) * (2.0 / 24.0)).clamp(-180.0, 180.0);
            let (la, lo) = format_aprs_lat_lon(lat_adj, lon_adj);
            let course = (ev.payload.get("course_deg6").and_then(|v| v.as_u64()).unwrap_or(0) * 6).min(360);
            let spd = ev.payload.get("speed_kt").and_then(|v| v.as_u64()).unwrap_or(0).min(999);
            let mut extras = Vec::new();
            if let Some(tc) = ev.payload.get("temp_c").and_then(|v| v.as_i64()) {
                extras.push(format!("{tc}C"));
            }
            if let Some(mv) = ev.payload.get("voltage_mv").and_then(|v| v.as_u64()) {
                extras.push(format!("{:.2}V", mv as f64 / 1000.0));
            }
            let cmt = if extras.is_empty() {
                base_cmt
            } else {
                format!("{} {base_cmt}", extras.join(" "))
            };
            format!("!{la}/{lo}>{course:03}/{spd:03} {cmt}")
        }
        // Schema 7 (Raw opaque bits) stays off APRS-IS
        _ => return None,
    };

    Some(format!("{src}>{APRS_TOCALL},{path}:{info}"))
}

/// Sanitize and re-path an incoming `StreamId::Aprs` TNC2 payload for RF->IS APRS-IS injection.
/// Rejects empty, oversized, self-originated, or third-party (`}`) smuggled frames, sources
/// APRS-IS would reject, and Mic-E frames (see below).
pub fn format_tnc2_relay_packet(src_call: &str, raw_payload: &[u8], igate_call: &str) -> Option<String> {
    let src = aprs_is_callsign(src_call)?;
    let igate = aprs_is_callsign(igate_call)?;
    let info_raw = std::str::from_utf8(raw_payload).ok()?;
    let info = sanitize_aprs_text(info_raw.trim(), 256);
    if info.is_empty() || info.starts_with('}') {
        return None;
    }
    // Require a recognized APRS Data Type Identifier (position, status, message, telemetry, object, etc.).
    // Mic-E (`` ` `` / `'`) is excluded: it encodes latitude, N/S, E/W and message bits in the
    // AX.25 destination, which `StreamId::Aprs` does not carry and this relay replaces with
    // `APOHF1`, so a relayed Mic-E frame would be undecodable or plot a bogus position.
    let first = info.as_bytes()[0];
    let valid_dti = matches!(
        first,
        b'!' | b'/' | b'=' | b'@' | b'>' | b':' | b';' | b')' | b'T' | b'_' | b'$'
    );
    if !valid_dti {
        return None;
    }
    Some(format!("{src}>{APRS_TOCALL},qAO,{igate}:{info}"))
}

/// Transport abstraction for APRS-IS (enables offline loopback testing).
pub trait AprsIsTransport: Send {
    fn send_packet(&mut self, packet_line: &str) -> Result<(), String>;
    /// Update the APRS-IS login callsign (no-op for transports without a login).
    fn set_login_callsign(&mut self, _callsign: &str) {}
    fn close(&mut self) {}
}

/// Persistent blocking TCP client for APRS-IS (`rotate.aprs2.net:14580`).
pub struct TcpAprsIsTransport {
    host: String,
    port: u16,
    callsign: String,
    passcode: String,
    app_ver: String,
    stream: Option<TcpStream>,
    next_retry_at: Option<Instant>,
    /// Last time any byte (banner, logresp, keepalive) arrived on the current connection.
    last_rx: Instant,
}

impl TcpAprsIsTransport {
    pub fn new(host: String, port: u16, callsign: String, passcode: String, app_ver: String) -> Self {
        Self {
            host,
            port,
            callsign,
            passcode,
            app_ver,
            stream: None,
            next_retry_at: None,
            last_rx: Instant::now(),
        }
    }

    /// Change the login callsign (e.g. after a live `MYCALL`); forces a fresh login.
    pub fn set_login_callsign(&mut self, callsign: &str) {
        if !self.callsign.eq_ignore_ascii_case(callsign.trim()) {
            self.callsign = callsign.trim().to_owned();
            self.stream = None;
        }
    }

    /// Discard everything the server has sent since the last call (keepalives) and report whether
    /// the connection still looks alive. A FIN/RST or a long silence drops the stream, so the next
    /// packet goes out on a fresh login instead of into a dead socket where it would be lost.
    fn drain_server_lines(&mut self) {
        let Some(s) = self.stream.as_mut() else { return };
        let mut alive = s.set_nonblocking(true).is_ok();
        let mut buf = [0u8; 2048];
        while alive {
            match s.read(&mut buf) {
                Ok(0) => alive = false,
                Ok(_) => self.last_rx = Instant::now(),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => alive = false,
            }
        }
        if alive && s.set_nonblocking(false).is_err() {
            alive = false;
        }
        if !alive || self.last_rx.elapsed() > APRS_IS_RX_SILENCE_LIMIT {
            self.stream = None;
        }
    }

    fn ensure_connected(&mut self) -> Result<&mut TcpStream, String> {
        if self.stream.is_none() {
            if let Some(until) = self.next_retry_at {
                if Instant::now() < until {
                    return Err("APRS-IS login backoff active".to_owned());
                }
            }
            let addrs: Vec<_> = (self.host.as_str(), self.port)
                .to_socket_addrs()
                .map_err(|e| format!("APRS-IS DNS error: {e}"))?
                .collect();
            if addrs.is_empty() {
                return Err("APRS-IS DNS returned no addresses".to_owned());
            }
            let mut last_err = None;
            let mut connected = None;
            for addr in addrs {
                match TcpStream::connect_timeout(&addr, Duration::from_secs(10)) {
                    Ok(stream) => {
                        connected = Some(stream);
                        break;
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            let mut s = connected.ok_or_else(|| {
                format!(
                    "APRS-IS connect failed: {}",
                    last_err
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "no reachable address".to_owned())
                )
            })?;
            let _ = s.set_read_timeout(Some(Duration::from_secs(8)));
            let _ = s.set_write_timeout(Some(Duration::from_secs(8)));
            let login = format_aprs_login(&self.callsign, &self.passcode, "open-hf-2800", &self.app_ver, None);
            s.write_all(login.as_bytes())
                .map_err(|e| format!("APRS-IS login write failed: {e}"))?;
            let _ = s.flush();
            // Bound each banner/logresp line to 512 bytes so a hostile endpoint cannot OOM the daemon.
            let mut reader = BufReader::new(s.try_clone().map_err(|e| format!("APRS-IS clone failed: {e}"))?);
            let mut saw_logresp = false;
            let mut buf = Vec::with_capacity(256);
            for _ in 0..8 {
                buf.clear();
                let n = (&mut reader)
                    .take(512)
                    .read_until(b'\n', &mut buf)
                    .map_err(|e| format!("APRS-IS login read failed: {e}"))?;
                if n == 0 {
                    self.next_retry_at = Some(Instant::now() + Duration::from_secs(30));
                    return Err("APRS-IS closed connection before logresp".to_owned());
                }
                let line = String::from_utf8_lossy(&buf);
                if line.starts_with("# logresp ") {
                    if line.contains(" unverified") {
                        self.next_retry_at = Some(Instant::now() + Duration::from_secs(120));
                        return Err("APRS-IS login returned unverified (check OHF_APRS_PASSCODE)".to_owned());
                    }
                    saw_logresp = true;
                    break;
                }
            }
            if !saw_logresp {
                self.next_retry_at = Some(Instant::now() + Duration::from_secs(30));
                return Err("APRS-IS did not send # logresp after login".to_owned());
            }
            self.next_retry_at = None;
            self.last_rx = Instant::now();
            self.stream = Some(s);
        }
        Ok(self.stream.as_mut().unwrap())
    }
}

impl AprsIsTransport for TcpAprsIsTransport {
    fn set_login_callsign(&mut self, callsign: &str) {
        TcpAprsIsTransport::set_login_callsign(self, callsign);
    }

    fn send_packet(&mut self, packet_line: &str) -> Result<(), String> {
        let clean = sanitize_aprs_text(packet_line, 510);
        if clean.is_empty() {
            return Ok(());
        }
        self.drain_server_lines();
        let s = self.ensure_connected()?;
        let wire = format!("{clean}\r\n");
        if let Err(e) = s.write_all(wire.as_bytes()).and_then(|()| s.flush()) {
            self.stream = None;
            return Err(format!("APRS-IS write failed: {e}"));
        }
        Ok(())
    }

    fn close(&mut self) {
        self.stream = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_event(schema: u8, payload: serde_json::Value) -> OhfdDecodeEvent {
        OhfdDecodeEvent {
            ts_utc: "2026-12-18T20:00:00Z".into(),
            frame_start_utc: None,
            reporter_callsign: "K7RX".into(),
            reporter_grid: "CN85".into(),
            mode: "OHFD60".into(),
            rf_freq_hz: Some(14_074_000.0),
            carrier_hz: 2600.0,
            snr_2500_db: -23.5,
            drift_hz_per_min: 0.4,
            decoder_stage: "BP".into(),
            full_callsign: "NT7S-11".into(),
            grid: Some("CN85kb".into()),
            power_dbm: Some(10),
            seq: 5,
            schema,
            payload,
            raw_hex: "00".repeat(15),
        }
    }

    #[test]
    fn formats_all_supported_ohfd_schemas_for_aprs_is() {
        let p0 = format_ohfd_aprs_packet(
            &sample_event(0, json!({"kind":"beacon","caps":1,"tag":"POTA"})),
            "K7RX",
        )
        .unwrap();
        assert!(p0.starts_with("NT7S-11>APOHF1,qAO,K7RX:!45"));
        assert!(!p0.contains("TCPIP*"));
        assert!(p0.contains("POTA OHFD60 -23.5dB +10dBm"));

        let p1 = format_ohfd_aprs_packet(
            &sample_event(
                1,
                json!({"kind":"balloon","grid8_suffix":42,"altitude_m":10000,"temp_c":-35,"voltage_mv":3900,"speed_kt":22}),
            ),
            "K7RX",
        )
        .unwrap();
        assert!(p1.contains("/A=032808"));
        assert!(p1.contains("-35C 3.90V 22kt"));

        let p2 = format_ohfd_aprs_packet(
            &sample_event(
                2,
                json!({"kind":"weather","temp_c":20,"humidity_pct":65,"pressure_hpa":1013,"wind_kt":10,"voltage_v":12.6}),
            ),
            "K7RX",
        )
        .unwrap();
        assert!(p2.contains("t068h65b10130"));

        let p3 = format_ohfd_aprs_packet(
            &sample_event(3, json!({"kind":"aprs_telemetry","ch":[1,2,3,4],"digital_bits":0b101010})),
            "K7RX",
        )
        .unwrap();
        assert!(p3.ends_with(":T#005,001,002,003,004,000,10101000"));

        let p4 = format_ohfd_aprs_packet(
            &sample_event(4, json!({"kind":"short_text","category":1,"text":"HI\r\nTEST"})),
            "K7RX",
        )
        .unwrap();
        assert!(!p4.contains('\r') && !p4.contains('\n'));
        assert!(p4.contains("HITEST"));

        let mut ev5 = sample_event(5, json!({"kind":"extended_call","call_suffix":"ABC"}));
        ev5.full_callsign = "NT7SABC-1".into();
        let p5 = format_ohfd_aprs_packet(&ev5, "K7RX").unwrap();
        assert!(p5.starts_with("NT7SABC-1>APOHF1,qAO,K7RX:>NT7SABC-1 OHFD60"), "{p5}");

        let p6 = format_ohfd_aprs_packet(
            &sample_event(6, json!({"kind":"precision_pos","lat_sub7":64,"lon_sub7":64,"course_deg6":15,"speed_kt":12})),
            "K7RX",
        )
        .unwrap();
        assert!(p6.contains(">090/012"));

        assert!(format_ohfd_aprs_packet(&sample_event(7, json!({"kind":"raw","bits38_hex":"0x1"})), "K7RX").is_none());
    }

    #[test]
    fn aprs_security_and_protocol_edge_cases() {
        // Trailing dots & bare aprs.net blocked under --backend udp
        assert!(is_public_aprs_host("rotate.aprs2.net."));
        assert!(is_public_aprs_host("APRS.NET."));
        assert!(!is_public_aprs_host("127.0.0.1"));

        // CRLF stripped from login callsign
        let login = format_aprs_login("K7RX\r\nFAKE>APRS:hi", "12345", "app", "1.0", None);
        assert_eq!(login.matches('\n').count(), 1);
        assert!(login.ends_with("\r\n"));

        // 60.00 minute carry
        let (la, lo) = format_aprs_lat_lon(45.99999, -122.99999);
        assert_eq!(la, "4600.00N");
        assert_eq!(lo, "12300.00W");

        // Humidity 0% -> h.. (never h00 which means 100%)
        let wx0 = format_ohfd_aprs_packet(
            &sample_event(2, json!({"kind":"weather","humidity_pct":0})),
            "K7RX",
        )
        .unwrap();
        assert!(wx0.contains("h.."), "got {wx0}");

        // Stale balloon gps_live=false skipped
        assert!(format_ohfd_aprs_packet(
            &sample_event(1, json!({"kind":"balloon","altitude_m":5000,"gps_live":false})),
            "K7RX",
        )
        .is_none());

        // TNC2 rejects third-party smuggling, invalid calls, and non-DTI text; accepts valid qAO
        assert!(format_tnc2_relay_packet("W7AW", b"}FORGED>APRS:boom", "K7RX").is_none());
        assert!(format_tnc2_relay_packet("W7AW", b"plain text", "K7RX").is_none());
        assert!(format_tnc2_relay_packet("--", b">status", "K7RX").is_none());
        assert!(format_tnc2_relay_packet("AA", b">status", "K7RX").is_none());
        let ok = format_tnc2_relay_packet("W7AW-9", b">hello", "K7RX").unwrap();
        assert_eq!(ok, "W7AW-9>APOHF1,qAO,K7RX:>hello");
    }

    /// PR #87 review: a server-side close must be noticed before the next packet is written,
    /// so that packet goes out on a fresh login instead of into the dead socket (lost but
    /// reported as sent).
    #[test]
    fn tcp_transport_reconnects_after_server_close_without_losing_the_next_packet() {
        use std::net::TcpListener;
        use std::sync::mpsc;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (got_tx, got_rx) = mpsc::channel::<(usize, String)>();
        let server = std::thread::spawn(move || {
            for conn_idx in 0..2 {
                let (s, _) = listener.accept().unwrap();
                let mut w = s.try_clone().unwrap();
                let mut r = BufReader::new(s);
                let mut line = String::new();
                r.read_line(&mut line).unwrap(); // login
                w.write_all(b"# logresp K7RX verified, server T2TEST\r\n").unwrap();
                line.clear();
                if r.read_line(&mut line).unwrap_or(0) > 0 {
                    got_tx.send((conn_idx, line.trim().to_owned())).unwrap();
                }
                // Connection 0: drop it after one packet (server restart / rotation).
            }
        });
        let mut t = TcpAprsIsTransport::new(
            "127.0.0.1".into(),
            port,
            "K7RX".into(),
            "12345".into(),
            "test".into(),
        );
        t.send_packet("K7RX>APOHF1:>one").unwrap();
        assert_eq!(got_rx.recv_timeout(Duration::from_secs(5)).unwrap(), (0, "K7RX>APOHF1:>one".into()));
        std::thread::sleep(Duration::from_millis(200)); // let the FIN arrive
        t.send_packet("K7RX>APOHF1:>two").unwrap();
        assert_eq!(
            got_rx.recv_timeout(Duration::from_secs(5)).expect("packet after server close was lost"),
            (1, "K7RX>APOHF1:>two".into())
        );
        server.join().unwrap();
    }

    /// PR #87 review: APRS-IS drops sources with `/` or more than 9 characters, so they must
    /// never be formatted (and counted as sent). ExtendedCall `full_callsign` carries the suffix.
    #[test]
    fn aprs_sources_aprs_is_would_reject_are_skipped() {
        for bad in ["NT7S/P-11", "W1AB/P", "VP2E/W1AB", "VK2FABCDE-1"] {
            let mut ev = sample_event(0, json!({"kind":"beacon","caps":0,"tag":""}));
            ev.full_callsign = bad.into();
            assert!(format_ohfd_aprs_packet(&ev, "K7RX").is_none(), "OHFD source {bad}");
            assert!(format_tnc2_relay_packet(bad, b">status", "K7RX").is_none(), "TNC2 source {bad}");
        }
        let mut ev5 = sample_event(5, json!({"kind":"extended_call","call_suffix":"/P"}));
        ev5.full_callsign = "NT7S/P-11".into();
        assert!(format_ohfd_aprs_packet(&ev5, "K7RX").is_none());
        // Portable igate call cannot appear in a qAO path either.
        let ev = sample_event(0, json!({"kind":"beacon","caps":0,"tag":""}));
        assert!(format_ohfd_aprs_packet(&ev, "K7RX/P").is_none());
        // 9-character alphanumeric calls are fine.
        let mut ok = sample_event(0, json!({"kind":"beacon","caps":0,"tag":""}));
        ok.full_callsign = "VK2FAB-11".into();
        assert!(format_ohfd_aprs_packet(&ok, "K7RX").is_some());
    }

    /// PR #87 review: Mic-E keeps its latitude in the AX.25 destination, which the relay
    /// replaces with `APOHF1`, so Mic-E info fields must not be relayed.
    #[test]
    fn mic_e_tnc2_frames_are_not_relayed() {
        assert!(format_tnc2_relay_packet("W7AW-9", b"`c]Sl!.>/]\"4(}=", "K7RX").is_none());
        assert!(format_tnc2_relay_packet("W7AW-9", b"'c]Sl!.>/]", "K7RX").is_none());
        assert!(format_tnc2_relay_packet("W7AW-9", b"!4530.00N/12240.00W>x", "K7RX").is_some());
    }
}
