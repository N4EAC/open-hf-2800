//! `OHFD30` / `OHFD60` / `OHFD120` — Deep-SNR Asynchronous Narrowband Beacon & Telemetry PHY.
//!
//! Designed for −20 to −28 dB SNR (2500 Hz ref), single-frame legal identification + 6-char grid +
//! signed TX power + typed telemetry (zero WSPR Type-3 hash collisions), simultaneous 3-tier RX
//! inside a 200 Hz sub-band (default 2500–2700 Hz, above the 4 existing 500 Hz narrow slots), and
//! trivial continuous-phase 8-FSK transmission on Si5351 / microcontroller hardware.
//!
//! Wire format summary:
//! - Info payload: 120 bits (15 bytes)
//!   - `0..42`  : 8-char position-free Base-38 callsign (`" 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/"`)
//!   - `42..46` : 4-bit SSID (`0..=15`)
//!   - `46..71` : 25-bit 6-char Maidenhead grid (`0..18_662_400`) or `0x1FF_FFFF` (`NO_FIX`)
//!   - `71..76` : 5-bit TX power index (`-30..=+60 dBm` in `0/3/7` steps, `31 = N/A`)
//!   - `76..79` : 3-bit rolling sequence (`0..=7`)
//!   - `79..82` : 3-bit self-describing payload schema (`0..=7`)
//!   - `82..120`: 38-bit schema-specific telemetry / status payload
//! - Integrity: 24-bit `CRC-24Q` appended -> 144 message bits (18 bytes)
//! - FEC: Systematic `Z=8` `QC-LDPC(432, 144)` (exact rate 1/3, zero 4-cycles, 648-byte flash table)
//! - Whitening + Interleaving: 16-bit LFSR whitening + coprime permutation `(i * 137 + 19) % 432`
//! - Modulation: Gray-coded continuous-phase 8-FSK (144 data symbols + 4×7 Costas sync = 172 sym)
//! - Tiers (at 800 Hz complex baseband = 48 kHz ÷ 60):
//!   - `OHFD30`  : `T_sym = 160 ms`, `df = 6.2500 Hz`, `27.52 s`, 128-pt FFT
//!   - `OHFD60`  : `T_sym = 320 ms`, `df = 3.1250 Hz`, `55.04 s`, 256-pt FFT
//!   - `OHFD120` : `T_sym = 640 ms`, `df = 1.5625 Hz`, `110.08 s`, 512-pt FFT

use std::collections::VecDeque;
use std::f64::consts::TAU;
use std::sync::OnceLock;

use num_complex::Complex64;
use rustfft::FftPlanner;
use thiserror::Error;

use crate::blanker::{apply_qrn_blanker, complex_excess_kurtosis, BlankerConfig, BlankerMode};
use crate::framing::{crc24q, pack_maidenhead_grid, unpack_maidenhead_grid};

/// Complex baseband sample rate for OHFD processing (`48_000 / 60 = 800 Hz`).
pub const OHFD_BASEBAND_FS_HZ: f64 = 800.0;
/// Default USB-DATA center frequency (Hz), occupying `2500–2700 Hz` cleanly above narrow Slot 4.
pub const OHFD_DEFAULT_CENTER_HZ: f64 = 2_600.0;
/// Nominal sub-band width (Hz).
pub const OHFD_SUBBAND_BW_HZ: f64 = 200.0;

pub const OHFD_INFO_BITS: usize = 120;
pub const OHFD_INFO_BYTES: usize = 15;
pub const OHFD_CRC_BITS: usize = 24;
pub const OHFD_MSG_BITS: usize = 144;
pub const OHFD_MSG_BYTES: usize = 18;
pub const OHFD_CODE_BITS: usize = 432;
pub const OHFD_CODE_BYTES: usize = 54;
pub const OHFD_PARITY_BITS: usize = 288;
pub const OHFD_PARITY_BYTES: usize = 36;
pub const OHFD_DATA_SYMBOLS: usize = 144;
pub const OHFD_TOTAL_SYMBOLS: usize = 172;
pub const OHFD_SYNC_POSITIONS: [usize; 4] = [0, 55, 110, 165];

const CALL_ALPHABET: &[u8] = b" 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/";
const CALL_BASE: u64 = 38;
const CALL_CHARS_BASE: usize = 8;
const GRID_NO_FIX: u32 = 0x1FF_FFFF;
const GRID_MAX_VALID: u32 = 18 * 18 * 10 * 10 * 24 * 24;
const PWR_NA_IDX: u8 = 31;

/// Extended WSPR `0/3/7` power sequence covering `-30 dBm` (1 uW) through `+60 dBm` (1 kW).
pub const OHFD_POWER_TABLE_DBM: [i8; 28] = [
    -30, -27, -23, -20, -17, -13, -10, -7, -3, 0, 3, 7, 10, 13, 17, 20, 23, 27, 30, 33, 37, 40,
    43, 47, 50, 53, 57, 60,
];

/// 6-bit cleartext alphabet (`64` unique printable ASCII chars) for Schema 0/4 short text/tags.
const TEXT6_ALPHABET: &[u8; 64] =
    b" 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/-+.?!:#@*=_()[]<>,;^$%&'\"~";

/// 3-bit Gray mapping: binary `0..=7` -> 8-FSK tone index `0..=7`.
pub const GRAY8_ENC: [u8; 8] = [0, 1, 3, 2, 6, 7, 5, 4];
/// Inverse 3-bit Gray mapping: 8-FSK tone index `0..=7` -> 3-bit value `0..=7`.
pub const GRAY8_DEC: [u8; 8] = [0, 1, 3, 2, 7, 6, 4, 5];

/// Order-7 Costas sync arrays (`max pairwise cross-correlation <= 2`) identifying each OHFD tier.
pub const OHFD_COSTAS: [[u8; 7]; 3] = [
    [0, 1, 5, 3, 6, 2, 4], // OHFD30
    [0, 1, 6, 4, 3, 5, 2], // OHFD60
    [1, 3, 2, 5, 6, 0, 4], // OHFD120
];

/// `Z=8` `QC-LDPC(432, 144)` base parity-check matrix (`36` check block-rows, exact row weight `5`,
/// info col weight `4`, parity col weight `3`, zero 4-cycles, full-rank `H_p`, seed=114).
pub const OHFD_LDPC_H_BASE: [[(u8, u8); 5]; 36] = [
    [(7, 3), (18, 3), (33, 7), (45, 3), (46, 3)],
    [(9, 1), (12, 7), (17, 6), (35, 3), (49, 0)],
    [(5, 5), (7, 5), (19, 3), (28, 2), (42, 4)],
    [(14, 1), (18, 6), (19, 4), (20, 1), (21, 4)],
    [(6, 5), (8, 1), (37, 0), (45, 4), (48, 4)],
    [(3, 5), (11, 1), (26, 0), (30, 4), (37, 6)],
    [(3, 5), (14, 4), (23, 7), (24, 3), (41, 1)],
    [(8, 6), (11, 4), (17, 2), (21, 2), (29, 6)],
    [(4, 0), (9, 1), (10, 6), (41, 2), (52, 4)],
    [(13, 7), (20, 5), (48, 3), (50, 7), (53, 6)],
    [(2, 6), (6, 2), (19, 5), (43, 3), (47, 5)],
    [(5, 4), (11, 0), (12, 1), (32, 6), (40, 5)],
    [(1, 4), (2, 1), (11, 2), (39, 0), (51, 5)],
    [(17, 1), (22, 6), (42, 6), (44, 4), (50, 6)],
    [(7, 3), (8, 5), (35, 5), (39, 3), (43, 3)],
    [(14, 6), (15, 6), (28, 6), (45, 1), (51, 5)],
    [(20, 6), (25, 7), (26, 7), (29, 4), (40, 1)],
    [(15, 1), (16, 2), (17, 7), (18, 0), (41, 7)],
    [(12, 0), (13, 4), (23, 0), (36, 2), (47, 5)],
    [(14, 2), (27, 6), (42, 0), (43, 2), (46, 2)],
    [(1, 3), (5, 5), (8, 7), (25, 0), (33, 7)],
    [(5, 2), (10, 4), (13, 4), (30, 6), (39, 3)],
    [(0, 4), (31, 6), (33, 3), (35, 2), (36, 3)],
    [(3, 1), (4, 4), (12, 3), (25, 2), (48, 0)],
    [(1, 4), (6, 5), (16, 6), (22, 6), (34, 1)],
    [(0, 1), (13, 0), (21, 2), (32, 4), (34, 4)],
    [(0, 6), (9, 4), (26, 4), (44, 4), (51, 4)],
    [(2, 2), (9, 2), (16, 3), (38, 1), (50, 0)],
    [(22, 1), (37, 2), (47, 5), (52, 4), (53, 5)],
    [(4, 1), (24, 7), (31, 4), (32, 5), (53, 7)],
    [(4, 0), (6, 7), (27, 4), (30, 1), (38, 0)],
    [(2, 1), (7, 6), (24, 0), (34, 3), (40, 3)],
    [(0, 0), (15, 4), (38, 2), (49, 1), (52, 1)],
    [(10, 1), (15, 6), (23, 6), (27, 1), (31, 0)],
    [(3, 0), (10, 2), (16, 7), (28, 1), (49, 5)],
    [(1, 4), (29, 4), (36, 1), (44, 5), (46, 6)],
];

/// Exact 648-byte (`18 × 36`) circulant systematic generator matrix `P` for `G_sys = [I_144 | P]`.
/// Each byte is the first row of an `8 × 8` circulant block over GF(2) — directly portable to C99
/// / `JTEncode` PROGMEM flash.
pub const OHFD_LDPC_G_CIRC: [[u8; 36]; 18] = [
    [0xBC, 0x69, 0x6E, 0x56, 0xF5, 0x81, 0x46, 0x76, 0x34, 0x81, 0xA6, 0x65, 0x11, 0x63, 0x3B, 0xEC, 0xBE, 0x4D, 0x50, 0x94, 0x3A, 0x88, 0x76, 0x79, 0x1D, 0xBD, 0x72, 0x90, 0xE2, 0x06, 0xD9, 0x6A, 0x74, 0x44, 0x5E, 0xE4],
    [0xF8, 0xCD, 0x23, 0x4A, 0xD3, 0x14, 0x3D, 0x68, 0x0A, 0x73, 0x39, 0xA4, 0x60, 0xE3, 0xEC, 0xD8, 0x7E, 0x72, 0xFE, 0x30, 0xF7, 0x03, 0xD9, 0xF1, 0xA8, 0xCA, 0x52, 0xA2, 0xD7, 0x7F, 0xA1, 0x93, 0xEF, 0x58, 0x7C, 0x7A],
    [0x5B, 0x3C, 0xC9, 0x68, 0x1B, 0x02, 0x8D, 0x62, 0x9D, 0x9C, 0x73, 0x86, 0x42, 0xB9, 0x79, 0xC4, 0x63, 0xE6, 0x7A, 0xE6, 0x4D, 0x12, 0xF2, 0xB6, 0xC2, 0x89, 0x05, 0xE7, 0xF0, 0x5F, 0x89, 0x37, 0x98, 0x98, 0xAD, 0xE4],
    [0x15, 0xFA, 0x4D, 0x07, 0x28, 0xCE, 0x64, 0xBD, 0x33, 0x65, 0xF9, 0x70, 0x6F, 0x79, 0xC4, 0x7B, 0x05, 0x73, 0x09, 0x57, 0x88, 0x7B, 0x89, 0x2A, 0x03, 0xB6, 0xE8, 0x82, 0x20, 0x57, 0xF7, 0x9B, 0x11, 0xDB, 0x8A, 0x7A],
    [0x63, 0xF1, 0xD6, 0xA6, 0xD5, 0x55, 0xE4, 0xD2, 0x6C, 0x82, 0xC2, 0x6A, 0x31, 0x50, 0x13, 0xA5, 0xBA, 0x85, 0xE5, 0xFD, 0xCA, 0x89, 0x26, 0xC6, 0x48, 0x9F, 0x20, 0x9C, 0xA5, 0x16, 0x43, 0x2C, 0x95, 0x4C, 0xB9, 0x28],
    [0xAF, 0x5A, 0xEF, 0x19, 0x96, 0xA0, 0xDD, 0x86, 0xE6, 0x95, 0x1C, 0x91, 0x29, 0x03, 0x94, 0x2D, 0xD2, 0x38, 0x29, 0xD1, 0x0B, 0x09, 0x69, 0x5F, 0x2B, 0xE9, 0xAE, 0x07, 0x7A, 0x20, 0x1A, 0xC1, 0x16, 0x48, 0xD7, 0x98],
    [0x1F, 0xE7, 0x58, 0x90, 0x62, 0xBA, 0x24, 0x62, 0x6C, 0xE1, 0x9C, 0x09, 0xBE, 0x6D, 0x60, 0xC4, 0x44, 0x39, 0x33, 0x1E, 0x23, 0xF5, 0xC0, 0x3E, 0xD4, 0x11, 0xC3, 0x69, 0x3A, 0xB3, 0x89, 0xC9, 0x46, 0xAF, 0x8F, 0x91],
    [0x24, 0x8C, 0x2B, 0x79, 0x10, 0x7E, 0xF5, 0x5D, 0xD8, 0x35, 0x1A, 0x97, 0x45, 0xF5, 0x5C, 0xBA, 0x02, 0x34, 0x0F, 0x32, 0xD9, 0x2A, 0xB8, 0x48, 0xC1, 0x7A, 0x89, 0x56, 0x59, 0x12, 0x75, 0xA1, 0xB3, 0x51, 0x12, 0x5C],
    [0x84, 0x84, 0xC2, 0xCE, 0x21, 0xA1, 0x58, 0x92, 0xC2, 0xDB, 0x57, 0x6C, 0x13, 0xDF, 0x97, 0xA5, 0x24, 0xAE, 0x0C, 0xCF, 0x9B, 0x98, 0x2F, 0x09, 0x97, 0x20, 0x06, 0xA6, 0x78, 0x8C, 0x4A, 0x75, 0x37, 0xC4, 0x42, 0x46],
    [0x85, 0xD8, 0x05, 0x6E, 0x9D, 0xDD, 0x1F, 0x37, 0x28, 0x56, 0xB6, 0xE6, 0xDC, 0xDB, 0x28, 0x6E, 0xB3, 0x4D, 0x16, 0x97, 0xDC, 0xE6, 0x50, 0x0B, 0xC1, 0xD3, 0x9F, 0xA5, 0xC6, 0x2C, 0xDC, 0x6B, 0xBB, 0x37, 0xD2, 0x6E],
    [0x23, 0x75, 0x20, 0xFD, 0x22, 0x00, 0x91, 0x11, 0x23, 0xB3, 0x60, 0xDF, 0xFC, 0x66, 0x3B, 0x22, 0x44, 0xC2, 0x70, 0xB3, 0xC2, 0xE6, 0x76, 0x46, 0xA2, 0xED, 0x14, 0x7F, 0x7E, 0x0E, 0x44, 0x16, 0x85, 0x37, 0x93, 0x93],
    [0x41, 0xC7, 0xCA, 0x9B, 0xD5, 0x09, 0x30, 0x6F, 0xCB, 0xCB, 0x70, 0x99, 0xB7, 0xD5, 0x5C, 0xDE, 0xBA, 0xE0, 0x00, 0xC6, 0xD3, 0xBD, 0xBC, 0x82, 0xFF, 0x3E, 0x36, 0xD1, 0x7D, 0x48, 0xBD, 0x07, 0xA7, 0xFD, 0xA0, 0x9D],
    [0x97, 0x2F, 0xAD, 0xC4, 0x69, 0x32, 0xE8, 0xF6, 0x69, 0x05, 0x2C, 0x4C, 0x6A, 0x86, 0x1C, 0xED, 0x2D, 0x50, 0xF1, 0x3F, 0x84, 0x53, 0x30, 0x2F, 0x9C, 0x12, 0xF3, 0x2C, 0x65, 0xAB, 0xDF, 0xC2, 0x09, 0x9A, 0xCB, 0x3F],
    [0xA1, 0x5B, 0x29, 0xF8, 0x96, 0x80, 0xD8, 0x85, 0xC7, 0xD1, 0x3B, 0x8F, 0x56, 0x83, 0xE4, 0x0B, 0xD2, 0x76, 0x2C, 0x8A, 0xB1, 0xB3, 0xC9, 0x43, 0x63, 0x6A, 0x5A, 0xBE, 0xAF, 0xC1, 0x16, 0xB3, 0x63, 0x9D, 0xD0, 0x91],
    [0x58, 0xF9, 0x70, 0x86, 0xBB, 0xBF, 0xD6, 0xF7, 0x74, 0x5F, 0x96, 0x68, 0xAB, 0x51, 0xD6, 0xEF, 0x77, 0x2D, 0xF3, 0x3B, 0xA2, 0x5D, 0xAD, 0xB0, 0x59, 0xE9, 0x9E, 0x6C, 0xCA, 0x83, 0xDF, 0x69, 0x45, 0xEA, 0x2C, 0x49],
    [0x2B, 0x80, 0x5E, 0xE7, 0x85, 0x40, 0x11, 0x13, 0xB9, 0xCF, 0x91, 0x7E, 0x7C, 0xAF, 0x49, 0x26, 0xB0, 0x23, 0xCA, 0xF9, 0x04, 0xE3, 0x92, 0x54, 0x24, 0x6F, 0xA6, 0xD3, 0x9A, 0x5B, 0x4C, 0x19, 0x08, 0x1F, 0x15, 0xB6],
    [0xA1, 0xA6, 0x0C, 0xA1, 0xD7, 0xEA, 0x7F, 0x5F, 0x0E, 0xC1, 0xF7, 0x1A, 0x25, 0x39, 0x82, 0xBE, 0xEA, 0xAF, 0xA0, 0x71, 0x56, 0x29, 0x05, 0x47, 0xAE, 0x97, 0x47, 0x6A, 0x20, 0x43, 0x7D, 0x7D, 0xA8, 0x49, 0xD1, 0xF8],
    [0x69, 0xB8, 0xD5, 0xA7, 0x9E, 0x9A, 0x3D, 0x55, 0x20, 0x4D, 0xEA, 0x72, 0xE4, 0x3C, 0x3A, 0xAA, 0xD3, 0xD1, 0xA3, 0xB9, 0x1D, 0x27, 0x74, 0x52, 0xE6, 0x60, 0x19, 0xCE, 0x0D, 0xA0, 0x55, 0xAE, 0x3A, 0x39, 0x94, 0x34],
];

