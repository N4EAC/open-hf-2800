//! `ohf-rig` — Real-time cross-platform 48 kHz audio (`cpal`), `fix10`+`fix11` channel-BUSY
//! detector, continuous ZC preamble RX detector, universal CAT/PTT + TOT watchdog, managed
//! `rigctld`, and UDP burst loopback backend.

#[cfg(feature = "hardware")]
use std::sync::Arc;
#[cfg(feature = "hardware")]
use serde_json::{Map as JsonMap, Value as JsonValue};

#[cfg(feature = "hardware")]
pub mod audio;
pub mod busy;
pub mod detector;
pub mod rail_clip;
#[cfg(feature = "hardware")]
pub mod pipewire;
#[cfg(feature = "hardware")]
pub mod ptt;
#[cfg(feature = "hardware")]
pub mod tci;
#[cfg(feature = "hardware")]
pub mod tci_audio;
#[cfg(feature = "hardware")]
pub use tci::TciPtt;
#[cfg(feature = "hardware")]
pub mod rigctld;
#[cfg(feature = "hardware")]
pub mod udp;

#[cfg(feature = "hardware")]
pub use audio::{probe_audio_devices, AudioError, SincResampler, SoundcardConfig, SoundcardRigBackend};
pub use busy::{
    format_busy_levels, read_wav_mono, replay_busy, BusyDetectorConfig, BusyReplaySummary,
    ChannelBusyDetector, StatBaseline, UNKNOWN_BAND,
};
pub use detector::{
    DetectedBurst, MultiSlotBurstDetector, StreamingBurstDetector, StreamingDetectorConfig,
};
pub use rail_clip::detect_upstream_rail_clipping;
pub use ohf_proto::{AUDIO_FS_HZ, DEFAULT_NARROW_SLOTS_HZ, USB_CARRIER_HZ};
#[cfg(feature = "hardware")]
pub use ptt::{
    civ_addr_rig_name, decode_civ_bcd_freq, encode_civ_bcd_freq, format_kenwood_fa_set,
    list_serial_ports, parse_kenwood_fa_response, parse_rigctld_caps, CatPoller, CivPtt, FlrigPtt,
    KenwoodCatPtt, KenwoodPttMode, PttDriver, PttError, PttWatchdog, RigctldPtt, SerialPin,
    SerialPtt, VoxPtt, HAMLIB_DUMMY_MODELS,
};
#[cfg(feature = "hardware")]
pub use rigctld::{build_rigctld_args, find_rigctld, port_is_listening, ManagedRigctld};
#[cfg(feature = "hardware")]
pub use udp::UdpAudioBackend;

/// Audio tap callback invoked on RX and TX audio buffers (`(samples_48k, is_tx)`).
#[cfg(feature = "hardware")]
pub type AudioTapFn = Arc<dyn Fn(&[f64], bool) + Send + Sync>;

/// Structured audio health warning callback (`(event_kind, json_fields)`).
#[cfg(feature = "hardware")]
pub type AudioWarningFn = Arc<dyn Fn(&str, JsonMap<String, JsonValue>) + Send + Sync>;

/// Standard calling USB dial frequencies (Hz), matching `rig_io.py` (`v0.4.0-beta.10`).
pub const BAND_CALLING_FREQS_HZ: &[(&str, f64)] = &[
    ("160m", 1_845_000.0),
    ("80m", 3_581_000.0),
    ("60m", 5_357_000.0),
    ("60m1", 5_330_500.0),
    ("60mch1", 5_330_500.0),
    ("60m2", 5_346_500.0),
    ("60mch2", 5_346_500.0),
    ("60m3", 5_357_000.0),
    ("60mch3", 5_357_000.0),
    ("60m4", 5_371_500.0),
    ("60mch4", 5_371_500.0),
    ("60m5", 5_403_500.0),
    ("60mch5", 5_403_500.0),
    ("40m", 7_088_000.0),
    ("30m", 10_145_000.0),
    ("20m", 14_145_000.0),
    ("17m", 18_095_000.0),
    ("15m", 21_165_000.0),
    ("12m", 24_908_000.0),
    ("10m", 28_110_000.0),
    ("6m", 50_330_000.0),
];

