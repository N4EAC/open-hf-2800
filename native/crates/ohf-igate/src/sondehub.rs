//! SondeHub Amateur telemetry uploader (`PUT https://api.v2.sondehub.org/amateur/telemetry`)
//! for Schema 1 (`OHFD` high-altitude balloon) frames.
//!
//! Uses OS `curl` (matching `ohf-app::updater` / `profiles_sync`) so TLS uses the system trust
//! store with zero extra Rust dependencies.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use crate::model::{clean_callsign, grid_to_lat_lon, OhfdDecodeEvent};

pub const DEFAULT_SONDEHUB_URL: &str = "https://api.v2.sondehub.org/amateur/telemetry";

/// Returns `true` for the public SondeHub API (blocked under simulated `--backend udp`).
pub fn is_public_sondehub_url(url: &str) -> bool {
    url.to_ascii_lowercase().contains("sondehub.org")
}

/// Build a SondeHub Amateur JSON telemetry array (1 element) from a Schema 1 Balloon decode.
/// Returns `None` for other schemas or when mandatory `lat`, `lon`, or `alt` are missing.
pub fn format_sondehub_payload(
    ev: &OhfdDecodeEvent,
    uploader_callsign: &str,
    uploader_grid: &str,
    software_ver: &str,
) -> Option<Value> {
    if ev.schema != 1 {
        return None;
    }
    if ev.payload.get("gps_live").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let payload_call = clean_callsign(&ev.full_callsign)?;
    let uploader_call = clean_callsign(uploader_callsign)?;
    let alt_m = ev.payload.get("altitude_m").and_then(Value::as_u64)?;

    let grid_full = match (ev.grid.as_deref(), ev.payload.get("grid8_suffix").and_then(Value::as_u64)) {
        (Some(g), Some(s)) if g.trim().len() == 6 && s <= 99 => format!("{}{s:02}", g.trim()),
        (Some(g), _) => g.trim().to_owned(),
        _ => return None,
    };
    let (lat, lon) = grid_to_lat_lon(&grid_full)?;

    let mut obj = serde_json::Map::new();
    obj.insert("software_name".into(), json!("open-hf-2800"));
    obj.insert("software_version".into(), json!(software_ver));
    obj.insert("uploader_callsign".into(), json!(uploader_call));
    if let Some((ulat, ulon)) = grid_to_lat_lon(uploader_grid) {
        obj.insert("uploader_position".into(), json!([ulat, ulon, 0.0]));
    }
    obj.insert("snr".into(), json!(ev.snr_2500_db));
    if let Some(f_hz) = ev.rf_freq_hz.filter(|f| f.is_finite() && *f >= 100_000.0) {
        obj.insert("frequency".into(), json!(f_hz / 1e6));
    }
    obj.insert("modulation".into(), json!(ev.mode));
    obj.insert("time_received".into(), json!(ev.ts_utc));
    obj.insert("payload_callsign".into(), json!(payload_call));
    // SondeHub merges uploads from many receivers on (payload_callsign, datetime): use the frame's
    // own start time, which every receiver estimates alike, not this station's decode time.
    obj.insert(
        "datetime".into(),
        json!(ev.frame_start_utc.as_deref().unwrap_or(&ev.ts_utc)),
    );
    obj.insert("lat".into(), json!(lat));
    obj.insert("lon".into(), json!(lon));
    obj.insert("alt".into(), json!(alt_m as f64));
    obj.insert("frame".into(), json!(ev.seq));
    if let Some(tc) = ev.payload.get("temp_c").and_then(Value::as_i64) {
        obj.insert("temp".into(), json!(tc));
    }
    if let Some(mv) = ev.payload.get("voltage_mv").and_then(Value::as_u64) {
        obj.insert("batt".into(), json!(mv as f64 / 1000.0));
    }
    if let Some(kt) = ev.payload.get("speed_kt").and_then(Value::as_u64) {
        obj.insert("vel_h".into(), json!((kt as f64) * 0.514_444));
    }
    Some(Value::Array(vec![Value::Object(obj)]))
}

/// Transport abstraction for HTTP PUT JSON uploads (enables offline unit testing).
pub trait HttpPutTransport: Send {
    fn put_json(&mut self, url: &str, body_json: &str) -> Result<(), String>;
}

fn find_curl_binary() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(sys_root) = std::env::var("SystemRoot") {
            let sys_curl = PathBuf::from(sys_root).join("System32").join("curl.exe");
            if sys_curl.is_file() {
                return sys_curl;
            }
        }
        PathBuf::from("curl.exe")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("curl")
    }
}