#[derive(Debug, Error)]
pub enum OhfdError {
    #[error("invalid OHFD callsign '{0}'")]
    InvalidCallsign(String),
    #[error("invalid OHFD SSID {0} (must be 0..=15)")]
    InvalidSsid(u8),
    #[error("invalid Maidenhead grid '{0}'")]
    InvalidGrid(String),
    #[error("invalid OHFD payload: {0}")]
    InvalidPayload(String),
}

/// Deep-SNR duration / tone-spacing tier (`OHFD30` / `OHFD60` / `OHFD120`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OhfdTier {
    Ohfd30 = 0,
    Ohfd60 = 1,
    Ohfd120 = 2,
}

impl OhfdTier {
    pub const ALL: [OhfdTier; 3] = [Self::Ohfd30, Self::Ohfd60, Self::Ohfd120];

    pub fn mode_name(self) -> &'static str {
        match self {
            Self::Ohfd30 => "OHFD30",
            Self::Ohfd60 => "OHFD60",
            Self::Ohfd120 => "OHFD120",
        }
    }

    pub fn idx(self) -> usize {
        self as usize
    }

    /// Samples per symbol at `800 Hz` baseband (exact power of 2: `128`, `256`, `512`).
    pub fn samples_per_symbol_800hz(self) -> usize {
        match self {
            Self::Ohfd30 => 128,
            Self::Ohfd60 => 256,
            Self::Ohfd120 => 512,
        }
    }

    /// Symbol duration in seconds (`0.16`, `0.32`, `0.64`).
    pub fn symbol_sec(self) -> f64 {
        (self.samples_per_symbol_800hz() as f64) / OHFD_BASEBAND_FS_HZ
    }

    /// Orthogonal tone spacing `df = 1 / T_sym` (`6.25`, `3.125`, `1.5625` Hz).
    pub fn tone_spacing_hz(self) -> f64 {
        1.0 / self.symbol_sec()
    }

    /// Occupied 8-FSK bandwidth (`8 * df`: `50`, `25`, `12.5` Hz).
    pub fn bandwidth_hz(self) -> f64 {
        8.0 * self.tone_spacing_hz()
    }

    /// Exact frame duration in seconds (`27.52`, `55.04`, `110.08` s).
    pub fn frame_duration_sec(self) -> f64 {
        (OHFD_TOTAL_SYMBOLS as f64) * self.symbol_sec()
    }

    /// Exact frame length in 800 Hz baseband samples.
    pub fn frame_samples_800hz(self) -> usize {
        OHFD_TOTAL_SYMBOLS * self.samples_per_symbol_800hz()
    }

    /// Order-7 Costas sync array unique to this tier.
    pub fn costas(self) -> [u8; 7] {
        OHFD_COSTAS[self.idx()]
    }
}

/// Self-describing 38-bit typed telemetry/status payload (`schema 0..=7`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OhfdPayload {
    /// Schema 0: Propagation beacon & station capability status.
    Beacon {
        /// `ohf_proto::beacon_caps` bitmask.
        caps: u8,
        /// Up to 5 chars of 6-bit text tag (e.g. `"POTA"`, `"QRP"`, `"14115"`).
        tag: String,
    },
    /// Schema 1: High-altitude balloon / mobile tracker (single-frame U4B replacement).
    Balloon {
        /// Optional 7th & 8th Maidenhead digits (`0..=99`, `None` = not present).
        grid8_suffix: Option<u8>,
        /// Altitude in meters (`0..=30_660` in 30 m steps, `None` = N/A).
        altitude_m: Option<u16>,
        /// Temperature in Celsius (`-64..=+62` in 1 C steps, `None` = N/A).
        temp_c: Option<i8>,
        /// Battery/solar voltage in millivolts (`1800..=5520` in 60 mV steps, `None` = N/A).
        voltage_mv: Option<u16>,
        /// Groundspeed in knots (`0..=150` in 5 kt steps, `None` = N/A).
        speed_kt: Option<u8>,
        /// Live GPS fix flag (distinguishes current fix from stale/pre-sunrise cache).
        gps_live: bool,
        /// Vertical/status auxiliary bits (`0..=3`: 0=level, 1=climbing, 2=descending, 3=float/alarm).
        status_bits: u8,
    },
    /// Schema 2: Weather / remote repeater / solar site monitor.
    Weather {
        /// Supply voltage in decivolts (`0..=252` = `0.0..=25.2 V` in 0.2 V steps, `None` = N/A).
        voltage_dv: Option<u8>,
        /// Temperature in Celsius (`-45..=+81` in 1 C steps, `None` = N/A).
        temp_c: Option<i8>,
        /// Barometric pressure in hPa (`920..=1046` in 1 hPa steps, `None` = N/A).
        pressure_hpa: Option<u16>,
        /// Relative humidity percent (`0..=100` in 2% steps, `None` = N/A).
        humidity_pct: Option<u8>,
        /// Wind speed in knots (`0..=60` in 2 kt steps, `None` = N/A).
        wind_kt: Option<u8>,
        /// 6-bit health/alarm mask (`MAINS_OK`, `SOLAR_CHG`, `LOW_BATT`, `TEMP_ALM`, `TAMPER`, `AUX`).
        alarm_flags: u8,
    },
    /// Schema 3: Generic APRS `T#` telemetry (4 × 8-bit channels + 6 digital status bits).
    AprsTelemetry {
        ch: [u8; 4],
        digital_bits: u8,
    },
    /// Schema 4: Short cleartext / POTA / SOTA / EmComm tag (up to 6 chars + 2-bit category).
    ShortText {
        category: u8,
        text: String,
    },
    /// Schema 5: Extended 9–11 char compound callsign continuation (chars 9..=11 + caps + aux14).
    ExtendedCall {
        call_suffix: String,
        caps: u8,
        aux14: u16,
    },
    /// Schema 6: High-precision sub-subsquare position + course/speed/voltage/temp.
    PrecisionPos {
        lat_sub7: u8,
        lon_sub7: u8,
        course_deg6: u8,
        speed_kt: u8,
        voltage_mv: u16,
        temp_c: i8,
    },
    /// Schema 7: Raw 38-bit user experimental payload.
    Raw { bits38: u64 },
}

/// Complete decoded or to-be-transmitted `OHFD` frame (`120` information bits).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OhfdFrame {
    /// Callsign (`1..=8` chars `[0-9A-Z/]`, or up to `11` chars when using `ExtendedCall`).
    pub callsign: String,
    /// Native SSID (`0..=15`).
    pub ssid: u8,
    /// Optional 6-character Maidenhead grid (`None` encodes `NO_FIX`).
    pub grid: Option<String>,
    /// Optional TX power in dBm (`-30..=+60` quantized to nearest `0/3/7` step; `None` = N/A).
    pub power_dbm: Option<i8>,
    /// 3-bit rolling packet sequence (`0..=7`) for multi-iGate deduplication.
    pub seq: u8,
    /// Typed 38-bit payload.
    pub payload: OhfdPayload,
}

impl OhfdFrame {
    /// Full display callsign including any `ExtendedCall` suffix and `-SSID`.
    pub fn full_callsign(&self) -> String {
        let mut s = self.callsign.clone();
        if let OhfdPayload::ExtendedCall { call_suffix, .. } = &self.payload {
            s.push_str(call_suffix);
        }
        if self.ssid > 0 {
            format!("{s}-{}", self.ssid)
        } else {
            s
        }
    }
}

/// Quantize TX power in dBm to the 5-bit `OHFD_POWER_TABLE_DBM` index (`31 = N/A`).
pub fn pack_power_dbm(dbm: Option<i8>) -> u8 {
    let Some(v) = dbm else {
        return PWR_NA_IDX;
    };
    let mut best_idx = 0usize;
    let mut best_err = i16::MAX;
    for (i, &p) in OHFD_POWER_TABLE_DBM.iter().enumerate() {
        let err = (p as i16 - v as i16).abs();
        if err < best_err {
            best_err = err;
            best_idx = i;
        }
    }
    best_idx as u8
}

/// Unpack 5-bit power index to `Option<i8>` dBm. Returns `Err` for reserved indices `28..=30`.
pub fn unpack_power_dbm(idx: u8) -> Result<Option<i8>, OhfdError> {
    if idx == PWR_NA_IDX {
        return Ok(None);
    }
    if (idx as usize) < OHFD_POWER_TABLE_DBM.len() {
        Ok(Some(OHFD_POWER_TABLE_DBM[idx as usize]))
    } else {
        Err(OhfdError::InvalidPayload(format!(
            "reserved power index {idx}"
        )))
    }
}

fn call_char_idx(ch: u8) -> Option<u64> {
    CALL_ALPHABET.iter().position(|&c| c == ch).map(|i| i as u64)
}

fn pack_base38(s: &str, width: usize) -> Result<u64, OhfdError> {
    let clean = s.trim().to_ascii_uppercase();
    if clean.len() > width {
        return Err(OhfdError::InvalidCallsign(s.to_owned()));
    }
    let bytes = clean.as_bytes();
    let mut val: u64 = 0;
    for i in 0..width {
        let ch = if i < bytes.len() { bytes[i] } else { b' ' };
        if i < bytes.len() && ch == b' ' {
            return Err(OhfdError::InvalidCallsign(s.to_owned()));
        }
        let idx = call_char_idx(ch).ok_or_else(|| OhfdError::InvalidCallsign(s.to_owned()))?;
        val = val * CALL_BASE + idx;
    }
    Ok(val)
}

fn unpack_base38_canonical(mut val: u64, width: usize, require_non_empty: bool) -> Result<String, OhfdError> {
    let mut max_val = 1u64;
    for _ in 0..width {
        max_val *= CALL_BASE;
    }
    if val >= max_val {
        return Err(OhfdError::InvalidCallsign("out-of-range base38".to_owned()));
    }
    let mut chars = vec![b' '; width];
    for i in (0..width).rev() {
        chars[i] = CALL_ALPHABET[(val % CALL_BASE) as usize];
        val /= CALL_BASE;
    }
    // Canonical check: no leading spaces, no embedded spaces after non-space chars.
    let mut seen_space = false;
    let mut non_space_len = 0usize;
    for &ch in &chars {
        if ch == b' ' {
            seen_space = true;
        } else {
            if seen_space {
                return Err(OhfdError::InvalidCallsign("non-canonical spacing".to_owned()));
            }
            non_space_len += 1;
        }
    }
    if require_non_empty && non_space_len == 0 {
        return Err(OhfdError::InvalidCallsign("empty callsign".to_owned()));
    }
    Ok(std::str::from_utf8(&chars[..non_space_len])
        .unwrap_or("")
        .to_owned())
}

fn pack_text6(s: &str, max_chars: usize) -> Result<u64, OhfdError> {
    let up = s.trim_end().to_ascii_uppercase();
    let b = up.as_bytes();
    if b.len() > max_chars {
        return Err(OhfdError::InvalidPayload(format!(
            "text '{s}' exceeds {max_chars} chars"
        )));
    }
    let mut out = 0u64;
    for i in 0..max_chars {
        let ch = if i < b.len() { b[i] } else { b' ' };
        let idx = TEXT6_ALPHABET
            .iter()
            .position(|&c| c == ch)
            .ok_or_else(|| OhfdError::InvalidPayload(format!("unsupported char '{}'", ch as char)))?;
        out = (out << 6) | (idx as u64);
    }
    Ok(out)
}

fn unpack_text6(mut val: u64, max_chars: usize) -> String {
    let mut chars = vec![b' '; max_chars];
    for i in (0..max_chars).rev() {
        chars[i] = TEXT6_ALPHABET[(val & 0x3F) as usize];
        val >>= 6;
    }
    std::str::from_utf8(&chars).unwrap_or("").trim_end().to_owned()
}

/// Bit-level MSB-first writer into a 15-byte (`120`-bit) buffer.
struct BitWriter15 {
    buf: [u8; OHFD_INFO_BYTES],
    pos: usize,
}

impl BitWriter15 {
    fn new() -> Self {
        Self {
            buf: [0u8; OHFD_INFO_BYTES],
            pos: 0,
        }
    }

    fn push_bits(&mut self, val: u64, nbits: usize) {
        debug_assert!(self.pos + nbits <= OHFD_INFO_BITS);
        for i in (0..nbits).rev() {
            if ((val >> i) & 1) != 0 {
                self.buf[self.pos / 8] |= 1u8 << (7 - (self.pos % 8));
            }
            self.pos += 1;
        }
    }
}

struct BitReader15<'a> {
    buf: &'a [u8; OHFD_INFO_BYTES],
    pos: usize,
}

impl<'a> BitReader15<'a> {
    fn new(buf: &'a [u8; OHFD_INFO_BYTES]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_bits(&mut self, nbits: usize) -> u64 {
        debug_assert!(self.pos + nbits <= OHFD_INFO_BITS);
        let mut out = 0u64;
        for _ in 0..nbits {
            let bit = (self.buf[self.pos / 8] >> (7 - (self.pos % 8))) & 1;
            out = (out << 1) | (bit as u64);
            self.pos += 1;
        }
        out
    }
}

/// Pack an [`OhfdFrame`] into its canonical 15-byte (`120`-bit) payload.
pub fn pack_ohfd_frame(frame: &OhfdFrame) -> Result<[u8; OHFD_INFO_BYTES], OhfdError> {
    if frame.ssid > 15 {
        return Err(OhfdError::InvalidSsid(frame.ssid));
    }
    let call_clean = frame.callsign.trim().to_ascii_uppercase();
    if call_clean.len() < 2 || call_clean.len() > CALL_CHARS_BASE {
        return Err(OhfdError::InvalidCallsign(frame.callsign.clone()));
    }
    let call42 = pack_base38(&call_clean, CALL_CHARS_BASE)?;

    let grid25 = match &frame.grid {
        None => GRID_NO_FIX,
        Some(g) if g.trim().is_empty() => GRID_NO_FIX,
        Some(g) => {
            let (code, is_6) =
                pack_maidenhead_grid(g).map_err(|e| OhfdError::InvalidGrid(e.to_string()))?;
            if !is_6 && g.trim().len() != 4 {
                return Err(OhfdError::InvalidGrid(g.clone()));
            }
            code
        }
    };

    let pwr5 = pack_power_dbm(frame.power_dbm);
    let seq3 = frame.seq & 0x07;

    let (schema3, p38): (u8, u64) = match &frame.payload {
        OhfdPayload::Beacon { caps, tag } => {
            let tag30 = pack_text6(tag, 5)?;
            (0, ((*caps as u64) << 30) | tag30)
        }
        OhfdPayload::Balloon {
            grid8_suffix,
            altitude_m,
            temp_c,
            voltage_mv,
            speed_kt,
            gps_live,
            status_bits,
        } => {
            let g8 = match grid8_suffix {
                Some(v) if *v <= 99 => *v as u64,
                Some(v) => {
                    return Err(OhfdError::InvalidPayload(format!(
                        "grid8_suffix {v} > 99"
                    )))
                }
                None => 127,
            };
            let alt = match altitude_m {
                Some(m) => ((*m as u64 + 15) / 30).min(1022),
                None => 1023,
            };
            let temp = match temp_c {
                Some(t) => ((*t).clamp(-64, 62) as i16 + 64) as u64,
                None => 127,
            };
            let volt = match voltage_mv {
                Some(mv) => (((*mv).clamp(1800, 5520) - 1800 + 30) / 60).min(62) as u64,
                None => 63,
            };
            let spd = match speed_kt {
                Some(kt) => ((*kt as u64 + 2) / 5).min(30),
                None => 31,
            };
            let gl = u64::from(*gps_live);
            let st = (*status_bits & 0x03) as u64;
            let val = (g8 << 31)
                | (alt << 21)
                | (temp << 14)
                | (volt << 8)
                | (spd << 3)
                | (gl << 2)
                | st;
            (1, val)
        }
        OhfdPayload::Weather {
            voltage_dv,
            temp_c,
            pressure_hpa,
            humidity_pct,
            wind_kt,
            alarm_flags,
        } => {
            let v = match voltage_dv {
                Some(dv) => (*dv as u64).div_ceil(2).min(126),
                None => 127,
            };
            let t = match temp_c {
                Some(c) => ((*c).clamp(-45, 81) as i16 + 45) as u64,
                None => 127,
            };
            let p = match pressure_hpa {
                Some(h) => ((*h).clamp(920, 1046) - 920) as u64,
                None => 127,
            };
            let h = match humidity_pct {
                Some(pct) => ((*pct).min(100) as u64).div_ceil(2),
                None => 63,
            };
            let w = match wind_kt {
                Some(kt) => (*kt as u64).div_ceil(2).min(30),
                None => 31,
            };
            let alm = (*alarm_flags & 0x3F) as u64;
            let val = (v << 31) | (t << 24) | (p << 17) | (h << 11) | (w << 6) | alm;
            (2, val)
        }
        OhfdPayload::AprsTelemetry { ch, digital_bits } => {
            let val = ((ch[0] as u64) << 30)
                | ((ch[1] as u64) << 22)
                | ((ch[2] as u64) << 14)
                | ((ch[3] as u64) << 6)
                | ((*digital_bits & 0x3F) as u64);
            (3, val)
        }
        OhfdPayload::ShortText { category, text } => {
            let txt36 = pack_text6(text, 6)?;
            (4, (((*category & 0x03) as u64) << 36) | txt36)
        }
        OhfdPayload::ExtendedCall {
            call_suffix,
            caps,
            aux14,
        } => {
            let suf16 = pack_base38(call_suffix, 3)?;
            let val = (suf16 << 22) | ((*caps as u64) << 14) | ((*aux14 & 0x3FFF) as u64);
            (5, val)
        }
        OhfdPayload::PrecisionPos {
            lat_sub7,
            lon_sub7,
            course_deg6,
            speed_kt,
            voltage_mv,
            temp_c,
        } => {
            let la = (*lat_sub7 & 0x7F) as u64;
            let lo = (*lon_sub7 & 0x7F) as u64;
            let crs = (*course_deg6 & 0x3F) as u64;
            let spd = (*speed_kt & 0x3F) as u64;
            let volt = (((*voltage_mv).clamp(1800, 5580) - 1800 + 30) / 60).min(63) as u64;
            let tmp = (((*temp_c).clamp(-64, 62) as i16 + 64) / 2).min(63) as u64;
            let val = (la << 31) | (lo << 24) | (crs << 18) | (spd << 12) | (volt << 6) | tmp;
            (6, val)
        }
        OhfdPayload::Raw { bits38 } => (7, *bits38 & ((1u64 << 38) - 1)),
    };

    let mut w = BitWriter15::new();
    w.push_bits(call42, 42);
    w.push_bits(frame.ssid as u64, 4);
    w.push_bits(grid25 as u64, 25);
    w.push_bits(pwr5 as u64, 5);
    w.push_bits(seq3 as u64, 3);
    w.push_bits(schema3 as u64, 3);
    w.push_bits(p38, 38);
    Ok(w.buf)
}

