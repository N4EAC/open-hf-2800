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
    // Shared with the ohf-l2 QSY engine so cross-band decisions agree everywhere.
    ohf_proto::amateur_band_for_freq_hz(freq_hz).unwrap_or("")
}

/// Primary calling-frequency quick presets shared by `ohf-gui` and `ohf-tui`.
pub const CALLING_BAND_PRESETS: [(&str, f64); 4] = [
    ("40m", 7_088_000.0),
    ("30m N", 10_145_000.0),
    ("20m", 14_145_000.0),
    ("10m", 28_110_000.0),
];

/// Compact mode-tagged preset label shared by the GUI band picker and TUI presets bar
/// (e.g. `"20m"` Wide -> `"20m W"`, `"20m Wide"` -> `"20m W"`, `"20m N"` -> `"20m N"`,
/// while keeping discrete channel labels like `"60m Ch2"` intact).
pub fn calling_preset_short_label(label: &str, mode: ohf_proto::CallingMode) -> String {
    let trimmed = label.trim();
    let lower = trimmed.to_ascii_lowercase();
    if mode.is_narrow() {
        if lower.ends_with(" n") || lower.ends_with(" narrow") {
            let base = trimmed
                .strip_suffix(" Narrow")
                .or_else(|| trimmed.strip_suffix(" narrow"))
                .or_else(|| trimmed.strip_suffix(" N"))
                .or_else(|| trimmed.strip_suffix(" n"))
                .unwrap_or(trimmed);
            format!("{base} N")
        } else {
            format!("{trimmed} N")
        }
    } else if lower.contains("ch") {
        trimmed.to_owned()
    } else if lower.ends_with(" wide") || lower.ends_with(" w") {
        let base = trimmed
            .strip_suffix(" Wide")
            .or_else(|| trimmed.strip_suffix(" wide"))
            .or_else(|| trimmed.strip_suffix(" W"))
            .or_else(|| trimmed.strip_suffix(" w"))
            .unwrap_or(trimmed);
        format!("{base} W")
    } else {
        format!("{trimmed} W")
    }
}

/// Human-readable mode badge for a calling preset row (`Wide 2.8k` vs `Narrow+OHFD`).
pub fn calling_preset_mode_badge(mode: ohf_proto::CallingMode, wide_max_bw_hz: u32) -> String {
    if mode.is_narrow() {
        "Narrow+OHFD".to_owned()
    } else {
        format!("Wide {:.1}k", wide_max_bw_hz as f64 / 1000.0)
    }
}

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
        "160m" => Some(1_845_000.0),
        "80m" => Some(3_581_000.0),
        "60m" | "60m3" | "60mch3" => Some(5_357_000.0),
        "60m1" | "60mch1" => Some(5_330_500.0),
        "60m2" | "60mch2" => Some(5_346_500.0),
        "60m4" | "60mch4" => Some(5_371_500.0),
        "60m5" | "60mch5" => Some(5_403_500.0),
        "40m" => Some(7_088_000.0),
        "30m" | "30mn" => Some(10_145_000.0),
        "20m" => Some(14_145_000.0),
        "17m" => Some(18_095_000.0),
        "15m" => Some(21_165_000.0),
        "12m" => Some(24_908_000.0),
        "10m" => Some(28_110_000.0),
        "6m" => Some(50_330_000.0),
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

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_proto::CallingMode;

    #[test]
    fn calling_preset_labels_and_badges_distinguish_wide_and_narrow() {
        assert_eq!(calling_preset_short_label("20m", CallingMode::Wide), "20m W");
        assert_eq!(calling_preset_short_label("20m Wide", CallingMode::Wide), "20m W");
        assert_eq!(calling_preset_short_label("20m N", CallingMode::Narrow), "20m N");
        assert_eq!(calling_preset_short_label("20m Narrow", CallingMode::Narrow), "20m N");
        assert_eq!(calling_preset_short_label("30m", CallingMode::Narrow), "30m N");
        assert_eq!(calling_preset_short_label("60m Ch2", CallingMode::Wide), "60m Ch2");

        assert_eq!(calling_preset_mode_badge(CallingMode::Wide, 2800), "Wide 2.8k");
        assert_eq!(calling_preset_mode_badge(CallingMode::Wide, 2700), "Wide 2.7k");
        assert_eq!(calling_preset_mode_badge(CallingMode::Narrow, 2800), "Narrow+OHFD");

        assert_eq!(parse_qsy_input_hz("30m"), Some(10_145_000.0));
        assert_eq!(parse_qsy_input_hz("30m n"), Some(10_145_000.0));
    }
}