/// OS `curl`-backed HTTP/HTTPS PUT uploader (body passed on stdin, zero shell interpolation).
pub struct CurlHttpPutTransport {
    user_agent: String,
    timeout_sec: u32,
}

impl CurlHttpPutTransport {
    pub fn new(software_ver: &str, timeout_sec: u32) -> Self {
        Self {
            user_agent: format!("open-hf-2800-{software_ver}"),
            timeout_sec: timeout_sec.clamp(3, 60),
        }
    }
}

impl HttpPutTransport for CurlHttpPutTransport {
    fn put_json(&mut self, url: &str, body_json: &str) -> Result<(), String> {
        if url.chars().any(|c| c.is_ascii_control() || c.is_whitespace()) {
            return Err("SondeHub URL must not contain whitespace or control characters".to_owned());
        }
        let lower = url.to_ascii_lowercase();
        if !lower.starts_with("https://") && !lower.starts_with("http://") {
            return Err("SondeHub URL must start with https:// or http://".to_owned());
        }
        let curl = find_curl_binary();
        let mut child = Command::new(&curl)
            .args([
                "-sS",
                "-f",
                "-X",
                "PUT",
                "--proto",
                "=http,https",
                "--proto-redir",
                "=http,https",
                "--max-time",
                &self.timeout_sec.to_string(),
                "-H",
                "Content-Type: application/json",
                "-A",
                &self.user_agent,
                "--data-binary",
                "@-",
                "--",
                url,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to run {}: {e}", curl.display()))?;
        if let Some(mut stdin) = child.stdin.take() {
            // Ignore BrokenPipe here so wait_with_output() always reaps curl and reports its stderr.
            let _ = stdin.write_all(body_json.as_bytes());
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("curl wait failed: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("SondeHub PUT failed: {}", err.trim()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sondehub_payload_emits_only_for_schema1_with_position_and_altitude() {
        let mut ev = OhfdDecodeEvent {
            ts_utc: "2026-12-18T20:00:00Z".into(),
            frame_start_utc: None,
            reporter_callsign: "K7RX".into(),
            reporter_grid: "CN85".into(),
            mode: "OHFD60".into(),
            rf_freq_hz: Some(14_074_000.0),
            carrier_hz: 2600.0,
            snr_2500_db: -24.0,
            drift_hz_per_min: 0.2,
            decoder_stage: "BP".into(),
            full_callsign: "NT7S-11".into(),
            grid: Some("CN85kb".into()),
            power_dbm: Some(10),
            seq: 2,
            schema: 1,
            payload: json!({
                "kind": "balloon",
                "grid8_suffix": 42,
                "altitude_m": 12000,
                "temp_c": -40,
                "voltage_mv": 4100,
                "speed_kt": 30
            }),
            raw_hex: "00".repeat(15),
        };
        let arr = format_sondehub_payload(&ev, "K7RX", "CN85", "0.6.0").expect("schema 1");
        let item = &arr[0];
        assert_eq!(item["payload_callsign"], "NT7S-11");
        assert_eq!(item["uploader_callsign"], "K7RX");
        assert_eq!(item["alt"], 12000.0);
        assert_eq!(item["temp"], -40);
        assert_eq!(item["batt"], 4.1);
        assert_eq!(item["modulation"], "OHFD60");
        assert!((item["frequency"].as_f64().unwrap() - 14.074).abs() < 1e-6);

        assert_eq!(item["datetime"], "2026-12-18T20:00:00Z", "falls back to decode time");
        ev.frame_start_utc = Some("2026-12-18T19:58:47Z".into());
        let arr = format_sondehub_payload(&ev, "K7RX", "CN85", "0.6.0").unwrap();
        assert_eq!(arr[0]["datetime"], "2026-12-18T19:58:47Z", "PR #87: frame time, not decode time");
        assert_eq!(arr[0]["time_received"], "2026-12-18T20:00:00Z");

        // Non-balloon schema -> None
        ev.schema = 0;
        assert!(format_sondehub_payload(&ev, "K7RX", "CN85", "0.6.0").is_none());
        // Missing altitude -> None
        ev.schema = 1;
        ev.payload = json!({"kind":"balloon"});
        assert!(format_sondehub_payload(&ev, "K7RX", "CN85", "0.6.0").is_none());
        // Stale GPS fix -> None
        ev.payload = json!({"kind":"balloon","altitude_m":5000,"gps_live":false});
        assert!(format_sondehub_payload(&ev, "K7RX", "CN85", "0.6.0").is_none());
    }
}
