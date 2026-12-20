//! Canonical constants shared across open-hf-2800 PHY, L2, daemon, and clients.

use serde::{Deserialize, Serialize};

/// Default local TCP port for JSON-lines L2 control & events.
pub const DEFAULT_API_PORT: u16 = 7350;
/// Default local TCP port for `OHFT` binary waterfall/constellation telemetry.
pub const DEFAULT_TELEMETRY_PORT: u16 = 7351;
/// Default VARA-HF-compatible Winlink TNC control port.
pub const DEFAULT_WINLINK_CTRL_PORT: u16 = 8300;
/// Default VARA-HF-compatible Winlink TNC data port.
pub const DEFAULT_WINLINK_DATA_PORT: u16 = 8301;
/// Default optional KISS-over-TCP port (AX.25 / APRS / BPQ32).
pub const DEFAULT_KISS_PORT: u16 = 8100;

/// Standard audio sample rate (Hz) across all desktop & SDR backends.
pub const AUDIO_FS_HZ: u32 = 48_000;
/// Standard complex baseband sample rate (Hz).
pub const BASEBAND_FS_HZ: u32 = 19_200;
/// Default USB-DATA wide carrier center frequency (Hz).
pub const USB_CARRIER_HZ: f32 = 1_500.0;
/// Default 4 simultaneous 500 Hz narrowband receive slots (Hz).
pub const DEFAULT_NARROW_SLOTS_HZ: [f32; 4] = [600.0, 1_150.0, 1_700.0, 2_250.0];
/// Default center frequency (Hz) for the 200 Hz Deep-SNR `OHFD30/60/120` sub-band (`2500–2700 Hz`).
pub const OHFD_DEFAULT_CENTER_HZ: f32 = 2_600.0;
/// Nominal bandwidth (Hz) of the Deep-SNR `OHFD30/60/120` sub-band.
pub const OHFD_SUBBAND_BW_HZ: f32 = 200.0;
/// Maximum OHFD-only TX audio drive backoff in dB (`0..=30 dB`).
pub const OHFD_MAX_TX_BACKOFF_DB: f32 = 30.0;
/// Default GUI/TUI OHFD-only TX audio drive backoff in dB (`-10 dB` = 1/10 power, protecting
/// transceivers calibrated for high-PAPR OFDM when keying constant-envelope 27.5–110 s OHFD).
pub const OHFD_DEFAULT_TX_BACKOFF_DB: f32 = 10.0;
/// Canonical 5-bit `OHFD` wire power table in dBm (`-30..=+60` in `0/3/7` 1-2-5 steps; index `31` = N/A).
pub const OHFD_POWER_TABLE_DBM: [i8; 28] = [
    -30, -27, -23, -20, -17, -13, -10, -7, -3, 0, 3, 7, 10, 13, 17, 20, 23, 27, 30, 33, 37, 40,
    43, 47, 50, 53, 57, 60,
];

/// Quantize a TX power in dBm (`-30..=+60`) to the nearest wire-encoded [`OHFD_POWER_TABLE_DBM`] entry.
pub fn quantize_ohfd_power_dbm(dbm: i8) -> i8 {
    let mut best = OHFD_POWER_TABLE_DBM[0];
    let mut best_err = i16::MAX;
    for &p in &OHFD_POWER_TABLE_DBM {
        let err = (p as i16 - dbm as i16).abs();
        if err < best_err {
            best_err = err;
            best = p;
        }
    }
    best
}

/// Convert dBm to watts (`10^((dbm - 30) / 10)`).
pub fn dbm_to_watts(dbm: f64) -> f64 {
    10.0_f64.powf((dbm - 30.0) / 10.0)
}

/// Format RF power in watts into a compact operator-friendly string (`1 kW`, `100 W`, `5 W`,
/// `2.5 W`, `500 mW`, `10 µW`, etc.).
pub fn format_power_watts(watts: f64) -> String {
    if !watts.is_finite() || watts <= 0.0 {
        return "0 W".to_owned();
    }
    let fmt_unit = |val: f64, unit: &str| -> String {
        if val >= 9.95 {
            format!("{} {unit}", val.round() as u64)
        } else {
            let r1 = (val * 10.0).round() / 10.0;
            if (r1 - r1.round()).abs() < 1e-6 {
                format!("{} {unit}", r1.round() as u64)
            } else {
                format!("{r1:.1} {unit}")
            }
        }
    };
    if watts >= 995.0 {
        fmt_unit(watts / 1_000.0, "kW")
    } else if watts >= 0.995 {
        fmt_unit(watts, "W")
    } else if watts >= 0.000_995 {
        fmt_unit(watts * 1_000.0, "mW")
    } else {
        fmt_unit(watts * 1_000_000.0, "µW")
    }
}