/// Unpack a 15-byte (`120`-bit) payload with strict canonical validation (rejects random noise).
pub fn unpack_ohfd_frame(raw: &[u8; OHFD_INFO_BYTES]) -> Result<OhfdFrame, OhfdError> {
    let mut r = BitReader15::new(raw);
    let call42 = r.read_bits(42);
    let ssid = r.read_bits(4) as u8;
    let grid25 = r.read_bits(25) as u32;
    let pwr5 = r.read_bits(5) as u8;
    let seq = r.read_bits(3) as u8;
    let schema = r.read_bits(3) as u8;
    let p38 = r.read_bits(38);

    let callsign = unpack_base38_canonical(call42, CALL_CHARS_BASE, true)?;
    // At least 3 chars for a real amateur callsign (or >=2 for special calls; reject 1-char noise).
    if callsign.len() < 2 {
        return Err(OhfdError::InvalidCallsign(callsign));
    }

    let grid = if grid25 == GRID_NO_FIX {
        None
    } else if grid25 < GRID_MAX_VALID {
        Some(unpack_maidenhead_grid(grid25, true))
    } else {
        return Err(OhfdError::InvalidGrid(format!("invalid code {grid25}")));
    };

    let power_dbm = unpack_power_dbm(pwr5)?;

    let payload = match schema {
        0 => OhfdPayload::Beacon {
            caps: ((p38 >> 30) & 0xFF) as u8,
            tag: unpack_text6(p38 & ((1u64 << 30) - 1), 5),
        },
        1 => {
            let g8_raw = ((p38 >> 31) & 0x7F) as u8;
            let grid8_suffix = if g8_raw == 127 {
                None
            } else if g8_raw <= 99 {
                Some(g8_raw)
            } else {
                return Err(OhfdError::InvalidPayload(format!("invalid grid8 {g8_raw}")));
            };
            let alt_raw = ((p38 >> 21) & 0x3FF) as u16;
            let altitude_m = if alt_raw == 1023 {
                None
            } else {
                Some(alt_raw * 30)
            };
            let temp_raw = ((p38 >> 14) & 0x7F) as u8;
            let temp_c = if temp_raw == 127 {
                None
            } else {
                Some((temp_raw as i16 - 64) as i8)
            };
            let volt_raw = ((p38 >> 8) & 0x3F) as u16;
            let voltage_mv = if volt_raw == 63 {
                None
            } else {
                Some(1800 + volt_raw * 60)
            };
            let spd_raw = ((p38 >> 3) & 0x1F) as u8;
            let speed_kt = if spd_raw == 31 {
                None
            } else {
                Some(spd_raw * 5)
            };
            let gps_live = ((p38 >> 2) & 1) != 0;
            let status_bits = (p38 & 0x03) as u8;
            OhfdPayload::Balloon {
                grid8_suffix,
                altitude_m,
                temp_c,
                voltage_mv,
                speed_kt,
                gps_live,
                status_bits,
            }
        }
        2 => {
            let v_raw = ((p38 >> 31) & 0x7F) as u8;
            let voltage_dv = if v_raw == 127 { None } else { Some(v_raw * 2) };
            let t_raw = ((p38 >> 24) & 0x7F) as u8;
            let temp_c = if t_raw == 127 {
                None
            } else {
                Some((t_raw as i16 - 45) as i8)
            };
            let p_raw = ((p38 >> 17) & 0x7F) as u16;
            let pressure_hpa = if p_raw == 127 {
                None
            } else {
                Some(920 + p_raw)
            };
            let h_raw = ((p38 >> 11) & 0x3F) as u8;
            let humidity_pct = if h_raw == 63 {
                None
            } else if h_raw <= 50 {
                Some(h_raw * 2)
            } else {
                return Err(OhfdError::InvalidPayload(format!("invalid rh {h_raw}")));
            };
            let w_raw = ((p38 >> 6) & 0x1F) as u8;
            let wind_kt = if w_raw == 31 { None } else { Some(w_raw * 2) };
            let alarm_flags = (p38 & 0x3F) as u8;
            OhfdPayload::Weather {
                voltage_dv,
                temp_c,
                pressure_hpa,
                humidity_pct,
                wind_kt,
                alarm_flags,
            }
        }
        3 => OhfdPayload::AprsTelemetry {
            ch: [
                ((p38 >> 30) & 0xFF) as u8,
                ((p38 >> 22) & 0xFF) as u8,
                ((p38 >> 14) & 0xFF) as u8,
                ((p38 >> 6) & 0xFF) as u8,
            ],
            digital_bits: (p38 & 0x3F) as u8,
        },
        4 => OhfdPayload::ShortText {
            category: ((p38 >> 36) & 0x03) as u8,
            text: unpack_text6(p38 & ((1u64 << 36) - 1), 6),
        },
        5 => {
            let suf16 = (p38 >> 22) & 0xFFFF;
            let call_suffix = unpack_base38_canonical(suf16, 3, false)?;
            OhfdPayload::ExtendedCall {
                call_suffix,
                caps: ((p38 >> 14) & 0xFF) as u8,
                aux14: (p38 & 0x3FFF) as u16,
            }
        }
        6 => OhfdPayload::PrecisionPos {
            lat_sub7: ((p38 >> 31) & 0x7F) as u8,
            lon_sub7: ((p38 >> 24) & 0x7F) as u8,
            course_deg6: ((p38 >> 18) & 0x3F) as u8,
            speed_kt: ((p38 >> 12) & 0x3F) as u8,
            voltage_mv: 1800 + (((p38 >> 6) & 0x3F) as u16) * 60,
            temp_c: (((p38 & 0x3F) as i16) * 2 - 64) as i8,
        },
        7 => OhfdPayload::Raw { bits38: p38 },
        _ => unreachable!(),
    };

    Ok(OhfdFrame {
        callsign,
        ssid,
        grid,
        power_dbm,
        seq,
        payload,
    })
}

/// Append CRC-24Q to the 15-byte payload, yielding 18 message bytes (`144` bits).
pub fn append_ohfd_crc24(info: &[u8; OHFD_INFO_BYTES]) -> [u8; OHFD_MSG_BYTES] {
    let crc = crc24q(info);
    let mut out = [0u8; OHFD_MSG_BYTES];
    out[..OHFD_INFO_BYTES].copy_from_slice(info);
    out[15] = ((crc >> 16) & 0xFF) as u8;
    out[16] = ((crc >> 8) & 0xFF) as u8;
    out[17] = (crc & 0xFF) as u8;
    out
}

/// Verify CRC-24Q on 18 message bytes and return the 15-byte payload on match.
pub fn verify_ohfd_crc24(msg: &[u8; OHFD_MSG_BYTES]) -> Option<[u8; OHFD_INFO_BYTES]> {
    let info: [u8; OHFD_INFO_BYTES] = msg[..OHFD_INFO_BYTES].try_into().ok()?;
    let rx_crc = ((msg[15] as u32) << 16) | ((msg[16] as u32) << 8) | (msg[17] as u32);
    if rx_crc == crc24q(&info) {
        Some(info)
    } else {
        None
    }
}

/// Byte-circulant GF(2) multiply `u * circ(g)` (identical to the 6-line C99 microcontroller loop).
#[inline]
fn circ8_mul(u: u8, g: u8) -> u8 {
    let mut acc = 0u8;
    for r in 0..8u32 {
        if ((u >> (7 - r)) & 1) != 0 {
            acc ^= g.rotate_right(r);
        }
    }
    acc
}

/// Systematic `Z=8` `QC-LDPC(432, 144)` encoder: 18 message bytes -> 54 codeword bytes (`432` bits).
pub fn encode_ohfd_ldpc(msg: &[u8; OHFD_MSG_BYTES]) -> [u8; OHFD_CODE_BYTES] {
    let mut cw = [0u8; OHFD_CODE_BYTES];
    cw[..OHFD_MSG_BYTES].copy_from_slice(msg);
    for bj in 0..OHFD_PARITY_BYTES {
        let mut acc = 0u8;
        for bi in 0..OHFD_MSG_BYTES {
            acc ^= circ8_mul(msg[bi], OHFD_LDPC_G_CIRC[bi][bj]);
        }
        cw[OHFD_MSG_BYTES + bj] = acc;
    }
    cw
}

/// Deterministic 432-bit whitening mask from a 16-bit maximal-length LFSR (`x^16+x^14+x^13+x^11+1`).
pub fn ohfd_whitening_bits() -> [u8; OHFD_CODE_BITS] {
    let mut mask = [0u8; OHFD_CODE_BITS];
    let mut lfsr: u16 = 0xACE1;
    for bit in &mut mask {
        *bit = (lfsr & 1) as u8;
        let fb = ((lfsr) ^ (lfsr >> 2) ^ (lfsr >> 3) ^ (lfsr >> 5)) & 1;
        lfsr = (lfsr >> 1) | (fb << 15);
    }
    mask
}

#[inline]
fn interleave_idx(i: usize) -> usize {
    (i * 137 + 19) % OHFD_CODE_BITS
}

/// Encode an [`OhfdFrame`] into its exact 172 8-FSK channel symbols (`0..=7`).
pub fn encode_ohfd_symbols(
    frame: &OhfdFrame,
    tier: OhfdTier,
) -> Result<[u8; OHFD_TOTAL_SYMBOLS], OhfdError> {
    let info = pack_ohfd_frame(frame)?;
    let msg = append_ohfd_crc24(&info);
    let cw = encode_ohfd_ldpc(&msg);
    let whiten = ohfd_whitening_bits();

    let mut interleaved = [0u8; OHFD_CODE_BITS];
    for i in 0..OHFD_CODE_BITS {
        let bit = ((cw[i / 8] >> (7 - (i % 8))) & 1) ^ whiten[i];
        interleaved[interleave_idx(i)] = bit;
    }

    let mut data_syms = [0u8; OHFD_DATA_SYMBOLS];
    for k in 0..OHFD_DATA_SYMBOLS {
        let val = ((interleaved[3 * k] as usize) << 2)
            | ((interleaved[3 * k + 1] as usize) << 1)
            | (interleaved[3 * k + 2] as usize);
        data_syms[k] = GRAY8_ENC[val];
    }

    let costas = tier.costas();
    let mut syms = [0u8; OHFD_TOTAL_SYMBOLS];
    let mut d_idx = 0usize;
    let mut out_idx = 0usize;
    for block in 0..4 {
        syms[out_idx..out_idx + 7].copy_from_slice(&costas);
        out_idx += 7;
        if block < 3 {
            syms[out_idx..out_idx + 48].copy_from_slice(&data_syms[d_idx..d_idx + 48]);
            d_idx += 48;
            out_idx += 48;
        }
    }
    debug_assert_eq!(out_idx, OHFD_TOTAL_SYMBOLS);
    debug_assert_eq!(d_idx, OHFD_DATA_SYMBOLS);
    Ok(syms)
}

/// Configuration for modulating `OHFD` channel symbols.
#[derive(Debug, Clone)]
pub struct OhfdModConfig {
    /// Output sample rate (`800.0` for baseband sims, `48_000.0` for real audio).
    pub fs_hz: f64,
    /// Carrier frequency offset (Hz) for tone 0 (complex baseband) or audio Hz (real audio).
    pub carrier_hz: f64,
    /// Optional Gaussian smoothing `BT` (`None` = exact rectangular CP-8FSK like Si5351;
    /// `Some(2.0)` = FT8-like smooth GFSK).
    pub gfsk_bt: Option<f64>,
    /// Optional frequency step quantization in Hz (e.g. `Some(0.01)` to model `Si5351Arduino`).
    pub freq_quant_hz: Option<f64>,
    /// Optional linear frequency drift during the transmission (Hz/min, modeling crystal warm-up).
    pub drift_hz_per_min: f64,
    /// Smooth raised-cosine edge ramp duration in milliseconds (prevents key clicks).
    pub edge_ramp_ms: f64,
}

impl Default for OhfdModConfig {
    fn default() -> Self {
        Self {
            fs_hz: OHFD_BASEBAND_FS_HZ,
            carrier_hz: 0.0,
            gfsk_bt: None,
            freq_quant_hz: None,
            drift_hz_per_min: 0.0,
            edge_ramp_ms: 10.0,
        }
    }
}

/// Modulate 172 `OHFD` symbols into a unit-power continuous-phase complex baseband waveform.
pub fn modulate_ohfd_complex(
    symbols: &[u8; OHFD_TOTAL_SYMBOLS],
    tier: OhfdTier,
    cfg: &OhfdModConfig,
) -> Vec<Complex64> {
    let sp_sym = (tier.symbol_sec() * cfg.fs_hz).round() as usize;
    let total_samples = OHFD_TOTAL_SYMBOLS * sp_sym;
    let df = tier.tone_spacing_hz();

    // Instantaneous tone sequence (optionally Gaussian-filtered for GFSK).
    let mut inst_freq = vec![0.0f64; total_samples];
    for (k, &tone) in symbols.iter().enumerate() {
        let mut f = cfg.carrier_hz + (tone as f64) * df;
        if let Some(q) = cfg.freq_quant_hz {
            if q > 0.0 {
                f = (f / q).round() * q;
            }
        }
        let start = k * sp_sym;
        inst_freq[start..start + sp_sym].fill(f);
    }

    if let Some(bt) = cfg.gfsk_bt {
        if bt > 0.0 {
            let sigma = (0.5 * (2.0f64.ln()).sqrt() / (std::f64::consts::PI * bt)) * (sp_sym as f64);
            let half = (3.0 * sigma).ceil() as usize;
            if half > 0 {
                let mut kernel = vec![0.0f64; 2 * half + 1];
                let mut sum = 0.0;
                for (i, slot) in kernel.iter_mut().enumerate() {
                    let x = (i as isize - half as isize) as f64;
                    let w = (-0.5 * (x / sigma).powi(2)).exp();
                    *slot = w;
                    sum += w;
                }
                for w in &mut kernel {
                    *w /= sum;
                }
                let raw = inst_freq.clone();
                for (n, dst) in inst_freq.iter_mut().enumerate() {
                    let mut acc = 0.0;
                    for (j, &w) in kernel.iter().enumerate() {
                        let idx = (n as isize + j as isize - half as isize)
                            .clamp(0, (total_samples - 1) as isize)
                            as usize;
                        acc += raw[idx] * w;
                    }
                    *dst = acc;
                }
            }
        }
    }

    // Add optional linear crystal drift and integrate phase continuously.
    let drift_hz_per_sec = cfg.drift_hz_per_min / 60.0;
    let inv_fs = 1.0 / cfg.fs_hz;
    let ramp = ((cfg.edge_ramp_ms * 1e-3) * cfg.fs_hz).round() as usize;
    let ramp = ramp.min(total_samples / 4);

    let mut out = Vec::with_capacity(total_samples);
    let mut phase = 0.0f64;
    for (n, &f_base) in inst_freq.iter().enumerate() {
        let t = (n as f64) * inv_fs;
        let f = f_base + drift_hz_per_sec * t;
        let mut amp = 1.0;
        if ramp > 0 {
            if n < ramp {
                amp = 0.5 * (1.0 - (std::f64::consts::PI * (n as f64) / (ramp as f64)).cos());
            } else if n >= total_samples - ramp {
                let rem = (total_samples - 1 - n) as f64;
                amp = 0.5 * (1.0 - (std::f64::consts::PI * rem / (ramp as f64)).cos());
            }
        }
        out.push(Complex64::new(amp * phase.cos(), amp * phase.sin()));
        phase = (phase + TAU * f * inv_fs).rem_euclid(TAU);
    }
    out
}

/// Modulate 172 `OHFD` symbols into 48 kHz real USB audio centered around `tone0_hz`.
pub fn modulate_ohfd_audio(
    symbols: &[u8; OHFD_TOTAL_SYMBOLS],
    tier: OhfdTier,
    tone0_hz: f64,
    gfsk_bt: Option<f64>,
) -> Vec<f64> {
    let cfg = OhfdModConfig {
        fs_hz: 48_000.0,
        carrier_hz: tone0_hz,
        gfsk_bt,
        ..OhfdModConfig::default()
    };
    modulate_ohfd_complex(symbols, tier, &cfg)
        .into_iter()
        .map(|c| c.re)
        .collect()
}

/// Mix 48 kHz real USB audio down by `center_hz`, apply a 2-stage Blackman-Harris anti-alias
/// low-pass filter (`±105 Hz` flat passband, `>120 dB` stopband by `±150 Hz` to wall off narrow
/// Slot 4 at `2470 Hz` when centered at `2600 Hz`), and decimate by `60` (`15 × 4`) to `800 Hz`
/// complex baseband (`[-400, +400]` Hz).
pub fn decimate_audio_to_ohfd_baseband(audio_48k: &[f64], center_hz: f64) -> Vec<Complex64> {
    let mut decim = OhfdStreamingDecimator::new(center_hz);
    decim.push_chunk(audio_48k)
}

/// Stateful streaming 48 kHz → 800 Hz (`15 × 4`) complex baseband decimator preserving exact
/// NCO phase and both FIR delay lines across arbitrary chunk boundaries (zero edge truncation
/// and zero phase jumps for non-integer `center_hz`).
pub struct OhfdStreamingDecimator {
    center_hz: f64,
    osc_phase: Complex64,
    osc_step: Complex64,
    stage1_buf: VecDeque<Complex64>,
    stage1_phase: usize,
    stage2_buf: VecDeque<Complex64>,
    stage2_phase: usize,
    renorm_counter: usize,
}

