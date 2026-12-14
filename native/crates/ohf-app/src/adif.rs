//! ADIF 3.1.4 QSO log entry formatting and file append/load helpers.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QsoLogEntry {
    pub call: String,
    pub utc: DateTime<Utc>,
    pub freq_hz: Option<f64>,
    pub submode: String, // "OHF2800" or "OHF500"
    pub rst_sent: String,
    pub rst_rcvd: String,
    pub gridsquare: String,
    pub comment: String,
}

fn adif_field(name: &str, val: &str) -> String {
    let v = val.trim();
    if v.is_empty() {
        String::new()
    } else {
        format!("<{name}:{}>{v} ", v.len())
    }
}

pub fn freq_to_band(freq_hz: f64) -> &'static str {
    let mhz = freq_hz / 1e6;
    match mhz {
        f if (1.8..=2.0).contains(&f) => "160m",
        f if (3.5..=4.0).contains(&f) => "80m",
        f if (5.25..=5.45).contains(&f) => "60m",
        f if (7.0..=7.3).contains(&f) => "40m",
        f if (10.1..=10.15).contains(&f) => "30m",
        f if (14.0..=14.35).contains(&f) => "20m",
        f if (18.068..=18.168).contains(&f) => "17m",
        f if (21.0..=21.45).contains(&f) => "15m",
        f if (24.89..=24.99).contains(&f) => "12m",
        f if (28.0..=29.7).contains(&f) => "10m",
        f if (50.0..=54.0).contains(&f) => "6m",
        f if (70.0..=70.5).contains(&f) => "4m",
        _ => "",
    }
}

/// Primary calling-frequency quick presets shared by `ohf-gui` and `ohf-tui`.
pub const CALLING_BAND_PRESETS: [(&str, f64); 4] = [
    ("40m", 7_088_000.0),
    ("30m N", 10_133_000.0),
    ("20m", 14_115_000.0),
    ("10m", 28_110_000.0),
];

/// Parse an operator QSY input string (MHz, kHz, Hz, or band preset from `profile`)
/// into `(dial_hz, optional_calling_mode)`.
pub fn parse_qsy_input_for_profile(
    raw: &str,
    profile: &ohf_proto::BandplanProfile,
) -> Option<(f64, Option<ohf_proto::CallingMode>)> {
    if let Some((hz, mode)) = profile.resolve_calling_preset(raw) {
        return Some((hz, Some(mode)));
    }
    parse_qsy_input_hz(raw).map(|hz| (hz, None))
}

/// Parse an operator QSY input string (MHz, kHz, Hz, or band preset) into Hz.
pub fn parse_qsy_input_hz(raw: &str) -> Option<f64> {
    let clean: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != ',')
        .collect();
    if clean.is_empty() {
        return None;
    }
    let band_hz = match clean.as_str() {
        "160m" => Some(1_842_000.0),
        "80m" => Some(3_581_000.0),
        "60m" | "60m3" | "60mch3" => Some(5_357_000.0),
        "60m1" | "60mch1" => Some(5_330_500.0),
        "60m2" | "60mch2" => Some(5_346_500.0),
        "60m4" | "60mch4" => Some(5_371_500.0),
        "60m5" | "60mch5" => Some(5_403_500.0),
        "40m" => Some(7_088_000.0),
        "30m" | "30mn" => Some(10_133_000.0),
        "20m" => Some(14_115_000.0),
        "17m" => Some(18_106_000.0),
        "15m" => Some(21_115_000.0),
        "12m" => Some(24_926_000.0),
        "10m" => Some(28_110_000.0),
        "6m" => Some(50_320_000.0),
        _ => None,
    };
    if band_hz.is_some() {
        return band_hz;
    }
    let (num_s, explicit_mult) = if let Some(s) = clean.strip_suffix("mhz") {
        (s, Some(1e6))
    } else if let Some(s) = clean.strip_suffix("khz") {
        (s, Some(1e3))
    } else if let Some(s) = clean.strip_suffix("hz") {
        (s, Some(1.0))
    } else {
        (clean.as_str(), None)
    };
    let val: f64 = num_s.parse().ok()?;
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    let hz = match explicit_mult {
        Some(m) => val * m,
        None if val < 1_500.0 => val * 1e6,
        None if val < 1_500_000.0 => val * 1e3,
        None => val,
    };
    if (100_000.0..=1_500_000_000.0).contains(&hz) {
        Some(hz)
    } else {
        None
    }
}

impl QsoLogEntry {
    pub fn format_adif_record(&self) -> String {
        let mut s = String::new();
        s.push_str(&adif_field("CALL", &self.call.to_ascii_uppercase()));
        s.push_str(&adif_field("QSO_DATE", &self.utc.format("%Y%m%d").to_string()));
        s.push_str(&adif_field("TIME_ON", &self.utc.format("%H%M%S").to_string()));
        if let Some(f) = self.freq_hz {
            if f > 0.0 {
                s.push_str(&adif_field("FREQ", &format!("{:.6}", f / 1e6)));
                let band = freq_to_band(f);
                if !band.is_empty() {
                    s.push_str(&adif_field("BAND", band));
                }
            }
        }
        s.push_str(&adif_field("MODE", "DATA"));
        s.push_str(&adif_field("SUBMODE", &self.submode));
        s.push_str(&adif_field("RST_SENT", &self.rst_sent));
        s.push_str(&adif_field("RST_RCVD", &self.rst_rcvd));
        s.push_str(&adif_field("GRIDSQUARE", &self.gridsquare));
        s.push_str(&adif_field("COMMENT", &self.comment));
        s.push_str("<EOR>\n");
        s
    }
}

pub fn append_adif(path: &Path, entry: &QsoLogEntry) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let needs_header = !path.exists() || fs::metadata(path).map(|m| m.len() == 0).unwrap_or(true);
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    if needs_header {
        writeln!(f, "open-hf-2800 ADIF 3.1.4 QSO Log")?;
        writeln!(f, "<ADIF_VER:5>3.1.4 <PROGRAMID:12>open-hf-2800 <EOH>\n")?;
    }
    f.write_all(entry.format_adif_record().as_bytes())?;
    Ok(())
}