/// Format an OHFD TX drive attenuation (`0.0..=30.0 dB` backoff) for display (`0 dB`, `-10 dB`,
/// `-6.5 dB`), avoiding `-0 dB` and preserving fractional tenths when set via config/CLI.
pub fn format_ohfd_drive_db(backoff_db: f32) -> String {
    let b = if backoff_db.is_finite() {
        backoff_db.clamp(0.0, OHFD_MAX_TX_BACKOFF_DB)
    } else {
        OHFD_DEFAULT_TX_BACKOFF_DB
    };
    if b < 0.05 {
        "0 dB".to_owned()
    } else if (b - b.round()).abs() < 0.05 {
        format!("-{:.0} dB", b.round())
    } else {
        format!("-{b:.1} dB")
    }
}

/// Format an integer dBm value with its nominal watts readout, e.g. `40 dBm (10 W)` or
/// `27 dBm (500 mW)`. Uses exact 1-2-5 nominal labels for the 28 canonical [`OHFD_POWER_TABLE_DBM`]
/// entries (avoiding `501 mW` / `501 W` rounding artifacts on `*7 dBm` steps).
pub fn format_ohfd_power_dbm(dbm: i8) -> String {
    let nominal = match dbm {
        60 => Some("1 kW"),
        57 => Some("500 W"),
        53 => Some("200 W"),
        50 => Some("100 W"),
        47 => Some("50 W"),
        43 => Some("20 W"),
        40 => Some("10 W"),
        37 => Some("5 W"),
        33 => Some("2 W"),
        30 => Some("1 W"),
        27 => Some("500 mW"),
        23 => Some("200 mW"),
        20 => Some("100 mW"),
        17 => Some("50 mW"),
        13 => Some("20 mW"),
        10 => Some("10 mW"),
        7 => Some("5 mW"),
        3 => Some("2 mW"),
        0 => Some("1 mW"),
        -3 => Some("500 µW"),
        -7 => Some("200 µW"),
        -10 => Some("100 µW"),
        -13 => Some("50 µW"),
        -17 => Some("20 µW"),
        -20 => Some("10 µW"),
        -23 => Some("5 µW"),
        -27 => Some("2 µW"),
        -30 => Some("1 µW"),
        _ => None,
    };
    match nominal {
        Some(lbl) => format!("{dbm} dBm ({lbl})"),
        None => format!("{dbm} dBm ({})", format_power_watts(dbm_to_watts(dbm as f64))),
    }
}
/// Largest file body accepted by Profile 1 file transfer (shared with Python `file_transfer.py`).
/// Senders refuse larger files; receivers reject a header that declares more.
pub const MAX_FILE_SIZE_BYTES: usize = 16 * 1024 * 1024;
/// Largest uncompressed multicast bulletin accepted by `StreamId::Bulletin` (64 KiB).
pub const MAX_BULLETIN_BYTES: usize = 64 * 1024;
/// Maximum number of blocks in a single multicast bulletin (`1..=256`).
pub const MAX_BULLETIN_BLOCKS: u16 = 256;

/// Canonical 1-byte Well-Known Layer 2 StreamID Registry (`0..=255`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StreamId {
    RawCq = 0,
    Chat = 1,
    File = 2,
    Bbs = 3,
    Image = 4,
    Winlink = 5,
    Voice = 6,
    Telemetry = 7,
    IpGateway = 8,
    Dtn = 9,
    Qso = 10,
    Aprs = 11,
    Kiss = 12,
    Bulletin = 13,
    Relay = 14,
    Extended = 255,
}

impl StreamId {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::RawCq),
            1 => Some(Self::Chat),
            2 => Some(Self::File),
            3 => Some(Self::Bbs),
            4 => Some(Self::Image),
            5 => Some(Self::Winlink),
            6 => Some(Self::Voice),
            7 => Some(Self::Telemetry),
            8 => Some(Self::IpGateway),
            9 => Some(Self::Dtn),
            10 => Some(Self::Qso),
            11 => Some(Self::Aprs),
            12 => Some(Self::Kiss),
            13 => Some(Self::Bulletin),
            14 => Some(Self::Relay),
            255 => Some(Self::Extended),
            _ => None,
        }
    }
}

/// Wire gear index (`0..=10`) matching L1 Wire v2 (`0x42`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GearId {
    G0 = 0,
    G1 = 1,
    G2 = 2,
    G3 = 3,
    G4 = 4,
    G5 = 5,
    G6 = 6,
    G7 = 7,
    N1 = 8,
    N2 = 9,
    N3 = 10,
}