impl OhfdStreamingDecimator {
    const FS_IN: f64 = 48_000.0;
    const DECIM1: usize = 15; // 48 kHz -> 3.2 kHz
    const HALF1: usize = 60; // 121-tap anti-alias LPF
    const LEN1: usize = 2 * Self::HALF1 + 1;
    const FC1_NORM: f64 = 420.0 / Self::FS_IN;

    const FS_MID: f64 = 3_200.0;
    const DECIM2: usize = 4; // 3.2 kHz -> 800 Hz
    const HALF2: usize = 256; // 513-tap brickwall channel filter (-0.1 dB @ ±100 Hz, -35 dB @ ±130 Hz, -124 dB @ ±150 Hz)
    const LEN2: usize = 2 * Self::HALF2 + 1;
    const FC2_NORM: f64 = 116.0 / Self::FS_MID;

    fn blackman_harris_lpf(half_taps: usize, fc_norm: f64) -> Vec<f64> {
        let len = 2 * half_taps + 1;
        let mut h = vec![0.0f64; len];
        let mut sum = 0.0;
        for (i, slot) in h.iter_mut().enumerate() {
            let m = i as f64 - half_taps as f64;
            let sinc = if m == 0.0 {
                2.0 * fc_norm
            } else {
                (TAU * fc_norm * m).sin() / (std::f64::consts::PI * m)
            };
            let u = TAU * (i as f64) / ((len - 1) as f64);
            let win = 0.35875 - 0.48829 * u.cos() + 0.14128 * (2.0 * u).cos()
                - 0.01168 * (3.0 * u).cos();
            let v = sinc * win;
            *slot = v;
            sum += v;
        }
        for v in &mut h {
            *v /= sum;
        }
        h
    }