/// Parse an operator QSY frequency string (band preset, `14.145MHz`, `14145kHz`, or bare number)
/// into Hz, matching `rig_io.parse_freq_input_hz()`.
pub fn parse_freq_input_hz(text: &str) -> Result<f64, String> {
    let raw: String = text
        .trim()
        .to_ascii_lowercase()
        .replace([',', ' '], "");
    if raw.is_empty() {
        return Err("Empty frequency".to_owned());
    }
    for &(k, hz) in BAND_CALLING_FREQS_HZ {
        if raw == k {
            return Ok(hz);
        }
    }
    let (num_s, scale) = if let Some(s) = raw.strip_suffix("mhz") {
        (s, Some(1e6))
    } else if let Some(s) = raw.strip_suffix("khz") {
        (s, Some(1e3))
    } else if let Some(s) = raw.strip_suffix("hz") {
        (s, Some(1.0))
    } else {
        (raw.as_str(), None)
    };
    let val: f64 = num_s
        .parse()
        .map_err(|_| format!("Invalid frequency: {text:?}"))?;
    if !val.is_finite() || val <= 0.0 {
        return Err(format!("Invalid frequency: {text:?}"));
    }
    let hz = match scale {
        Some(m) => val * m,
        None if val < 1_500.0 => val * 1e6,
        None if val < 1_500_000.0 => val * 1e3,
        None => val,
    };
    if !(100_000.0..=1_500_000_000.0).contains(&hz) {
        return Err(format!(
            "Frequency {:.4} MHz is outside valid 0.1-1500 MHz range",
            hz / 1e6
        ));
    }
    Ok(hz)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_freq_input_hz_presets_units_bare_and_errors() {
        // Band presets (including beta.9 80m = 3.581 MHz and US 60m Ch 1-5)
        assert_eq!(parse_freq_input_hz("80m"), Ok(3_581_000.0));
        assert_eq!(parse_freq_input_hz(" 40M "), Ok(7_088_000.0));
        assert_eq!(parse_freq_input_hz("20m"), Ok(14_145_000.0));
        assert_eq!(parse_freq_input_hz("60m1"), Ok(5_330_500.0));
        assert_eq!(parse_freq_input_hz("60mch2"), Ok(5_346_500.0));
        assert_eq!(parse_freq_input_hz("60m3"), Ok(5_357_000.0));
        assert_eq!(parse_freq_input_hz("60m4"), Ok(5_371_500.0));
        assert_eq!(parse_freq_input_hz("60mch5"), Ok(5_403_500.0));
        assert_eq!(parse_freq_input_hz("6m"), Ok(50_330_000.0));

        // Explicit units with whitespace and commas
        assert_eq!(parse_freq_input_hz("14.115 MHz"), Ok(14_115_000.0));
        assert_eq!(parse_freq_input_hz("7,088 kHz"), Ok(7_088_000.0));
        assert_eq!(parse_freq_input_hz("3,581,000 Hz"), Ok(3_581_000.0));

        // Bare number heuristics (<1500 -> MHz, <1.5e6 -> kHz, else Hz)
        assert_eq!(parse_freq_input_hz("14.115"), Ok(14_115_000.0));
        assert_eq!(parse_freq_input_hz("7088"), Ok(7_088_000.0));
        assert_eq!(parse_freq_input_hz("14115000"), Ok(14_115_000.0));

        // Invalid / empty / out-of-range
        for bad in ["", "   ", "notafreq", "0", "-7.088", "NaN", "50kHz", "2000MHz"] {
            assert!(parse_freq_input_hz(bad).is_err(), "expected error for {bad:?}");
        }
    }
}