impl GearId {
    pub const ALL: [GearId; 11] = [
        Self::G0,
        Self::G1,
        Self::G2,
        Self::G3,
        Self::G4,
        Self::G5,
        Self::G6,
        Self::G7,
        Self::N1,
        Self::N2,
        Self::N3,
    ];

    pub fn from_idx(idx: u8) -> Option<Self> {
        match idx {
            0 => Some(Self::G0),
            1 => Some(Self::G1),
            2 => Some(Self::G2),
            3 => Some(Self::G3),
            4 => Some(Self::G4),
            5 => Some(Self::G5),
            6 => Some(Self::G6),
            7 => Some(Self::G7),
            8 => Some(Self::N1),
            9 => Some(Self::N2),
            10 => Some(Self::N3),
            _ => None,
        }
    }

    pub fn from_str_id(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "G0" => Some(Self::G0),
            "G1" => Some(Self::G1),
            "G2" => Some(Self::G2),
            "G3" => Some(Self::G3),
            "G4" => Some(Self::G4),
            "G5" => Some(Self::G5),
            "G6" => Some(Self::G6),
            "G7" => Some(Self::G7),
            "N1" => Some(Self::N1),
            "N2" => Some(Self::N2),
            "N3" => Some(Self::N3),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::G0 => "G0",
            Self::G1 => "G1",
            Self::G2 => "G2",
            Self::G3 => "G3",
            Self::G4 => "G4",
            Self::G5 => "G5",
            Self::G6 => "G6",
            Self::G7 => "G7",
            Self::N1 => "N1",
            Self::N2 => "N2",
            Self::N3 => "N3",
        }
    }

    pub fn is_narrow(self) -> bool {
        matches!(self, Self::G0 | Self::N1 | Self::N2 | Self::N3)
    }

    pub fn is_wide(self) -> bool {
        !self.is_narrow()
    }
}

/// 8-bit capability bitmask carried in L1 Header-Only Micro-Beacons.
pub mod beacon_caps {
    pub const NONE: u8 = 0x00;
    pub const QRP: u8 = 0x01;
    pub const POTA: u8 = 0x02;
    pub const SOTA: u8 = 0x04;
    pub const IGATE: u8 = 0x08;
    pub const BBS: u8 = 0x10;
    pub const WINLINK: u8 = 0x20;
    pub const WIDE: u8 = 0x40;
    pub const SPOTTER: u8 = 0x80;
}

/// ADIF 3.1.4 amateur band for a dial frequency in Hz (`"160m"` … `"6m"`, `"4m"`), or `None`
/// outside the bands. The single band table shared by QSY cross-band checks in `ohf-l2`, the
/// GUI/TUI pre-checks and ADIF logging in `ohf-app`, so they can never disagree.
pub fn amateur_band_for_freq_hz(freq_hz: f64) -> Option<&'static str> {
    if !freq_hz.is_finite() || freq_hz <= 0.0 {
        return None;
    }
    const BANDS: [(f64, f64, &str); 12] = [
        (1.8, 2.0, "160m"),
        (3.5, 4.0, "80m"),
        (5.06, 5.45, "60m"),
        (7.0, 7.3, "40m"),
        (10.1, 10.15, "30m"),
        (14.0, 14.35, "20m"),
        (18.068, 18.168, "17m"),
        (21.0, 21.45, "15m"),
        (24.89, 24.99, "12m"),
        (28.0, 29.7, "10m"),
        (50.0, 54.0, "6m"),
        (70.0, 71.0, "4m"),
    ];
    let mhz = freq_hz / 1e6;
    BANDS
        .iter()
        .find(|(lo, hi, _)| (*lo..=*hi).contains(&mhz))
        .map(|(_, _, name)| *name)
}

#[cfg(test)]
mod band_tests {
    use super::amateur_band_for_freq_hz;

    #[test]
    fn adif_band_edges() {
        assert_eq!(amateur_band_for_freq_hz(5_100_000.0), Some("60m"));
        assert_eq!(amateur_band_for_freq_hz(5_403_500.0), Some("60m"));
        assert_eq!(amateur_band_for_freq_hz(5_500_000.0), None);
        assert_eq!(amateur_band_for_freq_hz(14_115_000.0), Some("20m"));
        assert_eq!(amateur_band_for_freq_hz(10_000_000.0), None);
        assert_eq!(amateur_band_for_freq_hz(f64::NAN), None);
    }
}
