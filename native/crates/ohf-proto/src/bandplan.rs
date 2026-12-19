//! Country & regional amateur radio bandplan profiles (`schema_version = 1`).
//!
//! Shared across `ohf-l2` (regulatory & bandplan policy evaluation), `ohf-modemd`
//! (CLI/API authority), `ohf-app` (config, verified catalog sync, presets, coaching),
//! `ohf-gui`, and `ohf-tui`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const BANDPLAN_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_PROFILE_ID: &str = "us-fcc";

const BUILTIN_US_FCC: &str = include_str!("../../../../profiles/us-fcc.toml");
const BUILTIN_UK_RSGB: &str = include_str!("../../../../profiles/uk-rsgb.toml");
const BUILTIN_IARU_R1: &str = include_str!("../../../../profiles/iaru-r1.toml");
const BUILTIN_IARU_R2: &str = include_str!("../../../../profiles/iaru-r2.toml");
const BUILTIN_IARU_R3: &str = include_str!("../../../../profiles/iaru-r3.toml");
const BUILTIN_UNRESTRICTED: &str = include_str!("../../../../profiles/unrestricted.toml");

#[derive(Debug, Error)]
pub enum BandplanError {
    #[error("TOML parse error: {0}")]
    TomlParse(#[from] toml::de::Error),
    #[error("TOML serialize error: {0}")]
    TomlSerialize(#[from] toml::ser::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("validation error: {0}")]
    Validation(String),
    #[error("custom profile {0:?} already exists")]
    AlreadyExists(String),
}

/// Enforcement tier for a bandplan segment or channelized band.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnforcementTier {
    /// Statutory / licence requirement: always enforced as a hard TX guard in `ohf-l2`.
    Legal,
    /// Voluntary national/IARU bandplan: non-blocking coaching advisory by default;
    /// hard TX guard only when `enforce_bandplan` is enabled.
    Bandplan,
}

/// Authorized emission mode inside a segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmissionMode {
    Data,
    Voice,
    Image,
    Cw,
    Beacon,
}

/// Unattended / ACDS operating rule for a segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnattendedRule {
    None,
    NarrowInterrogation,
    Wide,
}

/// Operating mode associated with a calling preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallingMode {
    Wide,
    Narrow,
}

impl CallingMode {
    pub const fn is_narrow(self) -> bool {
        matches!(self, Self::Narrow)
    }
}

/// Tier from which a profile was loaded. Precedence on matching `id`:
/// `Custom > Verified > BuiltIn`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileSource {
    BuiltIn,
    Verified,
    Custom,
}

impl ProfileSource {
    pub const fn badge(self) -> &'static str {
        match self {
            Self::BuiltIn => "Built-in",
            Self::Verified => "Verified",
            Self::Custom => "Custom",
        }
    }
}

/// Kind of non-blocking bandplan advisory emitted in `LinkStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdvisoryKind {
    /// Current dial frequency sits in a narrowband (`<=500 Hz`) bandplan segment while wide mode is active.
    SuggestNarrow,
    /// Current dial frequency overlaps a bandplan keep-out (CW-only or IBP beacon).
    Keepout,
    /// Current dial frequency sits in a bandplan segment preferring a different emission mode or channel.
    ModeOrChannel,
}

/// Non-blocking bandplan guidance surfaced to GUI/TUI coaching and `LINK_STATUS`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BandplanAdvisory {
    pub kind: AdvisoryKind,
    #[serde(default)]
    pub band: String,
    #[serde(default)]
    pub max_bw_hz: u32,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileRules {
    /// Periodic station identification interval in seconds (US=600, UK=900, CA=1800).
    #[serde(default = "default_id_interval_sec")]
    pub id_interval_sec: u32,
    /// Default recommendation for raised-cosine audio CW ID.
    #[serde(default = "default_true")]
    pub cw_id_default: bool,
    /// Wide emission bandwidth used for edge containment checks (US=2800, IARU R1/R3=2700).
    #[serde(default = "default_wide_max_bw_hz")]
    pub wide_max_bw_hz: u32,
    /// Narrow emission bandwidth used for edge containment checks (500 Hz).
    #[serde(default = "default_narrow_max_bw_hz")]
    pub narrow_max_bw_hz: u32,
    /// Require live CAT dial frequency when `--unattended` is enabled.
    #[serde(default = "default_true")]
    pub unattended_requires_cat: bool,
    /// Optional VHF+ frequency threshold (Hz) above which unattended wide/beacon TX is permitted
    /// (e.g. `50_100_000` for US Part 97 VHF/UHF).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unattended_vhf_above_hz: Option<u64>,
    /// Optional regional mains power frequency hint (50 or 60 Hz).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mains_hz: Option<u16>,
}

