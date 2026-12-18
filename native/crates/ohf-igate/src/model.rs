//! Shared decode event model, Maidenhead grid math, and APRS-IS passcode helper.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Canonical decoded `OHFD30` / `OHFD60` / `OHFD120` event matching `ohfd_decodes_YYYY-MM-DD.jsonl`
/// and `ServerEvent::OhfdRx`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OhfdDecodeEvent {
    /// When this receiver decoded the frame (differs between receivers and scans).
    pub ts_utc: String,
    /// Estimated UTC start of the transmitted frame, rounded to the second (`None` from older
    /// logs). Shared by every receiver of one frame, so SondeHub can merge their uploads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_start_utc: Option<String>,
    #[serde(default)]
    pub reporter_callsign: String,
    #[serde(default)]
    pub reporter_grid: String,
    pub mode: String,
    #[serde(default)]
    pub rf_freq_hz: Option<f64>,
    pub carrier_hz: f64,
    pub snr_2500_db: f64,
    pub drift_hz_per_min: f64,
    #[serde(default)]
    pub decoder_stage: String,
    pub full_callsign: String,
    #[serde(default)]
    pub grid: Option<String>,
    #[serde(default)]
    pub power_dbm: Option<i8>,
    pub seq: u8,
    pub schema: u8,
    pub payload: Value,
    #[serde(default)]
    pub raw_hex: String,
}

/// Convert a 4-, 6-, or 8-character Maidenhead grid locator to `(lat_deg, lon_deg)` at the
/// center of the square. Returns `None` if malformed.
pub fn grid_to_lat_lon(grid: &str) -> Option<(f64, f64)> {
    let g = grid.trim().as_bytes();
    if g.len() != 4 && g.len() != 6 && g.len() != 8 {
        return None;
    }
    let field_lon = match g[0].to_ascii_uppercase() {
        b @ b'A'..=b'R' => (b - b'A') as f64,
        _ => return None,
    };
    let field_lat = match g[1].to_ascii_uppercase() {
        b @ b'A'..=b'R' => (b - b'A') as f64,
        _ => return None,
    };
    let sq_lon = match g[2] {
        b @ b'0'..=b'9' => (b - b'0') as f64,
        _ => return None,
    };
    let sq_lat = match g[3] {
        b @ b'0'..=b'9' => (b - b'0') as f64,
        _ => return None,
    };

    let mut lon = field_lon * 20.0 + sq_lon * 2.0 - 180.0;
    let mut lat = field_lat * 10.0 + sq_lat * 1.0 - 90.0;
    let mut lon_step = 2.0;
    let mut lat_step = 1.0;

    if g.len() >= 6 {
        let sub_lon = match g[4].to_ascii_lowercase() {
            b @ b'a'..=b'x' => (b - b'a') as f64,
            _ => return None,
        };
        let sub_lat = match g[5].to_ascii_lowercase() {
            b @ b'a'..=b'x' => (b - b'a') as f64,
            _ => return None,
        };
        lon_step = 2.0 / 24.0;
        lat_step = 1.0 / 24.0;
        lon += sub_lon * lon_step;
        lat += sub_lat * lat_step;
    }

    if g.len() == 8 {
        let ext_lon = match g[6] {
            b @ b'0'..=b'9' => (b - b'0') as f64,
            _ => return None,
        };
        let ext_lat = match g[7] {
            b @ b'0'..=b'9' => (b - b'0') as f64,
            _ => return None,
        };
        lon_step /= 10.0;
        lat_step /= 10.0;
        lon += ext_lon * lon_step;
        lat += ext_lat * lat_step;
    }

    Some((lat + 0.5 * lat_step, lon + 0.5 * lon_step))
}

/// Standard APRS-IS passcode hash (strips `-SSID`, uppercases base callsign, masks `0x7FFF`).
pub fn aprs_passcode(callsign: &str) -> u16 {
    let base = callsign
        .trim()
        .split('-')
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    let mut hash: u16 = 0x73e2;
    let bytes = base.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        hash ^= (bytes[i] as u16) << 8;
        if i + 1 < bytes.len() {
            hash ^= bytes[i + 1] as u16;
        }
        i += 2;
    }
    hash & 0x7fff
}

/// Strip CR, LF, and ASCII control characters from freeform text before emitting on line protocols.
pub(crate) fn sanitize_aprs_text(s: &str, max_len: usize) -> String {
    s.chars()
        .filter(|&c| c.is_ascii() && (0x20..=0x7e).contains(&(c as u32)))
        .take(max_len)
        .collect()
}

/// Validate a callsign token safe for APRS-IS / SondeHub emission, reusing `ohf-proto`'s strict
/// amateur callsign validator (plus APRS-IS/AX.25 9-char cap for TNC2 source headers).
pub(crate) fn clean_callsign(raw: &str) -> Option<String> {
    let (full, base) = ohf_proto::pskreporter::extract_base_call(raw)?;
    if !ohf_proto::pskreporter::is_valid_callsign(&base) {
        return None;
    }
    if full.len() > 15 {
        return None;
    }
    if !full
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-' || b == b'/')
    {
        return None;
    }
    Some(full)
}

/// Validate a callsign for use as an APRS-IS TNC2 source or path element.
///
/// APRS-IS servers (aprsc / javAPRSSrvr) drop packets whose source is longer than 9 characters
/// or contains anything but `[A-Z0-9-]`, so portable / extended calls such as `NT7S/P-11` or
/// `VK2FABCDE-1` must be skipped rather than sent (and counted) only to be discarded upstream.
pub(crate) fn aprs_is_callsign(raw: &str) -> Option<String> {
    let full = clean_callsign(raw)?;
    if full.len() > 9 || !full.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return None;
    }
    Some(full)
}

/// Returns `true` when `a` and `b` share the same base callsign (ignoring `-SSID`).
pub(crate) fn same_base_call(a: &str, b: &str) -> bool {
    match (
        ohf_proto::pskreporter::extract_base_call(a),
        ohf_proto::pskreporter::extract_base_call(b),
    ) {
        (Some((_, ba)), Some((_, bb))) => ba == bb,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_to_lat_lon_converts_4_6_and_8_char_squares() {
        let (lat4, lon4) = grid_to_lat_lon("CN85").unwrap();
        assert!((lat4 - 45.5).abs() < 1e-6);
        assert!((lon4 - (-123.0)).abs() < 1e-6);

        let (lat6, lon6) = grid_to_lat_lon("CN85kb").unwrap();
        assert!((lat6 - 45.0625).abs() < 1e-4);
        assert!((lon6 - (-123.125)).abs() < 1e-4);

        let (lat8, lon8) = grid_to_lat_lon("CN85kb42").unwrap();
        assert!((lat8 - lat6).abs() < 0.05);
        assert!((lon8 - lon6).abs() < 0.05);

        assert!(grid_to_lat_lon("ZZ99").is_none());
        assert!(grid_to_lat_lon("CN8").is_none());
    }

    #[test]
    fn aprs_passcode_matches_standard_algorithm() {
        assert_eq!(aprs_passcode("N0CALL"), 13023);
        assert_eq!(aprs_passcode("n0call-7"), 13023);
        assert_eq!(aprs_passcode("NT7S"), aprs_passcode("NT7S-10"));
        assert!(aprs_passcode("NT7S") <= 0x7fff);
    }
}
