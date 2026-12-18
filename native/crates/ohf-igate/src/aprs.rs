//! Pure APRS-IS TNC2 packet formatters + blocking TCP transport with timeouts.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use crate::model::{clean_callsign, grid_to_lat_lon, sanitize_aprs_text, OhfdDecodeEvent};

pub const DEFAULT_APRS_HOST: &str = "rotate.aprs2.net";
pub const DEFAULT_APRS_PORT: u16 = 14580;
pub const APRS_TOCALL: &str = "APOHF1";

/// Returns `true` for the public APRS-IS tier-2 network (blocked under simulated `--backend udp`).
pub fn is_public_aprs_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    h.ends_with(".aprs2.net") || h == "aprs2.net" || h.ends_with(".aprs.net")
}

/// Format an APRS-IS login line (`user CALL pass CODE vers APP VER`).
pub fn format_aprs_login(
    callsign: &str,
    passcode: &str,
    app_name: &str,
    app_ver: &str,
    filter: Option<&str>,
) -> String {
    let call = callsign.trim().to_ascii_uppercase();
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
    let lat_abs = lat.abs().min(90.0);
    let lat_deg = lat_abs.floor() as u32;
    let lat_min = (lat_abs - lat_deg as f64) * 60.0;
    let lat_s = format!("{lat_deg:02}{lat_min:05.2}{lat_hem}");

    let lon_hem = if lon >= 0.0 { 'E' } else { 'W' };
    let lon_abs = lon.abs().min(180.0);
    let lon_deg = lon_abs.floor() as u32;
    let lon_min = (lon_abs - lon_deg as f64) * 60.0;
    let lon_s = format!("{lon_deg:03}{lon_min:05.2}{lon_hem}");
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
/// or `None` if the frame should not be injected (e.g., invalid callsign or opaque schema `7`).
pub fn format_ohfd_aprs_packet(ev: &OhfdDecodeEvent, igate_call: &str) -> Option<String> {
    let src = clean_callsign(&ev.full_callsign)?;
    let igate = clean_callsign(igate_call)?;
    let path = format!("TCPIP*,qAR,{igate}");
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
                .map(|h| if h >= 100 { "00".to_owned() } else { format!("{h:02}") })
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
        // Schema 5: ExtendedCall
        5 => {
            let suf = ev
                .payload
                .get("call_suffix")
                .and_then(|v| v.as_str())
                .map(|s| sanitize_aprs_text(s, 8))
                .unwrap_or_default();
            format!(">{src}{suf} {base_cmt}")
        }
        // Schema 6: PrecisionPos (coarse grid + sub-square offsets)
        6 => {
            let (lat, lon) = ev.grid.as_deref().and_then(grid_to_lat_lon)?;
            let dlat = ev.payload.get("lat_sub7").and_then(|v| v.as_f64()).unwrap_or(64.0);
            let dlon = ev.payload.get("lon_sub7").and_then(|v| v.as_f64()).unwrap_or(64.0);
            let lat_adj = (lat - 1.0 / 48.0 + (dlat / 128.0) * (1.0 / 24.0)).clamp(-90.0, 90.0);
            let lon_adj = (lon - 1.0 / 24.0 + (dlon / 128.0) * (2.0 / 24.0)).clamp(-180.0, 180.0);
            let (la, lo) = format_aprs_lat_lon(lat_adj, lon_adj);
            let course = (ev.payload.get("course_deg6").and_then(|v| v.as_u64()).unwrap_or(0) * 6).min(360);
            let spd = ev.payload.get("speed_kt").and_then(|v| v.as_u64()).unwrap_or(0).min(999);
            format!("!{la}/{lo}>{course:03}/{spd:03} {base_cmt}")
        }
        // Schema 7 (Raw opaque bits) stays off APRS-IS
        _ => return None,
    };

    Some(format!("{src}>{APRS_TOCALL},{path}:{info}"))
}

/// Sanitize and re-path an incoming `StreamId::Aprs` TNC2 payload for APRS-IS injection.
pub fn format_tnc2_relay_packet(src_call: &str, raw_payload: &[u8], igate_call: &str) -> Option<String> {
    let src = clean_callsign(src_call)?;
    let igate = clean_callsign(igate_call)?;
    let info_raw = std::str::from_utf8(raw_payload).ok()?;
    let info = sanitize_aprs_text(info_raw.trim(), 256);
    if info.is_empty() {
        return None;
    }
    Some(format!("{src}>{APRS_TOCALL},TCPIP*,qAR,{igate}:{info}"))
}

/// Transport abstraction for APRS-IS (enables offline loopback testing).
pub trait AprsIsTransport: Send {
    fn send_packet(&mut self, packet_line: &str) -> Result<(), String>;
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
        }
    }

    fn ensure_connected(&mut self) -> Result<&mut TcpStream, String> {
        if self.stream.is_none() {
            let addr = (self.host.as_str(), self.port)
                .to_socket_addrs()
                .map_err(|e| format!("APRS-IS DNS error: {e}"))?
                .next()
                .ok_or_else(|| "APRS-IS DNS returned no addresses".to_owned())?;
            let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(10))
                .map_err(|e| format!("APRS-IS connect failed: {e}"))?;
            let _ = s.set_read_timeout(Some(Duration::from_secs(8)));
            let _ = s.set_write_timeout(Some(Duration::from_secs(8)));
            let login = format_aprs_login(&self.callsign, &self.passcode, "open-hf-2800", &self.app_ver, None);
            s.write_all(login.as_bytes())
                .map_err(|e| format!("APRS-IS login write failed: {e}"))?;
            let _ = s.flush();
            // Consume banner / logresp without stalling indefinitely if server is quiet.
            let mut reader = BufReader::new(s.try_clone().map_err(|e| format!("APRS-IS clone failed: {e}"))?);
            let mut line = String::new();
            for _ in 0..4 {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if line.contains("logresp") {
                            if line.contains("unverified") {
                                return Err("APRS-IS login returned unverified (check OHF_APRS_PASSCODE)".to_owned());
                            }
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            self.stream = Some(s);
        }
        Ok(self.stream.as_mut().unwrap())
    }
}

impl AprsIsTransport for TcpAprsIsTransport {
    fn send_packet(&mut self, packet_line: &str) -> Result<(), String> {
        let clean = sanitize_aprs_text(packet_line, 510);
        if clean.is_empty() {
            return Ok(());
        }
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
        assert!(p0.starts_with("NT7S-11>APOHF1,TCPIP*,qAR,K7RX:!45"));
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

        let p5 = format_ohfd_aprs_packet(
            &sample_event(5, json!({"kind":"extended_call","call_suffix":"/P"})),
            "K7RX",
        )
        .unwrap();
        assert!(p5.contains("NT7S-11/P"));

        let p6 = format_ohfd_aprs_packet(
            &sample_event(6, json!({"kind":"precision_pos","lat_sub7":64,"lon_sub7":64,"course_deg6":15,"speed_kt":12})),
            "K7RX",
        )
        .unwrap();
        assert!(p6.contains(">090/012"));

        assert!(format_ohfd_aprs_packet(&sample_event(7, json!({"kind":"raw","bits38_hex":"0x1"})), "K7RX").is_none());
    }
}