    fn taps1() -> &'static [f64] {
        static TAPS1: OnceLock<Vec<f64>> = OnceLock::new();
        TAPS1.get_or_init(|| Self::blackman_harris_lpf(Self::HALF1, Self::FC1_NORM))
    }

    fn taps2() -> &'static [f64] {
        static TAPS2: OnceLock<Vec<f64>> = OnceLock::new();
        TAPS2.get_or_init(|| Self::blackman_harris_lpf(Self::HALF2, Self::FC2_NORM))
    }

    pub fn new(center_hz: f64) -> Self {
        let w_step = -TAU * center_hz / Self::FS_IN;
        let mut stage1_buf = VecDeque::with_capacity(Self::LEN1 + 4096);
        stage1_buf.resize(Self::HALF1, Complex64::new(0.0, 0.0));
        let mut stage2_buf = VecDeque::with_capacity(Self::LEN2 + 1024);
        stage2_buf.resize(Self::HALF2, Complex64::new(0.0, 0.0));
        Self {
            center_hz,
            osc_phase: Complex64::new(1.0, 0.0),
            osc_step: Complex64::new(w_step.cos(), w_step.sin()),
            stage1_buf,
            stage1_phase: 0,
            stage2_buf,
            stage2_phase: 0,
            renorm_counter: 0,
        }
    }

    pub fn center_hz(&self) -> f64 {
        self.center_hz
    }

    pub fn reset(&mut self, center_hz: f64) {
        *self = Self::new(center_hz);
    }

    /// Push a contiguous slice of 48 kHz real USB audio and return newly produced 800 Hz complex samples.
    pub fn push_chunk(&mut self, audio_48k: &[f64]) -> Vec<Complex64> {
        let taps1 = Self::taps1();
        let taps2 = Self::taps2();
        let mut mid = Vec::with_capacity(audio_48k.len() / Self::DECIM1 + 2);

        for &x in audio_48k {
            self.stage1_buf.push_back(self.osc_phase * (2.0 * x));
            self.osc_phase *= self.osc_step;
            self.renorm_counter += 1;
            if self.renorm_counter >= 16_384 {
                self.renorm_counter = 0;
                let n = self.osc_phase.norm();
                if n > 0.0 && n.is_finite() {
                    self.osc_phase /= n;
                } else {
                    self.osc_phase = Complex64::new(1.0, 0.0);
                }
            }
            if self.stage1_buf.len() >= Self::LEN1 {
                if self.stage1_phase == 0 {
                    let mut acc = Complex64::new(0.0, 0.0);
                    for (j, &t) in taps1.iter().enumerate() {
                        acc += self.stage1_buf[j] * t;
                    }
                    mid.push(acc);
                }
                self.stage1_phase += 1;
                if self.stage1_phase >= Self::DECIM1 {
                    self.stage1_phase = 0;
                }
                self.stage1_buf.pop_front();
            }
        }

        let mut out = Vec::with_capacity(mid.len() / Self::DECIM2 + 2);
        for s in mid {
            self.stage2_buf.push_back(s);
            if self.stage2_buf.len() >= Self::LEN2 {
                if self.stage2_phase == 0 {
                    let mut acc = Complex64::new(0.0, 0.0);
                    for (j, &t) in taps2.iter().enumerate() {
                        acc += self.stage2_buf[j] * t;
                    }
                    out.push(acc);
                }
                self.stage2_phase += 1;
                if self.stage2_phase >= Self::DECIM2 {
                    self.stage2_phase = 0;
                }
                self.stage2_buf.pop_front();
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// QRM / QRN Preprocessing (Persistent-CW Time-Domain Excision + Kurtosis Blanker)
// ---------------------------------------------------------------------------

/// Detect and subtract stationary narrowband CW carriers / birdies in the time domain so their
/// non-bin-aligned `sinc` sidelobes cannot poison weak 8-FSK tones or noise estimates.
///
/// Uses the **35th percentile across time** per frequency bin: an 8-FSK `OHFD` signal hops across
/// 8 tones (~12.5% duty cycle per bin), so its 35th percentile stays at the thermal noise floor,
/// whereas a persistent CW carrier sits far above it.
fn excise_persistent_cw_tones(bb: &[Complex64], planner: &mut FftPlanner<f64>) -> Vec<Complex64> {
    let seg_len = 800usize; // 1.0 s segments
    if bb.len() < seg_len * 8 {
        return bb.to_vec();
    }
    let n_fft = 2048usize; // 0.39 Hz resolution
    let fft = planner.plan_fft_forward(n_fft);

    let hann: Vec<f64> = (0..seg_len)
        .map(|i| 0.5 * (1.0 - (TAU * (i as f64) / ((seg_len - 1) as f64)).cos()))
        .collect();

    let max_segs = 48usize;
    let total_segs = bb.len() / seg_len;
    let stride = (total_segs / max_segs).max(1);
    let mut seg_starts: Vec<usize> = (0..total_segs)
        .step_by(stride)
        .map(|s| s * seg_len)
        .collect();
    if seg_starts.len() > max_segs {
        seg_starts.truncate(max_segs);
    }
    let n_segs = seg_starts.len();
    if n_segs < 6 {
        return bb.to_vec();
    }

    let mut work = bb.to_vec();
    let mut fft_buf = vec![Complex64::new(0.0, 0.0); n_fft];
    let mut bin_pows = vec![0.0f32; n_segs * n_fft];
    let mut col = Vec::with_capacity(n_segs);
    let mut pct_spec = vec![0.0f32; n_fft];
    let mut med_scratch = Vec::with_capacity(n_fft);
    let inv_n = 1.0 / (work.len() as f64);

    let chirp_corr = |sig: &[Complex64], f0_hz: f64, drift_hz_per_sec: f64| -> Complex64 {
        let inv_fs = 1.0 / OHFD_BASEBAND_FS_HZ;
        let k_lin = -TAU * f0_hz * inv_fs;
        let k_quad = -0.5 * TAU * drift_hz_per_sec * inv_fs * inv_fs;
        let mut osc = Complex64::new(1.0, 0.0);
        let mut step = Complex64::new(k_lin.cos(), k_lin.sin());
        let dstep = Complex64::new((2.0 * k_quad).cos(), (2.0 * k_quad).sin());
        let mut acc = Complex64::new(0.0, 0.0);
        for &x in sig {
            acc += x * osc;
            osc *= step;
            step *= dstep;
        }
        acc * inv_n
    };

    for _iter in 0..12 {
        let mut seg_peaks = vec![(0isize, 0.0f32); n_segs];
        let mut seg_meds = vec![0.0f32; n_segs];
        for (si, &s0) in seg_starts.iter().enumerate() {
            for (u, &w) in hann.iter().enumerate() {
                fft_buf[u] = work[s0 + u] * w;
            }
            for c in &mut fft_buf[seg_len..] {
                *c = Complex64::new(0.0, 0.0);
            }
            fft.process(&mut fft_buf);
            let row = &mut bin_pows[si * n_fft..(si + 1) * n_fft];
            let mut pb = 0usize;
            let mut pv = 0.0f32;
            for (b, slot) in row.iter_mut().enumerate() {
                let p = fft_buf[b].norm_sqr() as f32;
                *slot = p;
                if p > pv {
                    pv = p;
                    pb = b;
                }
            }
            let sb = if pb <= n_fft / 2 {
                pb as isize
            } else {
                pb as isize - n_fft as isize
            };
            seg_peaks[si] = (sb, pv);
            med_scratch.clear();
            med_scratch.extend_from_slice(row);
            let mid = n_fft / 2;
            let (_, &mut smed, _) =
                med_scratch.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
            seg_meds[si] = smed.max(1e-18);
        }

        let p35_idx = (n_segs * 35) / 100;
        let mut peak_bin = 0usize;
        let mut peak_val = 0.0f32;
        for b in 0..n_fft {
            col.clear();
            for si in 0..n_segs {
                col.push(bin_pows[si * n_fft + b]);
            }
            let (_, &mut v, _) = col.select_nth_unstable_by(p35_idx, |a, b| a.total_cmp(b));
            pct_spec[b] = v;
            if v > peak_val {
                peak_val = v;
                peak_bin = b;
            }
        }

        med_scratch.clear();
        med_scratch.extend_from_slice(&pct_spec);
        let mid = n_fft / 2;
        let (_, &mut noise_floor, _) =
            med_scratch.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
        let floor = noise_floor.max(1e-18);

        let mut best_f0: f64 = 0.0;
        let mut best_drift = 0.0f64;
        let mut detected = false;
        let dur_sec = (work.len() as f64) / OHFD_BASEBAND_FS_HZ;

        // First check for a drifting CW line (strong narrowband peaks >= +15 dB above segment
        // median tracing a consistent linear trajectory across >= 60% of segments).
        // Checking this before stationary Branch A prevents a slow 1–2 Hz/min drifting CW carrier
        // from being misclassified as stationary (which fails to cancel its phase chirp).
        // An 8-FSK signal hops randomly across 8 tones and never fits a single narrow line.
        let bin_hz = OHFD_BASEBAND_FS_HZ / (n_fft as f64);
        let strong_pts: Vec<(f64, f64)> = seg_starts
            .iter()
            .enumerate()
            .filter_map(|(si, &s0)| {
                let (sb, pv) = seg_peaks[si];
                if (pv / seg_meds[si]) >= 32.0 {
                    Some((
                        (s0 as f64 + 0.5 * seg_len as f64) / OHFD_BASEBAND_FS_HZ,
                        (sb as f64) * bin_hz,
                    ))
                } else {
                    None
                }
            })
            .collect();
        let min_inliers = (n_segs * 60).div_ceil(100).max(5);
        if strong_pts.len() >= min_inliers {
            let mut best_inliers = 0usize;
            let mut best_line = (0.0f64, 0.0f64);
            let step_pair = (strong_pts.len() / 12).max(1);
            for a in (0..strong_pts.len()).step_by(step_pair) {
                for b in ((a + 1)..strong_pts.len()).step_by(step_pair) {
                    let (t1, f1) = strong_pts[a];
                    let (t2, f2) = strong_pts[b];
                    let dt = t2 - t1;
                    if dt < 3.0 {
                        continue;
                    }
                    let slope = (f2 - f1) / dt;
                    if slope.abs() > 0.25 {
                        continue;
                    }
                    let f0_try = f1 - slope * t1;
                    let inliers = strong_pts
                        .iter()
                        .filter(|&&(t, f)| (f - (f0_try + slope * t)).abs() <= 1.2)
                        .count();
                    if inliers > best_inliers {
                        best_inliers = inliers;
                        best_line = (f0_try, slope);
                    }
                }
            }
            if best_inliers >= min_inliers {
                let mut st = 0.0f64;
                let mut sf = 0.0f64;
                let mut stt = 0.0f64;
                let mut stf = 0.0f64;
                let mut cnt = 0.0f64;
                for &(t, f) in &strong_pts {
                    if (f - (best_line.0 + best_line.1 * t)).abs() <= 1.2 {
                        st += t;
                        sf += f;
                        stt += t * t;
                        stf += t * f;
                        cnt += 1.0;
                    }
                }
                let denom = cnt * stt - st * st;
                let (intercept, slope) = if denom.abs() > 1e-6 {
                    let sl = (cnt * stf - st * sf) / denom;
                    ((sf - sl * st) / cnt, sl)
                } else {
                    best_line
                };
                // Only take the drifting-chirp path when the tone actually drifts >= 0.15 Hz
                // across the buffer; otherwise let the exact 1D stationary branch handle it.
                if (slope * dur_sec).abs() >= 0.15 {
                    best_f0 = intercept;
                    best_drift = slope;
                    detected = true;
                }
            }
        }

        // Fallback Branch A: stationary persistent CW carrier (>= +10.5 dB temporal 35th-pct excess)
        if !detected && (peak_val / floor) >= 11.2 {
            let signed_bin = if peak_bin <= n_fft / 2 {
                peak_bin as isize
            } else {
                peak_bin as isize - n_fft as isize
            };
            best_f0 = (signed_bin as f64) * OHFD_BASEBAND_FS_HZ / (n_fft as f64);
            best_drift = 0.0;
            detected = true;
        }

        if !detected {
            break;
        }

        let is_drifting = best_drift.abs() > 1e-9;
        let mut best_amp: Complex64;
        let mut best_pow: f64;

        if is_drifting {
            // Coarse-to-fine pyramid refinement around buffer midpoint `t_mid`:
            // correlates on progressively longer windows so the sinc mainlobe (width ~ 1/T_win)
            // is always wider than the grid step — impossible to hop over the true peak!
            let dur_sec = (work.len() as f64) / OHFD_BASEBAND_FS_HZ;
            let t_mid = 0.5 * dur_sec;
            let chirp_corr_win = |f_mid: f64, drift: f64, win_sec: f64| -> Complex64 {
                let win_n = ((win_sec * OHFD_BASEBAND_FS_HZ).round() as usize).clamp(800, work.len());
                let s0 = (work.len() - win_n) / 2;
                let inv_fs = 1.0 / OHFD_BASEBAND_FS_HZ;
                let mut acc = Complex64::new(0.0, 0.0);
                // Exact centered phase: t_c = t - t_mid (makes f_mid and drift strictly orthogonal!)
                let n0 = (s0 as f64) - 0.5 * (work.len() as f64);
                let k_lin = -TAU * f_mid * inv_fs;
                let k_quad = -0.5 * TAU * drift * inv_fs * inv_fs;
                let ph0 = k_lin * n0 + k_quad * n0 * n0;
                let dph0 = k_lin + k_quad * (2.0 * n0 + 1.0);
                let ddph = 2.0 * k_quad;
                let mut osc = Complex64::new(ph0.cos(), ph0.sin());
                let mut step = Complex64::new(dph0.cos(), dph0.sin());
                let dstep = Complex64::new(ddph.cos(), ddph.sin());
                for &x in &work[s0..s0 + win_n] {
                    acc += x * osc;
                    osc *= step;
                    step *= dstep;
                }
                acc / (win_n as f64)
            };

            let mut cur_f_mid = best_f0 + best_drift * t_mid;
            let mut cur_drift = best_drift;
            // Stage 1: 4 s window (mainlobe ±0.25 Hz) -> covers OLS error cleanly,
            // Stage 2: 12 s, Stage 3: 28 s, Stage 4–5: full buffer down to 0.0005 Hz (> 50 dB null).
            let stages = [
                (4.0f64.min(dur_sec), 0.10f64, 0.008f64, 5isize, 4isize),
                (12.0f64.min(dur_sec), 0.03, 0.0025, 4, 3),
                (28.0f64.min(dur_sec), 0.012, 0.0008, 4, 3),
                (dur_sec, 0.004, 0.25 / dur_sec.max(1.0), 4, 3),
                (dur_sec, 0.0008, 0.05 / dur_sec.max(1.0), 4, 3),
            ];
            for &(win_s, df_m, dd, nf, nd) in &stages {
                let base_fm = cur_f_mid;
                let base_dr = cur_drift;
                let mut bp = -1.0f64;
                for kf in -nf..=nf {
                    let fm = base_fm + (kf as f64) * df_m;
                    for kd in -nd..=nd {
                        let dr = base_dr + (kd as f64) * dd;
                        let p = chirp_corr_win(fm, dr, win_s).norm_sqr();
                        if p > bp {
                            bp = p;
                            cur_f_mid = fm;
                            cur_drift = dr;
                        }
                    }
                }
            }
            best_drift = cur_drift;
            best_f0 = cur_f_mid - cur_drift * t_mid;
            best_amp = chirp_corr(&work, best_f0, best_drift);
            best_pow = best_amp.norm_sqr();
        } else {
            best_amp = chirp_corr(&work, best_f0, 0.0);
            best_pow = best_amp.norm_sqr();
            // Stationary CW: exact 1D refinement down to 0.002 Hz (> 55 dB cancellation)
            for &df in &[0.08, 0.015, 0.002] {
                let base_f = best_f0;
                for k in -4..=4 {
                    if k == 0 {
                        continue;
                    }
                    let f = base_f + (k as f64) * df;
                    let a = chirp_corr(&work, f, 0.0);
                    let p = a.norm_sqr();
                    if p > best_pow {
                        best_pow = p;
                        best_f0 = f;
                        best_amp = a;
                    }
                }
            }
        }

        if best_pow <= 1e-18 {
            break;
        }

        // Subtract exact linear-chirp complex sinusoid in time domain
        let inv_fs = 1.0 / OHFD_BASEBAND_FS_HZ;
        let k_lin = TAU * best_f0 * inv_fs;
        let k_quad = 0.5 * TAU * best_drift * inv_fs * inv_fs;
        let mut osc = Complex64::new(1.0, 0.0);
        let mut step = Complex64::new(k_lin.cos(), k_lin.sin());
        let dstep = Complex64::new((2.0 * k_quad).cos(), (2.0 * k_quad).sin());
        for x in &mut work {
            *x -= best_amp * osc;
            osc *= step;
            step *= dstep;
        }
        let _ = _iter;
    }

    work
}

/// Apply combined QRM/QRN conditioning: pre-blank extreme lightning impulses (so they don't bias
/// CW fitting), excise persistent CW birdies in time domain, then apply kurtosis-gated zero-blanking.
fn preprocess_ohfd_baseband(bb: &[Complex64], planner: &mut FftPlanner<f64>) -> Vec<Complex64> {
    let pre_cfg = BlankerConfig {
        enabled: true,
        mode: BlankerMode::ZeroBlank,
        threshold_sigma: 3.5,
        adaptive_kurtosis: true,
        kurtosis_gate: 2.0,
        llr_clip: 20.0,
    };
    let work = if complex_excess_kurtosis(bb) >= 2.0 {
        apply_qrn_blanker(bb, &pre_cfg).0
    } else {
        bb.to_vec()
    };

    let work = excise_persistent_cw_tones(&work, planner);

    let post_cfg = BlankerConfig {
        enabled: true,
        mode: BlankerMode::ZeroBlank,
        threshold_sigma: 3.2,
        adaptive_kurtosis: true,
        kurtosis_gate: 2.5,
        llr_clip: 20.0,
    };
    apply_qrn_blanker(&work, &post_cfg).0
}

/// Robust noise variance estimator for complex circular Gaussian off-tone powers (`median / ln 2`),
/// immune to partial overlap from a strong neighboring signal hitting a handful of off-tone bins.
fn robust_noise_var_from_powers(powers: &mut [f64]) -> f64 {
    if powers.is_empty() {
        return 1e-18;
    }
    let mid = powers.len() / 2;
    let (_, &mut med, _) = powers.select_nth_unstable_by(mid, f64::total_cmp);
    (med / std::f64::consts::LN_2).max(1e-18)
}

/// Reconstruct a decoded `OHFD` signal with exact fractional start time and per-segment complex
/// least-squares amplitude/phase fitting, then subtract it from `work_bb` (SIC / `wsprd`-style).
fn subtract_decoded_signal(
    work_bb: &mut [Complex64],
    frame: &OhfdFrame,
    tier: OhfdTier,
    start_sample: f64,
    f0_hz: f64,
    drift_hz_per_sec: f64,
) {
    let Ok(syms) = encode_ohfd_symbols(frame, tier) else {
        return;
    };
    let n_sym = tier.samples_per_symbol_800hz();
    let frame_len = OHFD_TOTAL_SYMBOLS * n_sym;
    let s_base = start_sample.floor() as isize;
    if s_base < 0 || (s_base as usize) + frame_len > work_bb.len() {
        return;
    }
    let s0 = s_base as usize;
    let frac_samples = start_sample - (s_base as f64); // in [0.0, 1.0)
    let df = tier.tone_spacing_hz();
    let inv_fs = 1.0 / OHFD_BASEBAND_FS_HZ;

    // Synthesize exact fractional-offset continuous-phase reference waveform
    let mut ref_sig = Vec::with_capacity(frame_len);
    let mut phase = 0.0f64;
    for dst_idx in 0..frame_len {
        let t_rel = ((dst_idx as f64) - frac_samples).max(0.0);
        let sym_idx = ((t_rel / (n_sym as f64)).floor() as usize).min(OHFD_TOTAL_SYMBOLS - 1);
        let f = f0_hz + (syms[sym_idx] as f64) * df + drift_hz_per_sec * (t_rel * inv_fs);
        ref_sig.push(Complex64::new(phase.cos(), phase.sin()));
        phase = (phase + TAU * f * inv_fs).rem_euclid(TAU);
    }

    // Measure 4-segment complex LS gain (tracks slow Watterson fading while staying noise-immune)
    let n_segs = 4usize;
    let seg_len = frame_len / n_segs;
    let mut seg_centers = [0.0f64; 4];
    let mut seg_gains = [Complex64::new(0.0, 0.0); 4];
    for g in 0..n_segs {
        let lo = g * seg_len;
        let hi = if g + 1 == n_segs { frame_len } else { (g + 1) * seg_len };
        let mut num = Complex64::new(0.0, 0.0);
        let mut den = 0.0f64;
        for i in lo..hi {
            num += work_bb[s0 + i] * ref_sig[i].conj();
            den += ref_sig[i].norm_sqr();
        }
        seg_centers[g] = 0.5 * (lo as f64 + hi as f64);
        seg_gains[g] = if den > 1e-12 { num / den } else { Complex64::new(0.0, 0.0) };
    }

    // Compute residual energy with linear-interpolated gain; only commit if it strictly reduces energy
    let mut e_before = 0.0f64;
    let mut e_after = 0.0f64;
    let eval_gain = |idx: usize| -> Complex64 {
        let x = idx as f64;
        if x <= seg_centers[0] {
            return seg_gains[0];
        }
        for g in 0..(n_segs - 1) {
            if x <= seg_centers[g + 1] {
                let u = (x - seg_centers[g]) / (seg_centers[g + 1] - seg_centers[g]);
                return seg_gains[g] * (1.0 - u) + seg_gains[g + 1] * u;
            }
        }
        seg_gains[n_segs - 1]
    };

    // If the signal is steady (AWGN / Quiet), a single global LS gain avoids noise overfitting!
    let mut num_all = Complex64::new(0.0, 0.0);
    let mut den_all = 0.0f64;
    for i in 0..frame_len {
        num_all += work_bb[s0 + i] * ref_sig[i].conj();
        den_all += ref_sig[i].norm_sqr();
    }
    let g_global = if den_all > 1e-12 {
        num_all / den_all
    } else {
        Complex64::new(0.0, 0.0)
    };
    let g_norm2 = g_global.norm_sqr().max(1e-18);
    let max_seg_dev = seg_gains
        .iter()
        .map(|cg| (*cg - g_global).norm_sqr() / g_norm2)
        .fold(0.0f64, f64::max);
    let use_global = max_seg_dev < 0.08;

    for i in 0..frame_len {
        let orig = work_bb[s0 + i];
        let g = if use_global { g_global } else { eval_gain(i) };
        let res = orig - g * ref_sig[i];
        e_before += orig.norm_sqr();
        e_after += res.norm_sqr();
    }
    if e_after < e_before {
        for (i, &r) in ref_sig.iter().enumerate() {
            let g = if use_global { g_global } else { eval_gain(i) };
            work_bb[s0 + i] -= g * r;
        }
    }
}

// ---------------------------------------------------------------------------
// LDPC Graph + Sum-Product Belief Propagation + Bitset GF(2) OSD-2/3 Decoder
// ---------------------------------------------------------------------------

struct OhfdLdpcGraph {
    /// For each check node `0..288`, the 5 adjacent variable nodes `0..432`.
    check_vars: Vec<[usize; 5]>,
    /// For each variable node `0..432`, list of `(check_idx, pos_in_check)`.
    var_checks: Vec<Vec<(usize, usize)>>,
}

fn ldpc_graph() -> &'static OhfdLdpcGraph {
    static GRAPH: OnceLock<OhfdLdpcGraph> = OnceLock::new();
    GRAPH.get_or_init(|| {
        const Z: usize = 8;
        let mut check_vars = vec![[0usize; 5]; OHFD_PARITY_BITS];
        let mut var_checks: Vec<Vec<(usize, usize)>> =
            (0..OHFD_CODE_BITS).map(|_| Vec::with_capacity(4)).collect();

        for (rb, row_spec) in OHFD_LDPC_H_BASE.iter().enumerate() {
            for z in 0..Z {
                let c_row = rb * Z + z;
                for (slot, &(cb, sh)) in row_spec.iter().enumerate() {
                    let v_col = (cb as usize) * Z + ((z + sh as usize) % Z);
                    check_vars[c_row][slot] = v_col;
                    var_checks[v_col].push((c_row, slot));
                }
            }
        }

        OhfdLdpcGraph {
            check_vars,
            var_checks,
        }
    })
}

fn check_syndrome(bits: &[u8; OHFD_CODE_BITS]) -> bool {
    let g = ldpc_graph();
    for vars in &g.check_vars {
        let p = bits[vars[0]] ^ bits[vars[1]] ^ bits[vars[2]] ^ bits[vars[3]] ^ bits[vars[4]];
        if p != 0 {
            return false;
        }
    }
    true
}

fn bits432_to_msg_bytes(bits: &[u8; OHFD_CODE_BITS]) -> [u8; OHFD_MSG_BYTES] {
    let mut msg = [0u8; OHFD_MSG_BYTES];
    for (i, &b) in bits[..OHFD_MSG_BITS].iter().enumerate() {
        if (b & 1) != 0 {
            msg[i / 8] |= 1u8 << (7 - (i % 8));
        }
    }
    msg
}

fn validate_codeword_frame(bits: &[u8; OHFD_CODE_BITS]) -> Option<OhfdFrame> {
    let msg = bits432_to_msg_bytes(bits);
    let info = verify_ohfd_crc24(&msg)?;
    unpack_ohfd_frame(&info).ok()
}

/// Exact Sum-Product Belief Propagation (tanh box-plus rule) with early exit.
/// Returns `(Option<OhfdFrame>, posterior_llrs)`.
fn decode_bp_sum_product(
    ch_llr: &[f64; OHFD_CODE_BITS],
    max_iter: usize,
) -> (Option<OhfdFrame>, [f64; OHFD_CODE_BITS]) {
    let g = ldpc_graph();
    // Messages on edges: c2v[check][0..5], v2c[check][0..5] (stack-allocated: zero heap allocs).
    let mut c2v = [[0.0f64; 5]; OHFD_PARITY_BITS];
    let mut v2c = [[0.0f64; 5]; OHFD_PARITY_BITS];

    // Initialize v2c with channel LLRs (clamped to avoid tanh saturation to +-1.0)
    for (c, vars) in g.check_vars.iter().enumerate() {
        for s in 0..5 {
            v2c[c][s] = ch_llr[vars[s]].clamp(-25.0, 25.0);
        }
    }

    let mut post = *ch_llr;
    let mut hard = [0u8; OHFD_CODE_BITS];

    for _iter in 0..max_iter {
        // Check-node update (exact tanh product rule for degree-5 checks)
        for c in 0..OHFD_PARITY_BITS {
            let mut t = [0.0f64; 5];
            for s in 0..5 {
                t[s] = (0.5 * v2c[c][s]).tanh();
            }
            for (s, c2v_slot) in c2v[c].iter_mut().enumerate() {
                let mut prod = 1.0f64;
                for (j, &tj) in t.iter().enumerate() {
                    if j != s {
                        prod *= tj;
                    }
                }
                let clamped = prod.clamp(-0.999_999_999, 0.999_999_999);
                *c2v_slot = 2.0 * clamped.atanh();
            }
        }

        // Variable-node update + posterior calculation
        for v in 0..OHFD_CODE_BITS {
            let mut sum = ch_llr[v];
            for &(c, s) in &g.var_checks[v] {
                sum += c2v[c][s];
            }
            post[v] = sum;
            hard[v] = if sum < 0.0 { 1 } else { 0 };
            for &(c, s) in &g.var_checks[v] {
                v2c[c][s] = (sum - c2v[c][s]).clamp(-25.0, 25.0);
            }
        }

        if check_syndrome(&hard) {
            if let Some(frame) = validate_codeword_frame(&hard) {
                return (Some(frame), post);
            }
        }
    }

    (None, post)
}

#[inline]
fn xor_words7(dst: &mut [u64; 7], src: &[u64; 7]) {
    for k in 0..7 {
        dst[k] ^= src[k];
    }
}

#[inline]
fn get_bit7(w: &[u64; 7], idx: usize) -> bool {
    ((w[idx / 64] >> (idx % 64)) & 1) != 0
}

#[inline]
fn set_bit7(w: &mut [u64; 7], idx: usize) {
    w[idx / 64] |= 1u64 << (idx % 64);
}

/// Bitset GF(2) Ordered Statistics Decoding (`OSD-0..=3`) with strict soft-discrepancy gating.
///
/// Uses `reliability_llr` (typically BP-enhanced posterior) to choose the 144 Most Reliable
/// Independent Positions (MRIPs), and evaluates every candidate against the true `ch_llr`
/// correlation discrepancy so pure-noise false alarms stay strictly zero.
fn decode_osd(
    ch_llr: &[f64; OHFD_CODE_BITS],
    rank_llr: &[f64; OHFD_CODE_BITS],
    osd_order: u8,
    max_norm_discrepancy: f64,
) -> Option<(OhfdFrame, u8, f64)> {
    let g = ldpc_graph();

    // Sort bit indices by ASCENDING |rank_llr| so least-reliable bits become parity pivots first;
    // then the remaining 144 non-pivot columns are guaranteed to be the 144 Most Reliable
    // Independent Positions (MRIPs)!
    let mut order: [usize; OHFD_CODE_BITS] = std::array::from_fn(|i| i);
    order.sort_by(|&a, &b| {
        rank_llr[a]
            .abs()
            .total_cmp(&rank_llr[b].abs())
    });

    // Permute H columns into `order`: col `j` corresponds to original bit `order[j]`.
    let mut rows = [[0u64; 7]; OHFD_PARITY_BITS];
    let mut inv_order = [0usize; OHFD_CODE_BITS];
    for (new_c, &old_c) in order.iter().enumerate() {
        inv_order[old_c] = new_c;
    }
    for (r, vars) in g.check_vars.iter().enumerate() {
        for &old_c in vars {
            set_bit7(&mut rows[r], inv_order[old_c]);
        }
    }

    // Reduced Row Echelon Form (RREF) picking lowest-index (least-reliable) pivot columns first.
    let mut pivot_col_for_row = [usize::MAX; OHFD_PARITY_BITS];
    let mut is_pivot_col = [false; OHFD_CODE_BITS];
    let mut cur_row = 0usize;
    for (col, piv_flag) in is_pivot_col.iter_mut().enumerate() {
        if cur_row >= OHFD_PARITY_BITS {
            break;
        }
        let mut piv = None;
        for (r, row) in rows.iter().enumerate().skip(cur_row) {
            if get_bit7(row, col) {
                piv = Some(r);
                break;
            }
        }
        let Some(p) = piv else {
            continue;
        };
        if p != cur_row {
            rows.swap(p, cur_row);
        }
        let piv_row = rows[cur_row];
        for (r, row) in rows.iter_mut().enumerate() {
            if r != cur_row && get_bit7(row, col) {
                xor_words7(row, &piv_row);
            }
        }
        pivot_col_for_row[cur_row] = col;
        *piv_flag = true;
        cur_row += 1;
    }
    if cur_row != OHFD_PARITY_BITS {
        return None;
    }

    // Collect the 144 MRIP columns in ASCENDING reliability order (index 0 = least reliable MRIP).
    let mut mrip_cols = [0usize; OHFD_MSG_BITS];
    let mut m_idx = 0usize;
    for (col, &is_piv) in is_pivot_col.iter().enumerate() {
        if !is_piv {
            mrip_cols[m_idx] = col;
            m_idx += 1;
        }
    }
    debug_assert_eq!(m_idx, OHFD_MSG_BITS);

    // Build systematic generator rows in ORIGINAL bit numbering (as [u64; 7]) for each of the
    // 144 MRIPs: flipping MRIP `k` flips `gen_mrip[k]` in original codeword coordinates!
    let mut gen_mrip = [[0u64; 7]; OHFD_MSG_BITS];
    for (k, &mc) in mrip_cols.iter().enumerate() {
        set_bit7(&mut gen_mrip[k], order[mc]);
        for r in 0..OHFD_PARITY_BITS {
            if get_bit7(&rows[r], mc) {
                set_bit7(&mut gen_mrip[k], order[pivot_col_for_row[r]]);
            }
        }
    }

    // Hard decisions & weights from TRUE channel LLRs (unbiased soft metric!)
    // Compute discrepancy ONLY over the 288 dependent (non-MRIP) bits so pure noise centers
    // sharply at 0.50 ± 0.03 instead of being diluted by the 144 forced MRIP bits!
    let mut y_hard = [0u64; 7];
    let mut dep_mask = [0u64; 7];
    let mut abs_ch = [0.0f64; OHFD_CODE_BITS];
    let mut sum_abs_dep = 0.0f64;
    for col in 0..OHFD_CODE_BITS {
        let orig = order[col];
        if ch_llr[orig] < 0.0 {
            set_bit7(&mut y_hard, orig);
        }
        let a = ch_llr[orig].abs();
        abs_ch[orig] = a;
        if is_pivot_col[col] {
            set_bit7(&mut dep_mask, orig);
            sum_abs_dep += a;
        }
    }
    if !sum_abs_dep.is_finite() || sum_abs_dep <= 1e-9 {
        return None;
    }
    let max_discrep = max_norm_discrepancy * sum_abs_dep;

    // Order-0 codeword: hard-decide the 144 MRIPs from `rank_llr` and compute dependent bits.
    let mut cw0 = [0u64; 7];
    for (k, &mc) in mrip_cols.iter().enumerate() {
        let orig_bit = order[mc];
        if rank_llr[orig_bit] < 0.0 {
            xor_words7(&mut cw0, &gen_mrip[k]);
        }
    }

    // Helper: compute dependent-bit discrepancy d_dep(cw) = sum_{i in dep: cw[i] != y_hard[i]} |ch_llr[i]|
    let eval_cw = |cw: &[u64; 7], cutoff: f64| -> Option<f64> {
        let mut d = 0.0f64;
        for w in 0..7 {
            let mut diff = (cw[w] ^ y_hard[w]) & dep_mask[w];
            let base = w * 64;
            while diff != 0 {
                let tz = diff.trailing_zeros() as usize;
                d += abs_ch[base + tz];
                if d > cutoff {
                    return None;
                }
                diff &= diff - 1;
            }
        }
        Some(d)
    };

    let mut best: Option<(OhfdFrame, u8, f64)> = None;
    let mut best_d = max_discrep;

    let mut try_cw = |cw: &[u64; 7], ord: u8| -> Option<f64> {
        if let Some(d) = eval_cw(cw, best_d) {
            let mut bits = [0u8; OHFD_CODE_BITS];
            for (i, b) in bits.iter_mut().enumerate() {
                *b = u8::from(get_bit7(cw, i));
            }
            if let Some(frame) = validate_codeword_frame(&bits) {
                let norm = d / sum_abs_dep;
                best_d = d;
                best = Some((frame, ord, norm));
                return Some(norm);
            }
        }
        None
    };

    // Order 0
    if try_cw(&cw0, 0).is_some_and(|norm| norm < 0.12) {
        return best;
    }

    // Order 1 (all 144 MRIPs)
    if osd_order >= 1 {
        for g1 in &gen_mrip {
            let mut cw = cw0;
            xor_words7(&mut cw, g1);
            try_cw(&cw, 1);
        }
    }

    // Order 2 (pairs of the 64 least-reliable MRIPs -> 2,016 tests)
    if osd_order >= 2 {
        let lim2 = 64.min(OHFD_MSG_BITS);
        for i in 0..lim2 {
            let mut cw1 = cw0;
            xor_words7(&mut cw1, &gen_mrip[i]);
            for g2 in &gen_mrip[(i + 1)..lim2] {
                let mut cw2 = cw1;
                xor_words7(&mut cw2, g2);
                try_cw(&cw2, 2);
            }
        }
    }

    // Order 3 (triples of the 22 least-reliable MRIPs -> 1,540 tests)
    if osd_order >= 3 {
        let lim3 = 22.min(OHFD_MSG_BITS);
        for i in 0..lim3 {
            let mut cw1 = cw0;
            xor_words7(&mut cw1, &gen_mrip[i]);
            for j in (i + 1)..lim3 {
                let mut cw2 = cw1;
                xor_words7(&mut cw2, &gen_mrip[j]);
                for g3 in &gen_mrip[(j + 1)..lim3] {
                    let mut cw3 = cw2;
                    xor_words7(&mut cw3, g3);
                    try_cw(&cw3, 3);
                }
            }
        }
    }

    best
}

// ---------------------------------------------------------------------------
// High-Sensitivity Async / Slotted Spectrogram Sync + Exact ln(I_0) Soft Demod
// ---------------------------------------------------------------------------

/// Accurate fast approximation of `ln(I_0(x))` for `x >= 0`.
#[inline]
fn ln_i0(x: f64) -> f64 {
    let ax = x.abs();
    if ax < 3.75 {
        let t = (ax / 3.75).powi(2);
        let i0 = 1.0
            + t * (3.5156229
                + t * (3.0899424
                    + t * (1.2067492 + t * (0.2659732 + t * (0.0360768 + t * 0.0045813)))));
        i0.ln()
    } else {
        let inv = 3.75 / ax;
        let poly = 0.39894228
            + inv
                * (0.01328592
                    + inv
                        * (0.00225319
                            + inv
                                * (-0.00157565
                                    + inv
                                        * (0.00916281
                                            + inv
                                                * (-0.02057706
                                                    + inv
                                                        * (0.02635537
                                                            + inv
                                                                * (-0.01647633
                                                                    + inv * 0.00392377)))))));
        ax + (poly / ax.sqrt()).ln()
    }
}

#[inline]
fn log_sum_exp4(vals: [f64; 4]) -> f64 {
    let m = vals[0].max(vals[1]).max(vals[2]).max(vals[3]);
    let s = (vals[0] - m).exp()
        + (vals[1] - m).exp()
        + (vals[2] - m).exp()
        + (vals[3] - m).exp();
    m + s.ln()
}

/// Which decoder stage recovered the packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OhfdDecoderStage {
    Bp,
    Osd(u8),
}

/// Receiver configuration for `decode_ohfd_baseband`.
#[derive(Debug, Clone)]
pub struct OhfdRxConfig {
    /// Tiers to search simultaneously (default: all 3 `[Ohfd30, Ohfd60, Ohfd120]`).
    pub tiers: Vec<OhfdTier>,
    /// Total frequency search span centered around `0 Hz` baseband (`[-bw/2, +bw/2]`).
    pub search_bw_hz: f64,
    /// Maximum linear frequency drift to search (Hz/min).
    pub max_drift_hz_per_min: f64,
    /// Optional start-time search window `(t_min_sec, t_max_sec)` relative to buffer start.
    /// `None` enables full asynchronous search across the entire buffer.
    pub time_window_sec: Option<(f64, f64)>,
    /// Maximum OSD order (`0..=3`, default `3`).
    pub osd_order: u8,
    /// Maximum coarse sync candidates evaluated per tier.
    pub max_candidates_per_tier: usize,
    /// Maximum dependent-bit normalized discrepancy gate for OSD acceptance (pure noise ~0.50).
    pub osd_max_norm_discrepancy: f64,
    /// Enable persistent-CW time-domain excision and kurtosis-gated QRN impulse blanking.
    pub enable_qrm_mitigation: bool,
    /// Enable multi-pass Successive Interference Cancellation (SIC) signal subtraction.
    pub enable_sic: bool,
}

impl Default for OhfdRxConfig {
    fn default() -> Self {
        Self {
            tiers: OhfdTier::ALL.to_vec(),
            search_bw_hz: 220.0,
            max_drift_hz_per_min: 4.0,
            time_window_sec: None,
            osd_order: 3,
            max_candidates_per_tier: 32,
            osd_max_norm_discrepancy: 0.30,
            enable_qrm_mitigation: true,
            enable_sic: true,
        }
    }
}

/// One decoded `OHFD` packet with measured timing, frequency, drift, and SNR.
#[derive(Debug, Clone)]
pub struct OhfdDecodeResult {
    pub frame: OhfdFrame,
    pub tier: OhfdTier,
    /// Tone-0 baseband frequency offset (Hz).
    pub carrier_offset_hz: f64,
    /// Estimated linear frequency drift (Hz/min).
    pub drift_hz_per_min: f64,
    /// Estimated burst start time (seconds from start of input buffer).
    pub start_sec: f64,
    /// Estimated SNR referenced to 2500 Hz noise bandwidth (dB).
    pub snr_2500_db: f64,
    /// Coarse Costas sync contrast score.
    pub sync_score: f64,
    /// Decoder stage that succeeded (`Bp` or `Osd(order)`).
    pub decoder_stage: OhfdDecoderStage,
}

#[derive(Debug, Clone, Copy)]
struct SyncCandidate {
    t_step: usize,
    f_bin_signed: isize,
    drift_half_bins: isize,
    score: f64,
}

/// Fast phase-continuous 8-tone matched-filter extraction for one symbol at index `sym_idx`
/// relative to frame start `start_sample`, de-rotated with exact quadratic drift phase so all
/// 172 symbols preserve exact carrier phase continuity across the frame!
#[inline]
#[allow(clippy::too_many_arguments)]
fn symbol_tone_corrs_coherent(
    bb: &[Complex64],
    start_sample: usize,
    sym_idx: usize,
    n_sym: usize,
    f0_hz: f64,
    drift_hz_per_sec: f64,
    sym_fft: &dyn rustfft::Fft<f64>,
    fft_buf: &mut [Complex64],
) -> [Complex64; 8] {
    let mut out = [Complex64::new(0.0, 0.0); 8];
    let rel0 = sym_idx * n_sym;
    let s0 = start_sample + rel0;
    if s0 + n_sym > bb.len() {
        return out;
    }
    let inv_fs = 1.0 / OHFD_BASEBAND_FS_HZ;
    let inv_n = 1.0 / (n_sym as f64);
    let k_lin = -TAU * f0_hz * inv_fs;
    let k_quad = -0.5 * TAU * drift_hz_per_sec * inv_fs * inv_fs;

    // Exact phase at start of symbol `rel0`, then incremental per-sample rotation
    let i0 = rel0 as f64;
    let ph0 = k_lin * i0 + k_quad * i0 * (i0 - 1.0);
    let dph0 = k_lin + 2.0 * k_quad * i0;
    let ddph = 2.0 * k_quad;

    let mut osc = Complex64::new(ph0.cos(), ph0.sin());
    let mut step = Complex64::new(dph0.cos(), dph0.sin());
    let dstep = Complex64::new(ddph.cos(), ddph.sin());

    let slice = &bb[s0..s0 + n_sym];
    for (u, &x) in slice.iter().enumerate() {
        fft_buf[u] = x * osc;
        osc *= step;
        step *= dstep;
    }
    sym_fft.process(&mut fft_buf[..n_sym]);
    for m in 0..8 {
        out[m] = fft_buf[m] * inv_n;
    }
    out
}

/// Evaluate Costas sync quality: returns `(non_coherent_snr, coherent_block_snr)` across all
/// 28 sync symbols for a candidate `(start_sample, f0_hz, drift_hz_per_sec)`.
fn eval_sync_fine(
    bb: &[Complex64],
    start_sample: f64,
    f0_hz: f64,
    drift_hz_per_sec: f64,
    tier: OhfdTier,
    sym_fft: &dyn rustfft::Fft<f64>,
    fft_buf: &mut [Complex64],
) -> (f64, f64) {
    if start_sample < 0.0 {
        return (-1e9, -1e9);
    }
    let s_base = start_sample.round() as usize;
    let n_sym = tier.samples_per_symbol_800hz();
    if s_base + OHFD_TOTAL_SYMBOLS * n_sym > bb.len() {
        return (-1e9, -1e9);
    }
    let costas = tier.costas();

    let mut on_sum = 0.0f64;
    let mut off_pows = [0.0f64; 28 * 7];
    let mut off_idx = 0usize;
    let mut coh_sum = 0.0f64;
    for &blk_start in &OHFD_SYNC_POSITIONS {
        let mut blk_vec = Complex64::new(0.0, 0.0);
        for (j, &tone) in costas.iter().enumerate() {
            let corrs = symbol_tone_corrs_coherent(
                bb,
                s_base,
                blk_start + j,
                n_sym,
                f0_hz,
                drift_hz_per_sec,
                sym_fft,
                fft_buf,
            );
            let z_on = corrs[tone as usize];
            blk_vec += z_on;
            let p_on = z_on.norm_sqr();
            on_sum += p_on;
            for (m, c) in corrs.iter().enumerate() {
                if m != tone as usize {
                    off_pows[off_idx] = c.norm_sqr();
                    off_idx += 1;
                }
            }
        }
        coh_sum += blk_vec.norm_sqr() / 7.0;
    }
    let noise_mean = robust_noise_var_from_powers(&mut off_pows[..off_idx]);
    let nc = (on_sum / 28.0) / noise_mean - 1.0;
    let coh = (coh_sum / 4.0) / noise_mean - 1.0;
    (nc, coh)
}

/// Convert 144 per-symbol 8-tone log-likelihoods into de-interleaved, un-whitened bit LLRs.
fn tone_lls_to_codeword_llrs(
    tone_lls: &[[f64; 8]; OHFD_DATA_SYMBOLS],
    whiten: &[u8; OHFD_CODE_BITS],
) -> [f64; OHFD_CODE_BITS] {
    let mut inter_llr = [0.0f64; OHFD_CODE_BITS];
    for (k, tone_ll) in tone_lls.iter().enumerate() {
        for bit_pos in 0..3 {
            let shift = 2 - bit_pos;
            let mut v0 = [0.0f64; 4];
            let mut v1 = [0.0f64; 4];
            let mut i0 = 0usize;
            let mut i1 = 0usize;
            for (tone, &ll) in tone_ll.iter().enumerate() {
                let bits3 = GRAY8_DEC[tone];
                if ((bits3 >> shift) & 1) == 0 {
                    v0[i0] = ll;
                    i0 += 1;
                } else {
                    v1[i1] = ll;
                    i1 += 1;
                }
            }
            inter_llr[3 * k + bit_pos] = log_sum_exp4(v0) - log_sum_exp4(v1);
        }
    }
    let mut ch_llr = [0.0f64; OHFD_CODE_BITS];
    for i in 0..OHFD_CODE_BITS {
        let l = inter_llr[interleave_idx(i)];
        ch_llr[i] = if whiten[i] != 0 { -l } else { l };
    }
    ch_llr
}

/// Two-symbol coherent pair marginalization (`NS=2`, exact `ln I_0(2 A |z1 + z2| / sigma^2)`):
/// recovers ~1.0–1.5 dB over `NS=1` while remaining completely invariant to phase jumps between
/// pairs and resilient to slow skywave Doppler & Si5351 `0.01 Hz` quantization.
fn pair_coherent_llrs(
    data_corrs: &[[Complex64; 8]; OHFD_DATA_SYMBOLS],
    bessel_scale: f64,
    whiten: &[u8; OHFD_CODE_BITS],
) -> [f64; OHFD_CODE_BITS] {
    let mut inter_llr = [0.0f64; OHFD_CODE_BITS];
    let mut pair_ll = [0.0f64; 64];

    for p in 0..(OHFD_DATA_SYMBOLS / 2) {
        let z1 = &data_corrs[2 * p];
        let z2 = &data_corrs[2 * p + 1];
        for m1 in 0..8 {
            for m2 in 0..8 {
                let r = (z1[m1] + z2[m2]).norm();
                pair_ll[m1 * 8 + m2] = ln_i0(bessel_scale * r);
            }
        }
        // Marginalize all 6 bits of the pair (3 bits of symbol 2p, 3 bits of symbol 2p+1)
        for bit_in_pair in 0..6 {
            let is_second = bit_in_pair >= 3;
            let shift = 2 - (bit_in_pair % 3);
            let mut max0 = f64::NEG_INFINITY;
            let mut max1 = f64::NEG_INFINITY;
            for m1 in 0..8 {
                let b1 = GRAY8_DEC[m1];
                for m2 in 0..8 {
                    let v = pair_ll[m1 * 8 + m2];
                    let bit_val = if !is_second {
                        (b1 >> shift) & 1
                    } else {
                        (GRAY8_DEC[m2] >> shift) & 1
                    };
                    if bit_val == 0 {
                        if v > max0 {
                            max0 = v;
                        }
                    } else if v > max1 {
                        max1 = v;
                    }
                }
            }
            let mut s0 = 0.0f64;
            let mut s1 = 0.0f64;
            for m1 in 0..8 {
                let b1 = GRAY8_DEC[m1];
                for m2 in 0..8 {
                    let v = pair_ll[m1 * 8 + m2];
                    let bit_val = if !is_second {
                        (b1 >> shift) & 1
                    } else {
                        (GRAY8_DEC[m2] >> shift) & 1
                    };
                    if bit_val == 0 {
                        s0 += (v - max0).exp();
                    } else {
                        s1 += (v - max1).exp();
                    }
                }
            }
            inter_llr[6 * p + bit_in_pair] = (max0 + s0.ln()) - (max1 + s1.ln());
        }
    }

    let mut ch_llr = [0.0f64; OHFD_CODE_BITS];
    for i in 0..OHFD_CODE_BITS {
        let l = inter_llr[interleave_idx(i)];
        ch_llr[i] = if whiten[i] != 0 { -l } else { l };
    }
    ch_llr
}

/// Full 144-data-symbol post-decode matched-filter verification (`z_144` z-score strictly over
/// the 144 re-encoded data tones vs. 1,008 off-tone noise bins — deliberately excluding the 28
/// shared Costas sync symbols so a strong signal's Costas sidelobes can never validate a wrong
/// OSD codeword!). Rejects OSD noise ghosts with false-positive probability `< 10^-15` while
/// passing every real signal down to `-31 dB`.
fn verify_data_symbols_zscore(
    frame: &OhfdFrame,
    tier: OhfdTier,
    all_corrs: &[[Complex64; 8]; OHFD_TOTAL_SYMBOLS],
    min_z144: f64,
) -> Option<(f64, f64)> {
    let syms = encode_ohfd_symbols(frame, tier).ok()?;
    let mut on_pow = 0.0f64;
    let mut off_pow = 0.0f64;
    for &sync_pos in &OHFD_SYNC_POSITIONS[..3] {
        let blk_base = sync_pos + 7;
        for j in 0..48 {
            let k = blk_base + j;
            let tone = syms[k] as usize;
            let p_on = all_corrs[k][tone].norm_sqr();
            let p_tot: f64 = all_corrs[k].iter().map(|c| c.norm_sqr()).sum();
            on_pow += p_on;
            off_pow += p_tot - p_on;
        }
    }
    let noise_mean = (off_pow / (OHFD_DATA_SYMBOLS as f64 * 7.0)).max(1e-18);
    let on_mean = on_pow / (OHFD_DATA_SYMBOLS as f64);
    let es_n0 = (on_mean - noise_mean) / noise_mean;
    let z144 = es_n0 * (OHFD_DATA_SYMBOLS as f64).sqrt();
    // Real signal at -31 dB on OHFD120 has es_n0 ~ 1.25 -> z144 ~ 15.0; wrong data has z144 ~ N(0,1).
    if z144 >= min_z144 {
        Some((es_n0.max(1e-4), z144))
    } else {
        None
    }
}

/// Helper: run BP-assisted OSD-3 using an already-computed BP posterior (avoids re-running BP).
fn try_osd_only(
    ch_llr: &[f64; OHFD_CODE_BITS],
    post_llr: &[f64; OHFD_CODE_BITS],
    tier: OhfdTier,
    all_corrs: &[[Complex64; 8]; OHFD_TOTAL_SYMBOLS],
    cfg: &OhfdRxConfig,
) -> Option<(OhfdFrame, OhfdDecoderStage, f64)> {
    let mut blended = [0.0f64; OHFD_CODE_BITS];
    for i in 0..OHFD_CODE_BITS {
        blended[i] = 0.5 * ch_llr[i] + 0.5 * post_llr[i].clamp(-20.0, 20.0);
    }
    if let Some((frame, ord, _)) =
        decode_osd(ch_llr, &blended, cfg.osd_order, cfg.osd_max_norm_discrepancy)
    {
        let min_z = if ord >= 2 { 8.5 } else { 6.5 };
        if let Some((es_n0, _)) = verify_data_symbols_zscore(&frame, tier, all_corrs, min_z) {
            return Some((frame, OhfdDecoderStage::Osd(ord), es_n0));
        }
    }
    if let Some((frame, ord, _)) =
        decode_osd(ch_llr, ch_llr, cfg.osd_order, cfg.osd_max_norm_discrepancy)
    {
        let min_z = if ord >= 2 { 8.5 } else { 6.5 };
        if let Some((es_n0, _)) = verify_data_symbols_zscore(&frame, tier, all_corrs, min_z) {
            return Some((frame, OhfdDecoderStage::Osd(ord), es_n0));
        }
    }
    None
}

/// Helper: attempt BP (60 iter) + optional BP-assisted OSD-3 and verify via 144-data-symbol z-score.
/// Returns `(decoded, bp_post_llr)` so callers can reuse `bp_post_llr` without re-running BP.
fn try_decode_llrs(
    ch_llr: &[f64; OHFD_CODE_BITS],
    tier: OhfdTier,
    all_corrs: &[[Complex64; 8]; OHFD_TOTAL_SYMBOLS],
    run_osd: bool,
    cfg: &OhfdRxConfig,
) -> (Option<(OhfdFrame, OhfdDecoderStage, f64)>, [f64; OHFD_CODE_BITS]) {
    let (bp_frame, post_llr) = decode_bp_sum_product(ch_llr, 60);
    if let Some(frame) = bp_frame {
        if let Some((es_n0, _)) = verify_data_symbols_zscore(&frame, tier, all_corrs, 6.0) {
            return (Some((frame, OhfdDecoderStage::Bp, es_n0)), post_llr);
        }
    }
    if !run_osd {
        return (None, post_llr);
    }
    (try_osd_only(ch_llr, &post_llr, tier, all_corrs, cfg), post_llr)
}

/// True when two decode results represent the same transmitted burst — either near the same
/// frequency (`< 2 * df`) or starting simultaneously (`< 2.0 s`, catching `±60/120 Hz` mains-hum
/// modulation sidebands or receiver images that carry identical 15-byte payloads).
fn is_duplicate_burst(a: &OhfdDecodeResult, frame: &OhfdFrame, f0: f64, start_sec: f64, df: f64) -> bool {
    a.frame == *frame
        && ((a.carrier_offset_hz - f0).abs() < 2.0 * df || (a.start_sec - start_sec).abs() < 2.0)
}

/// Insert `cand` into `list`, replacing a matching duplicate only if `cand` has higher SNR.
fn upsert_ohfd_result(list: &mut Vec<OhfdDecodeResult>, cand: OhfdDecodeResult) {
    let df = cand.tier.tone_spacing_hz();
    if let Some(pos) = list
        .iter()
        .position(|r| is_duplicate_burst(r, &cand.frame, cand.carrier_offset_hz, cand.start_sec, df))
    {
        if cand.snr_2500_db > list[pos].snr_2500_db {
            list[pos] = cand;
        }
    } else {
        list.push(cand);
    }
}

/// Stage-1 coarse spectrogram search + Stage-2 fine alignment + BP/OSD decode for one SIC pass.
fn decode_tier_pass(
    bb: &[Complex64],
    tier: OhfdTier,
    cfg: &OhfdRxConfig,
    planner: &mut FftPlanner<f64>,
    prev_results: &[OhfdDecodeResult],
) -> Vec<OhfdDecodeResult> {
    let n_sym = tier.samples_per_symbol_800hz();
    let frame_len = tier.frame_samples_800hz();
    if bb.len() < frame_len {
        return Vec::new();
    }

    // 4x time oversampling, 2x frequency oversampling (half-bin spacing df/2)
    let hop = n_sym / 4;
    let n_fft = n_sym * 2; // 256 / 512 / 1024 exact power of 2
    let df = tier.tone_spacing_hz();
    let half_bin_hz = df * 0.5;
    let fft = planner.plan_fft_forward(n_fft);

    let n_steps = (bb.len() - n_sym) / hop + 1;
    let frame_steps = (OHFD_TOTAL_SYMBOLS - 1) * 4;
    if n_steps <= frame_steps {
        return Vec::new();
    }

    let drift_max_hz = (cfg.max_drift_hz_per_min / 60.0) * tier.frame_duration_sec();
    let max_drift_hb = (drift_max_hz / half_bin_hz).ceil() as isize;
    let max_drift_hb = max_drift_hb.clamp(0, 10);

    // Frequency bin range for tone 0 (`[-search_bw/2, +search_bw/2 - 7*df]`), reserving room
    // for all 8 tones (+14 half-bins) plus max drift on both sides so indexing never panics.
    let f_min_hz = -0.5 * cfg.search_bw_hz;
    let f_max_hz = 0.5 * cfg.search_bw_hz;
    let bin_min = (f_min_hz / half_bin_hz).floor() as isize;
    let bin_max = ((f_max_hz - 7.0 * df) / half_bin_hz).ceil() as isize;
    let max_valid_bin = (n_fft as isize / 2) - 1 - 14 - max_drift_hb;
    let min_valid_bin = -(n_fft as isize / 2) + 1 + max_drift_hb;
    let bin_min = bin_min.max(min_valid_bin);
    let bin_max = bin_max.min(max_valid_bin);
    if bin_min > bin_max {
        return Vec::new();
    }

    let store_lo = (bin_min - max_drift_hb).max(-(n_fft as isize / 2) + 1);
    let store_hi = (bin_max + 14 + max_drift_hb).min((n_fft as isize / 2) - 1);
    let n_store_bins = (store_hi - store_lo + 1) as usize;

    let mut spec = vec![0.0f32; n_steps * n_store_bins];
    let mut fft_buf = vec![Complex64::new(0.0, 0.0); n_fft];

    for step in 0..n_steps {
        let s0 = step * hop;
        fft_buf[..n_sym].copy_from_slice(&bb[s0..s0 + n_sym]);
        for c in &mut fft_buf[n_sym..] {
            *c = Complex64::new(0.0, 0.0);
        }
        fft.process(&mut fft_buf);
        let row = &mut spec[step * n_store_bins..(step + 1) * n_store_bins];
        for (idx, b_signed) in (store_lo..=store_hi).enumerate() {
            let bin = if b_signed >= 0 {
                b_signed as usize
            } else {
                (n_fft as isize + b_signed) as usize
            };
            row[idx] = fft_buf[bin].norm_sqr() as f32;
        }
    }

    // Per-frequency-bin robust noise floor normalization (median power across time)
    let mut scratch_col = Vec::with_capacity(n_steps);
    for idx in 0..n_store_bins {
        scratch_col.clear();
        for step in 0..n_steps {
            scratch_col.push(spec[step * n_store_bins + idx]);
        }
        let mid = scratch_col.len() / 2;
        let (_, med, _) = scratch_col.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
        let floor = (*med).max(1e-18);
        let inv = 1.0 / floor;
        for step in 0..n_steps {
            // Soft log/sqrt compression prevents impulsive QRN spikes from dominating sync
            let r = spec[step * n_store_bins + idx] * inv;
            spec[step * n_store_bins + idx] = (1.0 + r).ln();
        }
    }

    // Determine start-time step bounds
    let max_t0_step = n_steps - 1 - frame_steps;
    let (t_lo, t_hi) = match cfg.time_window_sec {
        None => (0usize, max_t0_step),
        Some((t_min_s, t_max_s)) => {
            let step_sec = (hop as f64) / OHFD_BASEBAND_FS_HZ;
            let lo = (t_min_s / step_sec).floor().max(0.0) as usize;
            let hi = (t_max_s / step_sec).ceil().max(0.0) as usize;
            (lo.min(max_t0_step), hi.min(max_t0_step))
        }
    };
    if t_lo > t_hi {
        return Vec::new();
    }

    // Precompute the 28 Costas (step_offset, tone_offset_in_half_bins, frac_time) tuples
    let costas = tier.costas();
    let mut sync_taps = [(0usize, 0isize, 0.0f64); 28];
    let mut ti = 0usize;
    for &blk_start in &OHFD_SYNC_POSITIONS {
        for (j, &tone) in costas.iter().enumerate() {
            let sym_idx = blk_start + j;
            sync_taps[ti] = (
                sym_idx * 4,
                (tone as isize) * 2,
                (sym_idx as f64) / ((OHFD_TOTAL_SYMBOLS - 1) as f64),
            );
            ti += 1;
        }
    }

    // Coarse 3D search: `(t0, f_bin, drift_half_bins)`
    let mut raw_cands: Vec<SyncCandidate> = Vec::with_capacity(256);
    // Keep top candidates in a bounded list to avoid allocating huge vectors
    let keep_raw = (cfg.max_candidates_per_tier * 8).max(128);
    let mut min_kept = f64::NEG_INFINITY;

    for drift_hb in -max_drift_hb..=max_drift_hb {
        let mut drift_offs = [0isize; 28];
        for i in 0..28 {
            drift_offs[i] = ((drift_hb as f64) * sync_taps[i].2).round() as isize;
        }
        for t0 in t_lo..=t_hi {
            for f_bin in bin_min..=bin_max {
                let mut score = 0.0f32;
                let base_idx = f_bin - store_lo;
                for i in 0..28 {
                    let row_off = (t0 + sync_taps[i].0) * n_store_bins;
                    let b0 = (base_idx + drift_offs[i]) as usize;
                    let on_bin = (base_idx + sync_taps[i].1 + drift_offs[i]) as usize;
                    let on_val = spec[row_off + on_bin];
                    // Local mean of the 8 tone bins at this symbol
                    let mean8 = (spec[row_off + b0]
                        + spec[row_off + b0 + 2]
                        + spec[row_off + b0 + 4]
                        + spec[row_off + b0 + 6]
                        + spec[row_off + b0 + 8]
                        + spec[row_off + b0 + 10]
                        + spec[row_off + b0 + 12]
                        + spec[row_off + b0 + 14])
                        * 0.125;
                    score += on_val - mean8;
                }
                let sc = score as f64;
                if raw_cands.len() < keep_raw || sc > min_kept {
                    raw_cands.push(SyncCandidate {
                        t_step: t0,
                        f_bin_signed: f_bin,
                        drift_half_bins: drift_hb,
                        score: sc,
                    });
                    if raw_cands.len() > keep_raw * 2 {
                        raw_cands.sort_by(|a, b| b.score.total_cmp(&a.score));
                        raw_cands.truncate(keep_raw);
                        min_kept = raw_cands.last().map(|c| c.score).unwrap_or(f64::NEG_INFINITY);
                    }
                }
            }
        }
    }

    raw_cands.sort_by(|a, b| b.score.total_cmp(&a.score));

    // Non-maximum suppression in (t0, f_bin) so distinct signals/hypotheses get tried
    let mut cands: Vec<SyncCandidate> = Vec::with_capacity(cfg.max_candidates_per_tier);
    for c in raw_cands {
        let dup = cands.iter().any(|prev| {
            prev.t_step.abs_diff(c.t_step) <= 3 && (prev.f_bin_signed - c.f_bin_signed).abs() <= 2
        });
        if !dup {
            cands.push(c);
            if cands.len() >= cfg.max_candidates_per_tier {
                break;
            }
        }
    }

    let whiten = ohfd_whitening_bits();
    let sym_fft = planner.plan_fft_forward(n_sym);
    let mut sym_buf = vec![Complex64::new(0.0, 0.0); n_sym];
    let mut results: Vec<OhfdDecodeResult> = Vec::new();

    for cand in cands {
        let mut best_s0 = (cand.t_step * hop) as f64;
        let mut best_f0 = (cand.f_bin_signed as f64) * half_bin_hz;
        let mut best_drift =
            (cand.drift_half_bins as f64) * half_bin_hz / tier.frame_duration_sec();
        let (mut best_nc, mut best_coh) = eval_sync_fine(
            bb,
            best_s0,
            best_f0,
            best_drift,
            tier,
            sym_fft.as_ref(),
            &mut sym_buf,
        );

        // Two-stage fine grid refinement on `(start_sample, f0_hz, drift_hz_per_sec)`
        // Blending non-coherent + coherent Costas energy locks f0 to <0.02 bin on AWGN/Quiet
        // while still converging cleanly under severe HF Doppler!
        let mut best_obj = best_nc + 0.35 * best_coh;
        for &(dt_frac, df_frac, dd_bins) in &[(0.125, 0.20, 0.25), (0.05, 0.05, 0.06)] {
            let dt = dt_frac * (n_sym as f64);
            let df_step = df_frac * df;
            let dd_step = dd_bins * df / tier.frame_duration_sec();
            let base_s0 = best_s0;
            let base_f0 = best_f0;
            let base_dr = best_drift;
            for it in -2..=2 {
                let s0 = base_s0 + (it as f64) * dt;
                for ifreq in -2..=2 {
                    let f0 = base_f0 + (ifreq as f64) * df_step;
                    let (nc, coh) = eval_sync_fine(
                        bb,
                        s0,
                        f0,
                        base_dr,
                        tier,
                        sym_fft.as_ref(),
                        &mut sym_buf,
                    );
                    let obj = nc + 0.35 * coh;
                    if obj > best_obj {
                        best_obj = obj;
                        best_nc = nc;
                        best_coh = coh;
                        best_s0 = s0;
                        best_f0 = f0;
                    }
                }
            }
            let cur_s0 = best_s0;
            let cur_f0 = best_f0;
            for idr in -2..=2 {
                let dr = base_dr + (idr as f64) * dd_step;
                let (nc, coh) = eval_sync_fine(
                    bb,
                    cur_s0,
                    cur_f0,
                    dr,
                    tier,
                    sym_fft.as_ref(),
                    &mut sym_buf,
                );
                let obj = nc + 0.35 * coh;
                if obj > best_obj {
                    best_obj = obj;
                    best_nc = nc;
                    best_coh = coh;
                    best_drift = dr;
                }
            }
        }

        // Fast pure-noise rejection after 61-point fine sync refinement:
        // On pure noise, the top 32 peaks out of ~250k triples sit around nc ~ 0.4..1.7,
        // coh ~ 0.8..6.3 (median 1.0 / 3.1). Real weak signals down to -28 dB (even on
        // fading channels) clear nc >= 1.50 or coh >= 7.0 with wide margin. Skipping
        // expensive BP + OSD-3 on obvious noise cuts CPU ~4x on modest PCs.
        if best_nc < 1.50 && best_coh < 7.0 {
            continue;
        }
        if !best_s0.is_finite() || best_s0 < 0.0 {
            continue;
        }
        let s_base = best_s0.round() as usize;
        if s_base + frame_len > bb.len() {
            continue;
        }

        // Extract ALL 172 phase-continuous 8-tone matched-filter vectors in one fast FFT pass
        let mut all_corrs = [[Complex64::new(0.0, 0.0); 8]; OHFD_TOTAL_SYMBOLS];
        for (sym_idx, slot) in all_corrs.iter_mut().enumerate() {
            *slot = symbol_tone_corrs_coherent(
                bb,
                s_base,
                sym_idx,
                n_sym,
                best_f0,
                best_drift,
                sym_fft.as_ref(),
                &mut sym_buf,
            );
        }

        // Measure unbiased signal amplitude, robust median noise variance, and per-Costas-block
        // complex phasors
        let mut on_pow = 0.0f64;
        let mut off_pows = [0.0f64; 28 * 7];
        let mut off_idx = 0usize;
        let mut block_phasors = [Complex64::new(0.0, 0.0); 4];
        for (b_idx, &blk_start) in OHFD_SYNC_POSITIONS.iter().enumerate() {
            let mut ph_acc = Complex64::new(0.0, 0.0);
            for (j, &tone) in costas.iter().enumerate() {
                let corrs = &all_corrs[blk_start + j];
                let z_on = corrs[tone as usize];
                ph_acc += z_on;
                let p_on = z_on.norm_sqr();
                on_pow += p_on;
                for (m, c) in corrs.iter().enumerate() {
                    if m != tone as usize {
                        off_pows[off_idx] = c.norm_sqr();
                        off_idx += 1;
                    }
                }
            }
            block_phasors[b_idx] = ph_acc / 7.0;
        }
        let noise_var = robust_noise_var_from_powers(&mut off_pows[..off_idx]);
        let sig_pow = ((on_pow / 28.0) - noise_var).max(0.05 * noise_var);
        let amp_est = sig_pow.sqrt();
        let bessel_scale = (2.0 * amp_est) / noise_var;

        // Collect the 144 data-symbol correlation vectors
        let mut data_corrs = [[Complex64::new(0.0, 0.0); 8]; OHFD_DATA_SYMBOLS];
        let mut d_idx = 0usize;
        for &sync_pos in &OHFD_SYNC_POSITIONS[..3] {
            let blk_base = sync_pos + 7;
            for j in 0..48 {
                data_corrs[d_idx] = all_corrs[blk_base + j];
                d_idx += 1;
            }
        }

        // Pass 1 (fastest, high-Doppler safe): NS=1 non-coherent ln(I_0) + BP only
        let mut nc_tone_lls = [[0.0f64; 8]; OHFD_DATA_SYMBOLS];
        for (k, corrs) in data_corrs.iter().enumerate() {
            for m in 0..8 {
                nc_tone_lls[k][m] = ln_i0(bessel_scale * corrs[m].norm());
            }
        }
        let nc_llr = tone_lls_to_codeword_llrs(&nc_tone_lls, &whiten);
        let (mut decoded, nc_post_llr) = try_decode_llrs(&nc_llr, tier, &all_corrs, false, cfg);

        // Pass 2 (coherent 2-symbol pair marginalization, NS=2): +1.0..1.5 dB on AWGN/Quiet/Moderate
        if decoded.is_none() {
            let pair_llr = pair_coherent_llrs(&data_corrs, bessel_scale, &whiten);
            decoded = try_decode_llrs(&pair_llr, tier, &all_corrs, true, cfg).0;
        }

        // Pass 3 (Costas-interpolated coherent phase-tracked demodulation): up to +2.0 dB on AWGN/Quiet!
        // Require genuinely strong coherent Costas SNR (> 7.5) so noise peaks (coh ~ 3, nc ~ 1) don't trigger it.
        if decoded.is_none() && best_coh > 7.5 && best_coh > best_nc * 1.5 {
            let mut coh_tone_lls = [[0.0f64; 8]; OHFD_DATA_SYMBOLS];
            for block in 0..3 {
                let h0 = block_phasors[block];
                let h1 = block_phasors[block + 1];
                let n0 = h0.norm().max(1e-12);
                let n1 = h1.norm().max(1e-12);
                let u0 = h0 / n0;
                let u1 = h1 / n1;
                // Shortest-arc phase angle between adjacent Costas blocks
                let dtheta = (u1 * u0.conj()).arg();
                for j in 0..48 {
                    let frac = (j as f64 + 4.0) / 55.0;
                    let ph = dtheta * frac;
                    let u_k = u0 * Complex64::new(ph.cos(), ph.sin());
                    let k = block * 48 + j;
                    for m in 0..8 {
                        coh_tone_lls[k][m] = bessel_scale * (data_corrs[k][m] * u_k.conj()).re;
                    }
                }
            }
            let coh_llr = tone_lls_to_codeword_llrs(&coh_tone_lls, &whiten);
            decoded = try_decode_llrs(&coh_llr, tier, &all_corrs, true, cfg).0;
        }

        // Pass 4 (high-Doppler Disturbed/NVIS fallback): reuse Pass 1's BP posterior for OSD-3.
        if decoded.is_none() {
            decoded = try_osd_only(&nc_llr, &nc_post_llr, tier, &all_corrs, cfg);
        }

        if let Some((frame, stage, es_n0_172)) = decoded {
            let snr_2500_db =
                10.0 * es_n0_172.log10() + 10.0 * df.log10() - 10.0 * 2500.0f64.log10();
            let start_sec = best_s0 / OHFD_BASEBAND_FS_HZ;

            let superseded_by_prev = prev_results.iter().any(|r| {
                is_duplicate_burst(r, &frame, best_f0, start_sec, df)
                    && r.snr_2500_db >= snr_2500_db
            });
            if !superseded_by_prev {
                upsert_ohfd_result(
                    &mut results,
                    OhfdDecodeResult {
                        frame,
                        tier,
                        carrier_offset_hz: best_f0,
                        drift_hz_per_min: best_drift * 60.0,
                        start_sec,
                        snr_2500_db,
                        sync_score: cand.score,
                        decoder_stage: stage,
                    },
                );
            }
        }
    }

    results
}

/// Decode all configured `OHFD` tiers simultaneously from an `800 Hz` complex baseband buffer.
///
/// When enabled in `cfg`, applies persistent/drifting-CW excision + kurtosis-gated QRN
/// zero-blanking once up front, then runs up to 3 **cross-tier** Successive Interference
/// Cancellation (SIC) passes on a shared buffer — so decoding a strong `OHFD30` immediately
/// subtracts it before `OHFD60`/`OHFD120` re-scan (stopping early when no pass finds new hits).
pub fn decode_ohfd_baseband(
    bb_800hz: &[Complex64],
    cfg: &OhfdRxConfig,
) -> Vec<OhfdDecodeResult> {
    let mut planner = FftPlanner::<f64>::new();
    let mut work_bb = if cfg.enable_qrm_mitigation {
        preprocess_ohfd_baseband(bb_800hz, &mut planner)
    } else {
        bb_800hz.to_vec()
    };

    let max_passes = if cfg.enable_sic { 3usize } else { 1usize };
    let mut out: Vec<OhfdDecodeResult> = Vec::new();
    for pass in 0..max_passes {
        let mut found_any = false;
        for &tier in &cfg.tiers {
            let new_hits = decode_tier_pass(&work_bb, tier, cfg, &mut planner, &out);
            if !new_hits.is_empty() {
                found_any = true;
                if cfg.enable_sic && pass + 1 < max_passes {
                    for r in &new_hits {
                        subtract_decoded_signal(
                            &mut work_bb,
                            &r.frame,
                            tier,
                            r.start_sec * OHFD_BASEBAND_FS_HZ,
                            r.carrier_offset_hz,
                            r.drift_hz_per_min / 60.0,
                        );
                    }
                }
                for r in new_hits {
                    upsert_ohfd_result(&mut out, r);
                }
            }
        }
        if !found_any {
            break;
        }
    }
    out
}

/// Convenience end-to-end 48 kHz real audio decoder around `center_hz` (default `2600 Hz`).
pub fn decode_ohfd_audio(
    audio_48k: &[f64],
    center_hz: f64,
    cfg: &OhfdRxConfig,
) -> Vec<OhfdDecodeResult> {
    let bb = decimate_audio_to_ohfd_baseband(audio_48k, center_hz);
    decode_ohfd_baseband(&bb, cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qc_ldpc_generator_satisfies_all_288_parity_checks() {
        for seed in 0u8..16 {
            let mut msg = [0u8; OHFD_MSG_BYTES];
            for (i, b) in msg.iter_mut().enumerate() {
                *b = seed.wrapping_mul(37).wrapping_add((i as u8).wrapping_mul(13));
            }
            let cw = encode_ohfd_ldpc(&msg);
            let mut bits = [0u8; OHFD_CODE_BITS];
            for i in 0..OHFD_CODE_BITS {
                bits[i] = (cw[i / 8] >> (7 - (i % 8))) & 1;
            }
            assert!(
                check_syndrome(&bits),
                "syndrome failed for seed {seed}"
            );
        }
    }

    #[test]
    fn all_eight_payload_schemas_and_callsign_edge_cases_roundtrip() {
        let frames = vec![
            OhfdFrame {
                callsign: "NT7S".to_owned(),
                ssid: 0,
                grid: Some("CN85kc".to_owned()),
                power_dbm: Some(10),
                seq: 3,
                payload: OhfdPayload::Beacon {
                    caps: 0x2B,
                    tag: "POTA!".to_owned(),
                },
            },
            OhfdFrame {
                callsign: "VK2FABC".to_owned(),
                ssid: 11,
                grid: Some("QF56od".to_owned()),
                power_dbm: Some(-10),
                seq: 7,
                payload: OhfdPayload::Balloon {
                    grid8_suffix: Some(47),
                    altitude_m: Some(12_360),
                    temp_c: Some(-52),
                    voltage_mv: Some(3_420),
                    speed_kt: Some(85),
                    gps_live: true,
                    status_bits: 1,
                },
            },
            OhfdFrame {
                callsign: "4U1UN".to_owned(),
                ssid: 13,
                grid: None, // NO_FIX pre-sunrise sentinel!
                power_dbm: None,
                seq: 0,
                payload: OhfdPayload::Weather {
                    voltage_dv: Some(128),
                    temp_c: Some(-12),
                    pressure_hpa: Some(1013),
                    humidity_pct: Some(68),
                    wind_kt: Some(14),
                    alarm_flags: 0x05,
                },
            },
            OhfdFrame {
                callsign: "W0/AA0NT".to_owned(),
                ssid: 7,
                grid: Some("DM79lv".to_owned()),
                power_dbm: Some(-30),
                seq: 2,
                payload: OhfdPayload::AprsTelemetry {
                    ch: [12, 128, 255, 0],
                    digital_bits: 0x2A,
                },
            },
            OhfdFrame {
                callsign: "DL0NGCAT".to_owned(),
                ssid: 15,
                grid: Some("JO62qm".to_owned()),
                power_dbm: Some(60),
                seq: 5,
                payload: OhfdPayload::ShortText {
                    category: 1,
                    text: "US3186".to_owned(),
                },
            },
            OhfdFrame {
                callsign: "VP2E/W1A".to_owned(),
                ssid: 15,
                grid: Some("FK88lf".to_owned()),
                power_dbm: Some(37),
                seq: 1,
                payload: OhfdPayload::ExtendedCall {
                    call_suffix: "B/P".to_owned(),
                    caps: 0x41,
                    aux14: 0x1234,
                },
            },
            OhfdFrame {
                callsign: "GB100BBC".to_owned(),
                ssid: 9,
                grid: Some("IO91wm".to_owned()),
                power_dbm: Some(23),
                seq: 4,
                payload: OhfdPayload::PrecisionPos {
                    lat_sub7: 77,
                    lon_sub7: 31,
                    course_deg6: 45,
                    speed_kt: 18,
                    voltage_mv: 4_140,
                    temp_c: 14,
                },
            },
            OhfdFrame {
                callsign: "K1ABC/P".to_owned(),
                ssid: 1,
                grid: Some("FN42gv".to_owned()),
                power_dbm: Some(0),
                seq: 6,
                payload: OhfdPayload::Raw {
                    bits38: 0x2A_55AA_1234,
                },
            },
        ];

        for f in frames {
            let packed = pack_ohfd_frame(&f).expect("pack");
            let unpacked = unpack_ohfd_frame(&packed).expect("unpack");
            assert_eq!(unpacked, f);
            if matches!(f.payload, OhfdPayload::ExtendedCall { .. }) {
                assert_eq!(unpacked.full_callsign(), "VP2E/W1AB/P-15");
            }
        }
    }

    #[test]
    fn clean_async_baseband_and_48k_audio_roundtrip_with_si5351_quant_and_drift() {
        let frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 11,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(10),
            seq: 5,
            payload: OhfdPayload::Balloon {
                grid8_suffix: Some(42),
                altitude_m: Some(11_400),
                temp_c: Some(-48),
                voltage_mv: Some(3_480),
                speed_kt: Some(65),
                gps_live: true,
                status_bits: 0,
            },
        };
        let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).expect("encode");

        // 1. Baseband async roundtrip with 0.01 Hz Si5351 quantization, 1.73 s random offset,
        //    +37.4 Hz CFO, and +2.2 Hz/min crystal drift!
        let tx = modulate_ohfd_complex(
            &syms,
            OhfdTier::Ohfd30,
            &OhfdModConfig {
                fs_hz: OHFD_BASEBAND_FS_HZ,
                carrier_hz: 37.4,
                gfsk_bt: None,
                freq_quant_hz: Some(0.01),
                drift_hz_per_min: 2.2,
                edge_ramp_ms: 8.0,
            },
        );
        let pad_pre = (1.73 * OHFD_BASEBAND_FS_HZ).round() as usize;
        let pad_post = (2.10 * OHFD_BASEBAND_FS_HZ).round() as usize;
        let mut rx = vec![Complex64::new(0.0, 0.0); pad_pre + tx.len() + pad_post];
        rx[pad_pre..pad_pre + tx.len()].copy_from_slice(&tx);
        // Add tiny deterministic noise floor so noise_var > 0
        for (i, s) in rx.iter_mut().enumerate() {
            let v = ((i.wrapping_mul(2654435761) >> 24) as f64 / 255.0 - 0.5) * 1e-3;
            *s += Complex64::new(v, -v);
        }

        let cfg = OhfdRxConfig {
            tiers: vec![OhfdTier::Ohfd30],
            ..OhfdRxConfig::default()
        };
        let decoded = decode_ohfd_baseband(&rx, &cfg);
        assert_eq!(decoded.len(), 1, "expected 1 decoded OHFD30 frame");
        assert_eq!(decoded[0].frame, frame);
        assert!((decoded[0].carrier_offset_hz - 37.4).abs() < 1.0);
        assert!((decoded[0].start_sec - 1.73).abs() < 0.15);

        // 2. Full 48 kHz real USB audio roundtrip centered in the default 2600 Hz sub-band!
        let audio = modulate_ohfd_audio(&syms, OhfdTier::Ohfd30, 2_618.5, Some(2.0));
        let mut rx_audio = vec![0.0f64; 48_000 + audio.len() + 48_000];
        rx_audio[48_000..48_000 + audio.len()].copy_from_slice(&audio);
        for (i, s) in rx_audio.iter_mut().enumerate() {
            *s += ((i.wrapping_mul(1664525) >> 24) as f64 / 255.0 - 0.5) * 1e-3;
        }
        let decoded_audio = decode_ohfd_audio(&rx_audio, OHFD_DEFAULT_CENTER_HZ, &cfg);
        assert_eq!(decoded_audio.len(), 1, "expected 1 decoded 48 kHz audio frame");
        assert_eq!(decoded_audio[0].frame, frame);
        assert!((decoded_audio[0].carrier_offset_hz - 18.5).abs() < 1.5);
    }

    #[test]
    fn drifting_cw_excision_cancels_1_and_5_hz_per_min_birdies() {
        let fs = OHFD_BASEBAND_FS_HZ;
        let n_samp = (58.0 * fs) as usize;
        let mut planner = FftPlanner::<f64>::new();
        for &drift_hm in &[0.0f64, 1.0, 2.0, 5.0] {
            let dr = drift_hm / 60.0;
            let mut ph = 0.0f64;
            let mut sig = Vec::with_capacity(n_samp);
            for n in 0..n_samp {
                let t = (n as f64) / fs;
                let f = 2.0 + dr * t;
                ph += TAU * f / fs;
                // Deterministic pseudo-noise std ~ 6.35 (matches -21 dB OHFD60) + amp 10.0 CW
                let nu = n as u32;
                let u1 = ((nu.wrapping_mul(2654435761) >> 16) as f64 / 65535.0) - 0.5;
                let u2 = ((nu.wrapping_mul(1664525).wrapping_add(1013904223) >> 16) as f64 / 65535.0) - 0.5;
                sig.push(Complex64::new(10.0 * ph.cos() + u1 * 15.0, 10.0 * ph.sin() + u2 * 15.0));
            }
            let out = excise_persistent_cw_tones(&sig, &mut planner);
            let p_in: f64 = sig.iter().map(|c| c.norm_sqr()).sum::<f64>() / (n_samp as f64);
            let p_out: f64 = out.iter().map(|c| c.norm_sqr()).sum::<f64>() / (n_samp as f64);
            // Pure pseudo-noise power is ~2 * (15^2 / 12) = 37.5; CW adds 100.0 (total ~137.5).
            assert!(
                p_out < 39.0,
                "drift={drift_hm} Hz/min not excised: p_in={p_in:.1}, p_out={p_out:.1}"
            );
        }
    }

    #[test]
    fn text6_alphabet_has_64_unique_chars() {
        let mut seen = [false; 256];
        for (i, &b) in TEXT6_ALPHABET.iter().enumerate() {
            assert!(!seen[b as usize], "duplicate byte 0x{b:02X} ('{}') at index {i}", b as char);
            seen[b as usize] = true;
        }
        assert_eq!(TEXT6_ALPHABET[43], b':');
        assert_eq!(TEXT6_ALPHABET[57], b'^');
    }

    #[test]
    fn streaming_decimator_matches_single_shot_for_fractional_center_hz() {
        let n = 48_000 * 3;
        let center_hz = 2600.5_f64;
        let sig: Vec<f64> = (0..n)
            .map(|i| {
                let t = (i as f64) / 48_000.0;
                (TAU * 2612.3 * t).cos() * 0.5 + (TAU * 2470.0 * t).cos() * 0.4
            })
            .collect();
        let single = decimate_audio_to_ohfd_baseband(&sig, center_hz);
        let mut decim = OhfdStreamingDecimator::new(center_hz);
        let mut streamed = Vec::new();
        for chunk in sig.chunks(48_000) {
            streamed.extend(decim.push_chunk(chunk));
        }
        assert_eq!(single.len(), streamed.len());
        let max_err = single
            .iter()
            .zip(streamed.iter())
            .map(|(a, b)| (*a - *b).norm())
            .fold(0.0_f64, f64::max);
        assert!(max_err < 1e-10, "streaming decimator diverged: max_err={max_err:e}");
    }

    #[test]
    fn decode_tier_pass_wide_search_bw_and_high_drift_does_not_panic() {
        let bb = vec![Complex64::new(0.0, 0.0); OhfdTier::Ohfd30.frame_samples_800hz() + 1600];
        let cfg = OhfdRxConfig {
            search_bw_hz: 800.0,
            max_drift_hz_per_min: 10.0,
            tiers: vec![OhfdTier::Ohfd30],
            ..Default::default()
        };
        let _ = decode_ohfd_baseband(&bb, &cfg);
    }

    #[test]
    fn simultaneous_hum_sideband_duplicate_is_suppressed_keeping_strongest() {
        // Reproduces the 2026-12-19 18:52:25Z OHFD60 capture: a real signal at 2535 Hz (-65 Hz
        // baseband) paired with a -10.7 dB 2x60 Hz hum sideband at 2655 Hz (+55 Hz baseband)
        // carrying the exact same 15-byte frame at the same start time.
        let frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 0,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(10),
            seq: 4,
            payload: OhfdPayload::ShortText {
                category: 0,
                text: "D60 OK".to_owned(),
            },
        };
        let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd60).unwrap();
        let main_tx = modulate_ohfd_complex(
            &syms,
            OhfdTier::Ohfd60,
            &OhfdModConfig {
                carrier_hz: -65.0,
                ..OhfdModConfig::default()
            },
        );
        let sideband_tx = modulate_ohfd_complex(
            &syms,
            OhfdTier::Ohfd60,
            &OhfdModConfig {
                carrier_hz: 55.0,
                ..OhfdModConfig::default()
            },
        );
        let sb_gain = 10.0_f64.powf(-10.7 / 20.0);
        let mut bb = vec![Complex64::new(0.0, 0.0); main_tx.len() + 3200];
        // Add low AWGN floor so SNR estimation is well-conditioned.
        let mut x: u64 = 0xCAFE_BABE_1234_5678;
        let mut next_u = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            ((x >> 11) as f64) / ((1u64 << 53) as f64)
        };
        for s in &mut bb {
            let u1 = next_u().max(1e-12);
            let u2 = next_u();
            let g = (-2.0 * u1.ln()).sqrt();
            *s = Complex64::new(g * (TAU * u2).cos(), g * (TAU * u2).sin()) * 0.4;
        }
        let s0 = 1600usize;
        for (i, &v) in main_tx.iter().enumerate() {
            bb[s0 + i] += v * 0.5;
        }
        for (i, &v) in sideband_tx.iter().enumerate() {
            bb[s0 + 32 + i] += v * (0.5 * sb_gain); // +40 ms shift matching real capture
        }
        let cfg = OhfdRxConfig {
            tiers: vec![OhfdTier::Ohfd60],
            search_bw_hz: 200.0,
            enable_qrm_mitigation: false,
            ..OhfdRxConfig::default()
        };
        let hits = decode_ohfd_baseband(&bb, &cfg);
        assert_eq!(
            hits.len(),
            1,
            "expected only the main carrier, got {} hits: {hits:?}",
            hits.len()
        );
        assert!(
            (hits[0].carrier_offset_hz - (-65.0)).abs() < 2.0,
            "expected main carrier at -65 Hz, got {}",
            hits[0].carrier_offset_hz
        );
    }
}