impl Default for ProfileRules {
    fn default() -> Self {
        Self {
            id_interval_sec: default_id_interval_sec(),
            cw_id_default: true,
            wide_max_bw_hz: default_wide_max_bw_hz(),
            narrow_max_bw_hz: default_narrow_max_bw_hz(),
            unattended_requires_cat: true,
            unattended_vhf_above_hz: None,
            mains_hz: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelDef {
    pub name: String,
    pub lo_hz: u64,
    pub hi_hz: u64,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentDef {
    pub lo_hz: u64,
    pub hi_hz: u64,
    /// Maximum allowed bandwidth in Hz: `0` = CW-only / beacon keep-out, `500` = narrow only, `>=2700` = wide allowed.
    pub max_bw_hz: u32,
    #[serde(default)]
    pub modes: Vec<EmissionMode>,
    #[serde(default = "default_unattended_none")]
    pub unattended: UnattendedRule,
    /// True if automatically controlled beacons (`--unattended` beacon TX) are authorized in this segment.
    #[serde(default)]
    pub auto_beacon: bool,
    #[serde(default = "default_enforcement_bandplan")]
    pub enforcement: EnforcementTier,
    /// Optional separate enforcement tier specifically for mode mismatches (defaults to `enforcement`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_enforcement: Option<EnforcementTier>,
    #[serde(default)]
    pub note: String,
}

impl SegmentDef {
    pub fn effective_mode_enforcement(&self) -> EnforcementTier {
        self.mode_enforcement.unwrap_or(self.enforcement)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallingPreset {
    pub label: String,
    /// Suppressed-carrier USB-DATA dial frequency in Hz.
    pub dial_hz: u64,
    pub mode: CallingMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carrier_hz: Option<f64>,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BandDef {
    pub band: String,
    pub edges_hz: [u64; 2],
    #[serde(default)]
    pub secondary: bool,
    #[serde(default)]
    pub power_note: String,
    #[serde(default)]
    pub channels: Vec<ChannelDef>,
    #[serde(default = "default_enforcement_legal")]
    pub channel_enforcement: EnforcementTier,
    #[serde(default)]
    pub channel_note: String,
    #[serde(default)]
    pub segments: Vec<SegmentDef>,
    #[serde(default)]
    pub calling: Vec<CallingPreset>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BandplanProfile {
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub iaru_region: u8,
    #[serde(default)]
    pub countries: Vec<String>,
    #[serde(default)]
    pub callsign_prefixes: Vec<String>,
    #[serde(default)]
    pub authority: String,
    #[serde(default)]
    pub source_url: String,
    #[serde(default)]
    pub effective_date: String,
    #[serde(default)]
    pub revision: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub rules: ProfileRules,
    #[serde(default)]
    pub bands: Vec<BandDef>,
}

/// Resolved profile entry in a [`ProfileRegistry`].
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileEntry {
    pub profile: BandplanProfile,
    pub source: ProfileSource,
    pub path: Option<PathBuf>,
}

/// Verified catalog manifest (`profiles/manifest.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileManifest {
    pub schema_version: u32,
    #[serde(default)]
    pub updated_utc: String,
    pub profiles: Vec<ProfileManifestEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileManifestEntry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub iaru_region: u8,
    #[serde(default)]
    pub revision: String,
    #[serde(default)]
    pub effective_date: String,
    pub file: String,
    pub sha256: String,
    #[serde(default)]
    pub summary: String,
}

fn default_id_interval_sec() -> u32 {
    600
}
fn default_true() -> bool {
    true
}
fn default_wide_max_bw_hz() -> u32 {
    2800
}
fn default_narrow_max_bw_hz() -> u32 {
    500
}
fn default_unattended_none() -> UnattendedRule {
    UnattendedRule::None
}
fn default_enforcement_bandplan() -> EnforcementTier {
    EnforcementTier::Bandplan
}
fn default_enforcement_legal() -> EnforcementTier {
    EnforcementTier::Legal
}

/// Check that a profile ID is a safe lowercase slug (`[a-z0-9-]`, 2..=48 chars).
pub fn is_valid_profile_id(id: &str) -> bool {
    let len = id.len();
    if !(2..=48).contains(&len) {
        return false;
    }
    let bytes = id.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() || !bytes[len - 1].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// Check that a manifest profile filename is a single safe `<slug>.toml` segment.
pub fn is_safe_profile_filename(file: &str) -> bool {
    if file.contains('/') || file.contains('\\') || file.contains("..") {
        return false;
    }
    match file.strip_suffix(".toml") {
        Some(stem) => is_valid_profile_id(stem),
        None => false,
    }
}

/// Maximum raw TOML size accepted for a single bandplan profile (256 KiB).
pub const MAX_PROFILE_TOML_BYTES: usize = 256 * 1024;
const MAX_PROFILE_BANDS: usize = 64;
const MAX_BAND_SEGMENTS: usize = 256;
const MAX_BAND_CHANNELS: usize = 256;
const MAX_BAND_CALLING: usize = 64;

/// Validate a parsed [`BandplanProfile`] for schema, frequency, and preset sanity.
pub fn validate_profile(p: &BandplanProfile) -> Result<(), BandplanError> {
    if p.schema_version != BANDPLAN_SCHEMA_VERSION {
        return Err(BandplanError::Validation(format!(
            "unsupported schema_version {} (expected {})",
            p.schema_version, BANDPLAN_SCHEMA_VERSION
        )));
    }
    if !is_valid_profile_id(&p.id) {
        return Err(BandplanError::Validation(format!(
            "invalid profile id {:?} (use 2..=48 lowercase letters, digits, hyphens)",
            p.id
        )));
    }
    if p.name.trim().is_empty() {
        return Err(BandplanError::Validation("profile name must not be empty".into()));
    }
    if p.iaru_region > 3 {
        return Err(BandplanError::Validation(format!(
            "invalid iaru_region {} (expected 0..=3)",
            p.iaru_region
        )));
    }
    if !(60..=3600).contains(&p.rules.id_interval_sec) {
        return Err(BandplanError::Validation(format!(
            "id_interval_sec {} out of range (60..=3600)",
            p.rules.id_interval_sec
        )));
    }
    if !(2400..=3000).contains(&p.rules.wide_max_bw_hz) {
        return Err(BandplanError::Validation(format!(
            "wide_max_bw_hz {} out of range (2400..=3000)",
            p.rules.wide_max_bw_hz
        )));
    }
    if !(200..=1000).contains(&p.rules.narrow_max_bw_hz) {
        return Err(BandplanError::Validation(format!(
            "narrow_max_bw_hz {} out of range (200..=1000)",
            p.rules.narrow_max_bw_hz
        )));
    }
    if let Some(m) = p.rules.mains_hz {
        if m != 50 && m != 60 {
            return Err(BandplanError::Validation(format!(
                "mains_hz {} must be 50 or 60",
                m
            )));
        }
    }

    if p.bands.len() > MAX_PROFILE_BANDS {
        return Err(BandplanError::Validation(format!(
            "profile defines {} bands (max {})",
            p.bands.len(),
            MAX_PROFILE_BANDS
        )));
    }

    for band in &p.bands {
        if band.band.trim().is_empty() {
            return Err(BandplanError::Validation("band name must not be empty".into()));
        }
        if band.segments.len() > MAX_BAND_SEGMENTS {
            return Err(BandplanError::Validation(format!(
                "band {}: {} segments exceeds max {}",
                band.band,
                band.segments.len(),
                MAX_BAND_SEGMENTS
            )));
        }
        if band.channels.len() > MAX_BAND_CHANNELS {
            return Err(BandplanError::Validation(format!(
                "band {}: {} channels exceeds max {}",
                band.band,
                band.channels.len(),
                MAX_BAND_CHANNELS
            )));
        }
        if band.calling.len() > MAX_BAND_CALLING {
            return Err(BandplanError::Validation(format!(
                "band {}: {} calling presets exceeds max {}",
                band.band,
                band.calling.len(),
                MAX_BAND_CALLING
            )));
        }
        let [b_lo, b_hi] = band.edges_hz;
        if b_lo == 0 || b_lo >= b_hi {
            return Err(BandplanError::Validation(format!(
                "band {}: invalid edges [{}, {}]",
                band.band, b_lo, b_hi
            )));
        }
        for ch in &band.channels {
            if ch.lo_hz >= ch.hi_hz || ch.lo_hz < b_lo || ch.hi_hz > b_hi {
                return Err(BandplanError::Validation(format!(
                    "band {} channel {:?}: range [{}, {}] outside band edges [{}, {}]",
                    band.band, ch.name, ch.lo_hz, ch.hi_hz, b_lo, b_hi
                )));
            }
        }
        for seg in &band.segments {
            if seg.lo_hz >= seg.hi_hz || seg.lo_hz < b_lo || seg.hi_hz > b_hi {
                return Err(BandplanError::Validation(format!(
                    "band {}: segment [{}, {}] invalid or outside band edges [{}, {}]",
                    band.band, seg.lo_hz, seg.hi_hz, b_lo, b_hi
                )));
            }
        }
        for preset in &band.calling {
            if preset.label.trim().is_empty() {
                return Err(BandplanError::Validation(format!(
                    "band {}: calling preset label must not be empty",
                    band.band
                )));
            }
            let carrier = preset.carrier_hz.unwrap_or(1500.0);
            if !(300.0..=2700.0).contains(&carrier) {
                return Err(BandplanError::Validation(format!(
                    "band {} preset {:?}: carrier_hz {} out of range",
                    band.band, preset.label, carrier
                )));
            }
            let bw = if preset.mode.is_narrow() {
                p.rules.narrow_max_bw_hz as f64
            } else {
                p.rules.wide_max_bw_hz as f64
            };
            let rf_lo = preset.dial_hz as f64 + carrier - 0.5 * bw;
            let rf_hi = preset.dial_hz as f64 + carrier + 0.5 * bw;
            if rf_lo < (b_lo as f64 - 10.0) || rf_hi > (b_hi as f64 + 10.0) {
                return Err(BandplanError::Validation(format!(
                    "band {} preset {:?}: occupied RF [{:.0}, {:.0}] outside band edges [{}, {}]",
                    band.band, preset.label, rf_lo, rf_hi, b_lo, b_hi
                )));
            }
            if !band.channels.is_empty() && band.channel_enforcement == EnforcementTier::Legal {
                let in_ch = band
                    .channels
                    .iter()
                    .any(|c| rf_lo >= (c.lo_hz as f64 - 10.0) && rf_hi <= (c.hi_hz as f64 + 10.0));
                if !in_ch {
                    return Err(BandplanError::Validation(format!(
                        "band {} preset {:?}: occupied RF [{:.0}, {:.0}] falls outside all legal channels",
                        band.band, preset.label, rf_lo, rf_hi
                    )));
                }
            }
            for seg in &band.segments {
                let overlaps = rf_hi > seg.lo_hz as f64 && rf_lo < seg.hi_hz as f64;
                if !overlaps {
                    continue;
                }
                if seg.enforcement == EnforcementTier::Legal && seg.max_bw_hz == 0 {
                    return Err(BandplanError::Validation(format!(
                        "band {} preset {:?}: overlaps legal keep-out segment [{}, {}]",
                        band.band, preset.label, seg.lo_hz, seg.hi_hz
                    )));
                }
                if seg.effective_mode_enforcement() == EnforcementTier::Legal
                    && !seg.modes.is_empty()
                    && !seg.modes.contains(&EmissionMode::Data)
                {
                    return Err(BandplanError::Validation(format!(
                        "band {} preset {:?}: overlaps legal non-data segment [{}, {}]",
                        band.band, preset.label, seg.lo_hz, seg.hi_hz
                    )));
                }
                if seg.enforcement == EnforcementTier::Legal
                    && seg.max_bw_hz > 0
                    && bw > seg.max_bw_hz as f64 + 10.0
                {
                    return Err(BandplanError::Validation(format!(
                        "band {} preset {:?}: bandwidth {:.0} Hz exceeds legal segment max {} Hz",
                        band.band, preset.label, bw, seg.max_bw_hz
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Parse and strictly validate a TOML profile string.
pub fn parse_and_validate_toml(raw: &str) -> Result<BandplanProfile, BandplanError> {
    if raw.len() > MAX_PROFILE_TOML_BYTES {
        return Err(BandplanError::Validation(format!(
            "profile TOML is {} bytes (max {} bytes)",
            raw.len(),
            MAX_PROFILE_TOML_BYTES
        )));
    }
    let profile: BandplanProfile = toml::from_str(raw)?;
    validate_profile(&profile)?;
    Ok(profile)
}

/// Load and validate a profile from a TOML file on disk.
pub fn load_profile_file(path: &Path) -> Result<BandplanProfile, BandplanError> {
    let meta = fs::metadata(path)?;
    if meta.len() > MAX_PROFILE_TOML_BYTES as u64 {
        return Err(BandplanError::Validation(format!(
            "profile file {} is {} bytes (max {} bytes)",
            path.display(),
            meta.len(),
            MAX_PROFILE_TOML_BYTES
        )));
    }
    let raw = fs::read_to_string(path)?;
    parse_and_validate_toml(&raw)
}

impl BandplanProfile {
    /// Serialize this profile as pretty TOML.
    pub fn to_toml_pretty(&self) -> Result<String, BandplanError> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// Return all calling presets in band order.
    pub fn all_calling_presets(&self) -> Vec<(&BandDef, &CallingPreset)> {
        let mut out = Vec::new();
        for b in &self.bands {
            for c in &b.calling {
                out.push((b, c));
            }
        }
        out
    }

    /// Find the band containing `freq_hz`, if any.
    pub fn band_for_freq(&self, freq_hz: f64) -> Option<&BandDef> {
        if !freq_hz.is_finite() || freq_hz <= 0.0 {
            return None;
        }
        let f = freq_hz.round() as u64;
        self.bands
            .iter()
            .find(|b| f >= b.edges_hz[0] && f <= b.edges_hz[1])
    }

    /// Resolve a band or calling-preset name (e.g. `"80m"`, `"80m n"`, `"80m wide"`, `"60m ch3"`, `"30m"`)
    /// into `(dial_hz, mode)` using this profile's calling presets.
    pub fn resolve_calling_preset(&self, raw: &str) -> Option<(f64, CallingMode)> {
        let clean: String = raw
            .trim()
            .to_ascii_lowercase()
            .chars()
            .filter(|c| !c.is_ascii_whitespace() && *c != ',' && *c != '_' && *c != '-')
            .collect();
        if clean.is_empty() {
            return None;
        }
        // 1. Exact label match (ignoring whitespace/punctuation)
        for (_, preset) in self.all_calling_presets() {
            let lbl: String = preset
                .label
                .to_ascii_lowercase()
                .chars()
                .filter(|c| !c.is_ascii_whitespace() && *c != ',' && *c != '_' && *c != '-')
                .collect();
            if lbl == clean {
                return Some((preset.dial_hz as f64, preset.mode));
            }
        }
        // 2. Band + optional narrow/wide suffix (e.g. "80mn" / "80mnarrow" / "80mwide" / "80m")
        let (band_key, want_mode) = if let Some(b) = clean.strip_suffix("narrow") {
            (b, Some(CallingMode::Narrow))
        } else if let Some(b) = clean.strip_suffix("wide") {
            (b, Some(CallingMode::Wide))
        } else if clean.ends_with("mn") {
            (&clean[..clean.len() - 1], Some(CallingMode::Narrow))
        } else if clean.ends_with("mw") {
            (&clean[..clean.len() - 1], Some(CallingMode::Wide))
        } else {
            (clean.as_str(), None)
        };
        if let Some(band) = self
            .bands
            .iter()
            .find(|b| b.band.eq_ignore_ascii_case(band_key))
        {
            if let Some(m) = want_mode {
                if let Some(p) = band.calling.iter().find(|c| c.mode == m) {
                    return Some((p.dial_hz as f64, p.mode));
                }
            }
            if let Some(p) = band.calling.first() {
                return Some((p.dial_hz as f64, p.mode));
            }
        }
        None
    }

    /// Return the default dial frequency (Hz) for this profile (20m primary preset, or first preset).
    pub fn default_dial_hz(&self) -> f64 {
        if let Some((hz, _)) = self.resolve_calling_preset("20m") {
            return hz;
        }
        self.all_calling_presets()
            .first()
            .map(|(_, c)| c.dial_hz as f64)
            .unwrap_or(14_145_000.0)
    }

    /// Clone this profile as a new editable custom profile with a new `id` and `name`.
    pub fn clone_as_custom(&self, new_id: &str, new_name: &str) -> Result<Self, BandplanError> {
        let mut cloned = self.clone();
        cloned.id = new_id.trim().to_ascii_lowercase();
        cloned.name = new_name.trim().to_owned();
        if cloned.name.is_empty() {
            cloned.name = format!("{} (Custom)", self.name);
        }
        cloned.authority = format!("Custom profile based on {}", self.name);
        validate_profile(&cloned)?;
        Ok(cloned)
    }
}

/// All built-in profiles embedded in the binary (in display order).
pub fn builtin_profiles() -> Vec<BandplanProfile> {
    let raw_list = [
        BUILTIN_US_FCC,
        BUILTIN_UK_RSGB,
        BUILTIN_IARU_R1,
        BUILTIN_IARU_R2,
        BUILTIN_IARU_R3,
        BUILTIN_UNRESTRICTED,
    ];
    raw_list
        .iter()
        .map(|s| parse_and_validate_toml(s).expect("built-in profile TOML must be valid"))
        .collect()
}

/// Look up a built-in profile by ID.
pub fn builtin_profile(id: &str) -> Option<BandplanProfile> {
    let key = id.trim().to_ascii_lowercase();
    builtin_profiles().into_iter().find(|p| p.id == key)
}

/// Return the default built-in profile (`us-fcc`).
pub fn default_profile() -> BandplanProfile {
    builtin_profile(DEFAULT_PROFILE_ID).expect("us-fcc built-in profile must exist")
}

/// Three-tier profile registry (`Custom > Verified > BuiltIn`).
#[derive(Debug, Clone)]
pub struct ProfileRegistry {
    root_dir: Option<PathBuf>,
    entries: BTreeMap<String, ProfileEntry>,
    load_warnings: Vec<String>,
}

impl ProfileRegistry {
    /// Create a registry containing only built-in profiles.
    pub fn builtin_only() -> Self {
        let mut entries = BTreeMap::new();
        for p in builtin_profiles() {
            entries.insert(
                p.id.clone(),
                ProfileEntry {
                    profile: p,
                    source: ProfileSource::BuiltIn,
                    path: None,
                },
            );
        }
        Self {
            root_dir: None,
            entries,
            load_warnings: Vec::new(),
        }
    }

    /// Load built-in profiles, then overlay `<root_dir>/verified/*.toml`, then `<root_dir>/custom/*.toml`.
    pub fn load_from_dir(root_dir: &Path) -> Self {
        let mut reg = Self::builtin_only();
        reg.root_dir = Some(root_dir.to_path_buf());
        reg.reload();
        reg
    }

    pub fn root_dir(&self) -> Option<&Path> {
        self.root_dir.as_deref()
    }

    pub fn verified_dir(&self) -> Option<PathBuf> {
        self.root_dir.as_ref().map(|r| r.join("verified"))
    }

    pub fn custom_dir(&self) -> Option<PathBuf> {
        self.root_dir.as_ref().map(|r| r.join("custom"))
    }

    pub fn load_warnings(&self) -> &[String] {
        &self.load_warnings
    }

    /// Reload all three tiers from disk.
    pub fn reload(&mut self) {
        self.entries.clear();
        self.load_warnings.clear();
        for p in builtin_profiles() {
            self.entries.insert(
                p.id.clone(),
                ProfileEntry {
                    profile: p,
                    source: ProfileSource::BuiltIn,
                    path: None,
                },
            );
        }
        let Some(root) = self.root_dir.clone() else {
            return;
        };
        self.load_tier_dir(&root.join("verified"), ProfileSource::Verified);
        self.load_tier_dir(&root.join("custom"), ProfileSource::Custom);
    }

    fn load_tier_dir(&mut self, dir: &Path, source: ProfileSource) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("toml"))
            .collect();
        paths.sort();
        for path in paths {
            match load_profile_file(&path) {
                Ok(profile) => {
                    // A downloaded (Verified) copy must not shadow a *newer* built-in one: after an
                    // app upgrade the shipped rules win until a sync fetches a newer revision.
                    // Custom profiles are the operator's explicit choice and always win.
                    if source == ProfileSource::Verified {
                        if let Some(existing) = self.entries.get(&profile.id) {
                            if existing.source == ProfileSource::BuiltIn
                                && profile.revision < existing.profile.revision
                            {
                                self.load_warnings.push(format!(
                                    "Ignored verified profile {} (rev {}): built-in rev {} is newer",
                                    path.display(),
                                    profile.revision,
                                    existing.profile.revision
                                ));
                                continue;
                            }
                        }
                    }
                    self.entries.insert(
                        profile.id.clone(),
                        ProfileEntry {
                            profile,
                            source,
                            path: Some(path),
                        },
                    );
                }
                Err(e) => {
                    self.load_warnings.push(format!(
                        "Skipped invalid {} profile {}: {e}",
                        source.badge(),
                        path.display()
                    ));
                }
            }
        }
    }

    /// All resolved profiles in a stable display order (US, UK, IARU R1/R2/R3, others alphabetically, Unrestricted last).
    pub fn list(&self) -> Vec<&ProfileEntry> {
        let priority = |id: &str| -> u8 {
            match id {
                "us-fcc" => 0,
                "uk-rsgb" => 1,
                "iaru-r1" => 2,
                "iaru-r2" => 3,
                "iaru-r3" => 4,
                "unrestricted" => 250,
                _ => 50,
            }
        };
        let mut out: Vec<&ProfileEntry> = self.entries.values().collect();
        out.sort_by(|a, b| {
            priority(&a.profile.id)
                .cmp(&priority(&b.profile.id))
                .then_with(|| a.profile.id.cmp(&b.profile.id))
        });
        out
    }

    pub fn get(&self, id: &str) -> Option<&ProfileEntry> {
        let key = id.trim().to_ascii_lowercase();
        self.entries.get(&key)
    }

    /// Resolve a profile ID, falling back to `us-fcc` if unknown.
    pub fn resolve_or_default(&self, id: &str) -> &ProfileEntry {
        self.get(id)
            .or_else(|| self.get(DEFAULT_PROFILE_ID))
            .expect("default profile must always be present in registry")
    }

    /// Suggest a matching profile for a callsign by longest matching prefix (advisory only).
    pub fn suggest_for_callsign(&self, callsign: &str) -> Option<&ProfileEntry> {
        let base = callsign
            .trim()
            .to_ascii_uppercase()
            .split(['-', '/'])
            .next()
            .unwrap_or("")
            .to_owned();
        if base.is_empty() || base == "N0CALL" {
            return None;
        }
        let mut best: Option<(usize, &ProfileEntry)> = None;
        for entry in self.list() {
            for pfx in &entry.profile.callsign_prefixes {
                let p = pfx.trim().to_ascii_uppercase();
                if p.is_empty() {
                    continue;
                }
                if base.starts_with(&p) {
                    // ITU allocates 1-letter blocks (K/N/W, G/M, F, I) wholesale, so 2-letter
                    // prefixes simply outscore them via longest-prefix match.
                    let score = p.len();
                    if best.map(|(s, _)| score > s).unwrap_or(true) {
                        best = Some((score, entry));
                    }
                }
            }
        }
        best.map(|(_, e)| e)
    }

    /// Save a validated profile into `<root_dir>/custom/<id>.toml` and reload.
    pub fn save_custom(&mut self, profile: &BandplanProfile) -> Result<PathBuf, BandplanError> {
        validate_profile(profile)?;
        let dir = self.custom_dir().ok_or_else(|| {
            BandplanError::Validation("registry has no writable root directory".into())
        })?;
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.toml", profile.id));
        let tmp = dir.join(format!(".{}.toml.tmp", profile.id));
        let body = profile.to_toml_pretty()?;
        fs::write(&tmp, body)?;
        fs::rename(&tmp, &path)?;
        self.reload();
        Ok(path)
    }

    /// Validate and install a verified profile's raw TOML bytes into `<root_dir>/verified/<id>.toml`.
    pub fn save_verified_toml(
        &mut self,
        expected_id: &str,
        raw_toml: &str,
    ) -> Result<PathBuf, BandplanError> {
        let profile = parse_and_validate_toml(raw_toml)?;
        if profile.id != expected_id {
            return Err(BandplanError::Validation(format!(
                "profile id mismatch: manifest says {:?}, file declares {:?}",
                expected_id, profile.id
            )));
        }
        let dir = self.verified_dir().ok_or_else(|| {
            BandplanError::Validation("registry has no writable root directory".into())
        })?;
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.toml", profile.id));
        let tmp = dir.join(format!(".{}.toml.tmp", profile.id));
        fs::write(&tmp, raw_toml)?;
        fs::rename(&tmp, &path)?;
        self.reload();
        Ok(path)
    }

    /// Import an external `.toml` file into `<root_dir>/custom/` after strict validation.
    ///
    /// When `overwrite` is `false` and `<root_dir>/custom/<id>.toml` already exists, returns
    /// [`BandplanError::AlreadyExists`] without modifying disk.
    pub fn import_local_file(
        &mut self,
        src: &Path,
        overwrite: bool,
    ) -> Result<(BandplanProfile, PathBuf), BandplanError> {
        let raw = fs::read_to_string(src)?;
        let profile = parse_and_validate_toml(&raw)?;
        let dir = self.custom_dir().ok_or_else(|| {
            BandplanError::Validation("registry has no writable root directory".into())
        })?;
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.toml", profile.id));
        if path.exists() && !overwrite {
            return Err(BandplanError::AlreadyExists(profile.id));
        }
        let tmp = dir.join(format!(".{}.toml.tmp", profile.id));
        fs::write(&tmp, raw)?;
        fs::rename(&tmp, &path)?;
        self.reload();
        Ok((profile, path))
    }
}

/// Resolve a `--profile` CLI argument: either an existing file path or a profile ID from the registry.
pub fn resolve_profile_arg(arg: &str, root_dir: Option<&Path>) -> Result<BandplanProfile, BandplanError> {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return Ok(default_profile());
    }
    let as_path = Path::new(trimmed);
    if as_path.is_file() || trimmed.ends_with(".toml") || trimmed.contains('/') || trimmed.contains('\\') {
        return load_profile_file(as_path);
    }
    resolve_profile_id(trimmed, root_dir)
}

/// Resolve a profile **ID** (never a file path) through the three-tier registry.
///
/// Used for requests from API clients: anything that is not a valid profile slug is rejected
/// before touching the filesystem, so a client cannot make the daemon open arbitrary files.
pub fn resolve_profile_id(id: &str, root_dir: Option<&Path>) -> Result<BandplanProfile, BandplanError> {
    let trimmed = id.trim();
    if !is_valid_profile_id(trimmed) {
        return Err(BandplanError::Validation(format!(
            "invalid bandplan profile id {trimmed:?} (use 2..=48 lowercase letters, digits, hyphens)"
        )));
    }
    let reg = match root_dir {
        Some(dir) => ProfileRegistry::load_from_dir(dir),
        None => ProfileRegistry::builtin_only(),
    };
    reg.get(trimmed)
        .map(|e| e.profile.clone())
        .ok_or_else(|| {
            BandplanError::Validation(format!(
                "unknown bandplan profile {:?} (available: {})",
                trimmed,
                reg.list()
                    .iter()
                    .map(|e| e.profile.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn all_builtin_profiles_parse_and_validate() {
        let list = builtin_profiles();
        assert_eq!(list.len(), 6);
        for p in &list {
            validate_profile(p).unwrap_or_else(|e| panic!("profile {} failed: {e}", p.id));
            assert!(!p.bands.is_empty(), "profile {} has no bands", p.id);
        }
        assert_eq!(default_profile().id, "us-fcc");
    }

    #[test]
    fn repo_manifest_sha256_and_files_match_disk() {
        let repo_profiles = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../profiles");
        let manifest_path = repo_profiles.join("manifest.json");
        let raw_manifest = fs::read_to_string(&manifest_path)
            .unwrap_or_else(|e| panic!("failed reading {}: {e}", manifest_path.display()));
        let manifest: ProfileManifest =
            serde_json::from_str(&raw_manifest).expect("manifest.json must parse");
        assert_eq!(manifest.schema_version, BANDPLAN_SCHEMA_VERSION);
        assert!(manifest.profiles.len() >= 6);

        for entry in &manifest.profiles {
            assert!(
                is_safe_profile_filename(&entry.file),
                "unsafe manifest filename: {}",
                entry.file
            );
            let file_path = repo_profiles.join(&entry.file);
            let bytes = fs::read(&file_path)
                .unwrap_or_else(|e| panic!("missing profile {}: {e}", file_path.display()));
            let digest = format!("{:x}", Sha256::digest(&bytes));
            assert_eq!(
                digest, entry.sha256,
                "manifest.json sha256 mismatch for {} (actual {})",
                entry.file, digest
            );
            let raw_toml = std::str::from_utf8(&bytes).expect("profile UTF-8");
            let parsed = parse_and_validate_toml(raw_toml)
                .unwrap_or_else(|e| panic!("invalid profile {}: {e}", entry.file));
            assert_eq!(parsed.id, entry.id);
            assert_eq!(parsed.revision, entry.revision);
        }
    }

    /// Profile sync and the registry decide "already current" by `revision` alone, so a revision
    /// that has been published on `main` must never be reused for different bytes: stations
    /// holding the old copy would keep it forever. Append each revision once it reaches `main`.
    const PUBLISHED_PROFILE_REVISIONS: &[(&str, &str, &str)] = &[
        ("us-fcc", "2026-12-13", "49ab55cde279e0f3303a3fb5265810c4ff882d0facde30443416be852d707548"),
        ("us-fcc", "2026-12-14", "839abf06c130a54e2a23ee56ac13d0a8247006c8f105fce6d9d665f9f5a3e6f4"),
        ("us-fcc", "2026-12-15", "ae3928ac146f57ef1b5646bb35d65fb27b8bc104406a0be7f1f195d8c0ca3032"),
        ("us-fcc", "2026-12-19", "c73b083330c2e950f3b164151e38ac353b60c78dd40b22786cf9bb12234e696f"),
        ("us-fcc", "2026-12-19.2", "8349d86a68457fcf99229e9a0f18cc94115f4ce1f1ed4aeb2894478775952615"),
        ("uk-rsgb", "2026-12-13", "13c454a55f0af78db72fbae02e9d9098a4651c9bffb7bf5e8d87bf018bc3d0f0"),
        ("uk-rsgb", "2026-12-14", "c91e6c96747d539ffeffd1cd60f18e5a83655d0f65291d9f2f8eed45bfbb5b03"),
        ("uk-rsgb", "2026-12-15", "7cc30a2a2cbc812f07e7121d9203db5d83f5ce54b6746e2c2ba0344b08f3f807"),
        ("uk-rsgb", "2026-12-19", "624226cae6476848aee44d7924708c9a9189e70c94003a8adef036266b7aa827"),
        ("uk-rsgb", "2026-12-19.2", "9d91873e1d5facb28cb78deec5ea20c121dfea916674b4d22618f3eb5d69af2e"),
        ("iaru-r1", "2026-12-13", "2c0e9700b3c58432032bcec24429528918bec315ad77a3ceb0a8adc9dbb64cd5"),
        ("iaru-r1", "2026-12-15", "298d62855d0bc1a19c052d7599ba11a7acdec158c48bc27b90528df124717526"),
        ("iaru-r1", "2026-12-19", "fa9324e60b2ade640db56d5df6fbbd15e52ea822a73fa099dc8f39830cdad62b"),
        ("iaru-r1", "2026-12-19.2", "13a656aa9bb13d3039fe6aae7d43afc0ec4ba41fa241a549daffd0b255ca47ac"),
        ("iaru-r2", "2026-12-13", "d60c9eaaa78ea5e56ab906f43be9724c3fa76aab61b58e793925d88d8c0b0d5d"),
        ("iaru-r2", "2026-12-15", "29867cb3a794c196b7b1dc870bcd5415b6e5f6b56d6cdadafacde79aaac7ac8d"),
        ("iaru-r2", "2026-12-19", "00dd40009ea727d2abc2b2112aebc03895cb15cb205a6585d24817e8c963d882"),
        ("iaru-r2", "2026-12-19.2", "3cadbba2e9b706552dfcb8c7d4b4db91c0315ff64ff115a5ed6931a9a9dbc2c5"),
        ("iaru-r3", "2026-12-13", "12fe0b95b9e8c25ea2d3ff343e036f7adba44c23d6edf1e7e4ddfab079a0bfd2"),
        ("iaru-r3", "2026-12-15", "572cde9fb4597e1be1993a84a02f5f440c71169e01e6ce02a9945113d0326567"),
        ("iaru-r3", "2026-12-19", "bb5944bb923c823387f7ee9cd663424de911228e31b5fb05763613e4abad487d"),
        ("iaru-r3", "2026-12-19.2", "e014841d3a0a3a8f552d18c477f6109d7c03171b08705dca0bdea4ed2bf3edb9"),
        ("unrestricted", "2026-12-13", "bf4d949ea9b927a84dd3be63d3bc879cafe993f36359aa2b110d7dad61ef0b00"),
        ("unrestricted", "2026-12-15", "2916c2e833fcc238172e1a0b099d806c4146c1e882286d9ce3c4bf63bedda98f"),
        ("unrestricted", "2026-12-19", "3fd65eec6e28b90633fd8fc2811061d7592a724b5d044dd7ffd98b28e5104441"),
        ("unrestricted", "2026-12-19.2", "e42d84af41a6d1881423ea28275151a25bc6aeb73fe1fbed8e26594f9d4a7136"),
    ];

    #[test]
    fn changed_profiles_bump_their_published_revision() {
        let manifest_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../profiles/manifest.json");
        let manifest: ProfileManifest =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        for entry in &manifest.profiles {
            for (id, rev, sha) in PUBLISHED_PROFILE_REVISIONS {
                if entry.id == *id && entry.revision == *rev {
                    assert!(
                        entry.sha256.eq_ignore_ascii_case(sha),
                        "{} changed but still claims published revision {rev}: bump `revision` in the \
                         .toml and manifest.json so synced copies are replaced",
                        entry.file
                    );
                }
                if entry.id == *id {
                    assert!(entry.revision.as_str() >= *rev, "{} revision went backwards", entry.file);
                }
            }
        }
    }

    #[test]
    fn callsign_prefix_suggestions_pick_expected_profiles() {
        let reg = ProfileRegistry::builtin_only();
        assert_eq!(reg.suggest_for_callsign("M9IAN").unwrap().profile.id, "uk-rsgb");
        assert_eq!(reg.suggest_for_callsign("G4ABC").unwrap().profile.id, "uk-rsgb");
        assert_eq!(reg.suggest_for_callsign("GM4ABC").unwrap().profile.id, "uk-rsgb");
        assert_eq!(reg.suggest_for_callsign("GB2RS").unwrap().profile.id, "uk-rsgb");
        assert_eq!(reg.suggest_for_callsign("2E0XYZ").unwrap().profile.id, "uk-rsgb");
        assert_eq!(reg.suggest_for_callsign("NT7S-1").unwrap().profile.id, "us-fcc");
        assert_eq!(reg.suggest_for_callsign("WA7XYZ").unwrap().profile.id, "us-fcc");
        assert_eq!(reg.suggest_for_callsign("DL1ABC").unwrap().profile.id, "iaru-r1");
        assert_eq!(reg.suggest_for_callsign("VE7ABC").unwrap().profile.id, "iaru-r2");
        assert_eq!(reg.suggest_for_callsign("JA1ABC").unwrap().profile.id, "iaru-r3");
        assert!(reg.suggest_for_callsign("N0CALL").is_none());
    }

    #[test]
    fn qsy_preset_resolution_handles_wide_and_narrow_per_profile() {
        let uk = builtin_profile("uk-rsgb").unwrap();
        assert_eq!(uk.resolve_calling_preset("80m"), Some((3_635_000.0, CallingMode::Wide)));
        assert_eq!(uk.resolve_calling_preset("80m n"), Some((3_585_000.0, CallingMode::Narrow)));
        assert_eq!(uk.resolve_calling_preset("40m wide"), Some((7_058_000.0, CallingMode::Wide)));
        assert_eq!(uk.resolve_calling_preset("40m narrow"), Some((7_044_000.0, CallingMode::Narrow)));
        assert_eq!(uk.resolve_calling_preset("30m"), Some((10_145_000.0, CallingMode::Narrow)));
        assert_eq!(uk.resolve_calling_preset("4m n"), Some((70_275_000.0, CallingMode::Narrow)));

        let us = builtin_profile("us-fcc").unwrap();
        assert_eq!(us.resolve_calling_preset("80m"), Some((3_581_000.0, CallingMode::Wide)));
        assert_eq!(us.resolve_calling_preset("60m ch3"), Some((5_357_000.0, CallingMode::Wide)));
        // US / R2 / unrestricted 17m and US / unrestricted 12m sit below FT8 and the ACDS subbands
        // (18.105-18.110, 24.925-24.930 MHz). Non-US regional profiles (uk-rsgb, iaru-r1, iaru-r2,
        // iaru-r3) allow wide data in 24.931-24.990 MHz and share 24.942 MHz above 24.931-24.940 ACDS.
        for id in ["us-fcc", "iaru-r2", "unrestricted"] {
            let prof = builtin_profile(id).unwrap();
            assert_eq!(prof.resolve_calling_preset("17m"), Some((18_095_000.0, CallingMode::Wide)), "{id} 17m");
        }
        for id in ["us-fcc", "unrestricted"] {
            let prof = builtin_profile(id).unwrap();
            assert_eq!(prof.resolve_calling_preset("12m"), Some((24_908_000.0, CallingMode::Wide)), "{id} 12m");
        }
        for id in ["uk-rsgb", "iaru-r1", "iaru-r2", "iaru-r3"] {
            let prof = builtin_profile(id).unwrap();
            assert_eq!(prof.resolve_calling_preset("12m"), Some((24_942_000.0, CallingMode::Wide)), "{id} 12m");
        }
        for id in ["us-fcc", "uk-rsgb", "iaru-r1", "iaru-r2", "iaru-r3", "unrestricted"] {
            let prof = builtin_profile(id).unwrap();
            assert_eq!(
                prof.resolve_calling_preset("20m"),
                Some((14_145_000.0, CallingMode::Wide)),
                "{id} must resolve 20m to the unified 14.145 MHz wide calling frequency"
            );
            assert_eq!(
                prof.resolve_calling_preset("15m"),
                Some((21_165_000.0, CallingMode::Wide)),
                "{id} must resolve 15m to the unified 21.165 MHz wide calling frequency"
            );
            assert_eq!(
                prof.resolve_calling_preset("6m"),
                Some((50_330_000.0, CallingMode::Wide)),
                "{id} must resolve 6m to 50.330 MHz"
            );
            // 160m Wide sits above the 1.840-1.843 MHz FT8 slot, not on it.
            assert_eq!(
                prof.resolve_calling_preset("160m"),
                Some((1_845_000.0, CallingMode::Wide)),
                "{id} must resolve 160m to 1.845 MHz (clear of FT8)"
            );
            assert_eq!(
                prof.default_dial_hz(),
                14_145_000.0,
                "{id} default_dial_hz must be 14.145 MHz"
            );

            // Global Narrow + OHFD calling frequencies keep [dial + 0.35, dial + 2.70 kHz]
            // clear of every existing wide default, beacon guard, and crowded weak-signal slot.
            for (preset, expected_hz) in [
                ("160m n", 1_850_000.0),
                ("80m n", 3_585_000.0),
                ("40m n", 7_044_000.0),
                ("30m n", 10_145_000.0),
                ("20m n", 14_085_000.0),
                ("17m n", 18_106_200.0),
                ("15m n", 21_085_000.0),
                ("12m n", 24_926_000.0),
                ("10m n", 28_105_000.0),
                ("6m n", 50_335_000.0),
            ] {
                assert_eq!(
                    prof.resolve_calling_preset(preset),
                    Some((expected_hz, CallingMode::Narrow)),
                    "{id} {preset}"
                );
            }
            if id != "us-fcc" {
                assert_eq!(
                    prof.resolve_calling_preset("60m n"),
                    Some((5_354_000.0, CallingMode::Narrow)),
                    "{id} 60m n"
                );
            }
        }
    }

    #[test]
    fn three_tier_precedence_and_validation() {
        let tmp = std::env::temp_dir().join(format!(
            "ohf_bandplan_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let mut reg = ProfileRegistry::load_from_dir(&tmp);
        assert_eq!(reg.get("uk-rsgb").unwrap().source, ProfileSource::BuiltIn);

        // Verified overrides BuiltIn
        let mut v = builtin_profile("uk-rsgb").unwrap();
        v.summary = "Verified override".into();
        let v_toml = v.to_toml_pretty().unwrap();
        reg.save_verified_toml("uk-rsgb", &v_toml).unwrap();
        assert_eq!(reg.get("uk-rsgb").unwrap().source, ProfileSource::Verified);
        assert_eq!(reg.get("uk-rsgb").unwrap().profile.summary, "Verified override");

        // Custom overrides Verified
        let mut c = v.clone();
        c.summary = "Custom override".into();
        reg.save_custom(&c).unwrap();
        assert_eq!(reg.get("uk-rsgb").unwrap().source, ProfileSource::Custom);
        assert_eq!(reg.get("uk-rsgb").unwrap().profile.summary, "Custom override");

        // A verified copy older than the built-in one (e.g. downloaded before an app upgrade)
        // must not shadow the newer built-in rules once the custom override is gone.
        fs::remove_file(tmp.join("custom").join("uk-rsgb.toml")).unwrap();
        let builtin_rev = builtin_profile("uk-rsgb").unwrap().revision;
        let mut stale = builtin_profile("uk-rsgb").unwrap();
        stale.revision = "2000-01-01".into();
        stale.summary = "Stale verified copy".into();
        reg.save_verified_toml("uk-rsgb", &stale.to_toml_pretty().unwrap())
            .unwrap();
        let e = reg.get("uk-rsgb").unwrap();
        assert_eq!(e.source, ProfileSource::BuiltIn);
        assert_eq!(e.profile.revision, builtin_rev);
        assert!(reg.load_warnings().iter().any(|w| w.contains("built-in rev")));

        // Reject unsafe filename & invalid ID
        assert!(!is_safe_profile_filename("../evil.toml"));
        assert!(!is_valid_profile_id("../evil"));
        assert!(!is_valid_profile_id("US_FCC"));

        // API-facing ID resolution never treats its argument as a path.
        assert!(resolve_profile_id("uk-rsgb", None).is_ok());
        assert!(resolve_profile_id("/etc/passwd", None).is_err());
        assert!(resolve_profile_id("uk-rsgb.toml", None).is_err());

        // import_local_file refuses to overwrite an existing custom profile unless overwrite=true.
        let src_v1 = tmp.join("import_v1.toml");
        let src_v2 = tmp.join("import_v2.toml");
        let mut p1 = builtin_profile("uk-rsgb").unwrap();
        p1.id = "my-custom".into();
        p1.summary = "Version one".into();
        fs::write(&src_v1, p1.to_toml_pretty().unwrap()).unwrap();
        let mut p2 = p1.clone();
        p2.summary = "Version two".into();
        fs::write(&src_v2, p2.to_toml_pretty().unwrap()).unwrap();

        reg.import_local_file(&src_v1, false).unwrap();
        assert_eq!(reg.get("my-custom").unwrap().profile.summary, "Version one");

        let err = reg.import_local_file(&src_v2, false).unwrap_err();
        assert!(matches!(err, BandplanError::AlreadyExists(ref id) if id == "my-custom"));
        assert_eq!(reg.get("my-custom").unwrap().profile.summary, "Version one");

        reg.import_local_file(&src_v2, true).unwrap();
        assert_eq!(reg.get("my-custom").unwrap().profile.summary, "Version two");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn profile_parser_enforces_size_and_cardinality_bounds() {
        let huge = "# ".repeat(MAX_PROFILE_TOML_BYTES / 2 + 10);
        let err = parse_and_validate_toml(&huge).unwrap_err();
        assert!(err.to_string().contains("max"), "unexpected error: {err}");

        let mut too_many_bands = builtin_profile("us-fcc").unwrap();
        let template_band = too_many_bands.bands[0].clone();
        while too_many_bands.bands.len() <= MAX_PROFILE_BANDS {
            too_many_bands.bands.push(template_band.clone());
        }
        assert!(validate_profile(&too_many_bands).is_err());
    }
}
