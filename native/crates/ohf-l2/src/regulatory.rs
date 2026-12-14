//! Regional Bandplan & Regulatory Policy Enforcement (`schema_version = 1`).
//!
//! Generalizes the original US FCC Part 97 rules (`v0.4.0-beta.9`) to be driven by
//! any validated [`BandplanProfile`], while keeping the legacy US Part 97 constants
//! and [`evaluate_tx_policy`] entry point intact for backwards compatibility.

use ohf_proto::{
    default_profile, AdvisoryKind, BandplanAdvisory, BandplanProfile, EmissionMode,
    EnforcementTier, GearId, SegmentDef, StreamId, UnattendedRule,
};

/// 47 CFR § 97.221(b) — US HF ACDS wide (>500 Hz, <=2.8 kHz) subbands (Hz).
pub const ACDS_WIDE_HF_SEGMENTS_HZ: &[(f64, f64)] = &[
    (3_585_000.0, 3_600_000.0),   // 80m
    (7_100_000.0, 7_105_000.0),   // 40m
    (10_140_000.0, 10_150_000.0), // 30m
    (14_095_000.0, 14_099_500.0), // 20m (below 14.100 IBP beacon)
    (14_100_500.0, 14_112_000.0), // 20m (above 14.100 IBP beacon)
    (18_105_000.0, 18_110_000.0), // 17m
    (21_090_000.0, 21_100_000.0), // 15m
    (24_925_000.0, 24_930_000.0), // 12m
    (28_120_000.0, 28_189_000.0), // 10m
];

/// 47 CFR § 97.305(c) — US HF RTTY/Data-only segments (Hz) where Phone (`StreamId::Voice`) is NOT authorized.
pub const HF_DATA_NO_PHONE_SEGMENTS_HZ: &[(f64, f64)] = &[
    (3_500_000.0, 3_600_000.0),   // 80m
    (7_000_000.0, 7_125_000.0),   // 40m
    (10_100_000.0, 10_150_000.0), // 30m
    (14_000_000.0, 14_150_000.0), // 20m
    (18_068_000.0, 18_110_000.0), // 17m
    (21_000_000.0, 21_200_000.0), // 15m
    (24_890_000.0, 24_930_000.0), // 12m
    (28_000_000.0, 28_300_000.0), // 10m
];

/// 47 CFR § 97.305(c) — US HF Phone/Image-only segments (Hz) where RTTY/Data is NOT authorized.
pub const HF_PHONE_NO_DATA_SEGMENTS_HZ: &[(f64, f64)] = &[
    (3_600_000.0, 4_000_000.0),   // 80m/75m
    (7_125_000.0, 7_300_000.0),   // 40m
    (14_150_000.0, 14_350_000.0), // 20m
    (18_110_000.0, 18_168_000.0), // 17m
    (21_200_000.0, 21_450_000.0), // 15m
    (24_930_000.0, 24_990_000.0), // 12m
    (28_300_000.0, 29_700_000.0), // 10m
];

/// US HF RTTY/Data segments where § 97.221(c)(2) <=500 Hz interrogation-only ACDS is authorized.
pub const HF_ACDS_NARROW_SEGMENTS_HZ: &[(f64, f64)] = &[
    (1_800_000.0, 2_000_000.0),   // 160m
    (3_500_000.0, 3_600_000.0),   // 80m
    (7_000_000.0, 7_125_000.0),   // 40m
    (10_100_000.0, 10_150_000.0), // 30m
    (14_000_000.0, 14_150_000.0), // 20m
    (18_068_000.0, 18_110_000.0), // 17m
    (21_000_000.0, 21_200_000.0), // 15m
    (24_890_000.0, 24_930_000.0), // 12m
    (28_000_000.0, 28_300_000.0), // 10m
];

/// 47 CFR § 97.203(d) — US automatically controlled HF beacon segment (10m only).
pub const HF_AUTO_BEACON_SEGMENTS_HZ: &[(f64, f64)] = &[(28_200_000.0, 28_300_000.0)];

/// 47 CFR § 97.303(h) — US 60m discrete 2.8 kHz channels (edges = center +/- 1.4 kHz; no ACDS).
pub const US_60M_CHANNELS_HZ: &[(f64, f64)] = &[
    (5_330_600.0, 5_333_400.0), // Ch 1: center 5332.0 kHz (USB dial 5330.5 kHz)
    (5_346_600.0, 5_349_400.0), // Ch 2: center 5348.0 kHz (USB dial 5346.5 kHz)
    (5_357_100.0, 5_359_900.0), // Ch 3: center 5358.5 kHz (USB dial 5357.0 kHz)
    (5_371_600.0, 5_374_400.0), // Ch 4: center 5373.0 kHz (USB dial 5371.5 kHz)
    (5_403_600.0, 5_406_400.0), // Ch 5: center 5405.0 kHz (USB dial 5403.5 kHz)
];

/// 47 CFR § 97.305(c) — US 6m CW-only segment (50.000–50.100 MHz).
pub const VHF_6M_CW_ONLY_SEGMENTS_HZ: &[(f64, f64)] = &[(50_000_000.0, 50_100_000.0)];

pub fn emission_bw_hz(gear: GearId) -> f64 {
    if gear.is_narrow() {
        500.0
    } else {
        2800.0
    }
}

pub fn emission_bw_hz_for_profile(profile: &BandplanProfile, gear: GearId) -> f64 {
    if gear.is_narrow() {
        profile.rules.narrow_max_bw_hz as f64
    } else {
        profile.rules.wide_max_bw_hz as f64
    }
}

pub fn rf_edges_hz(dial_hz: f64, carrier_hz: f64, gear: GearId) -> (f64, f64) {
    let center = dial_hz + carrier_hz;
    let half_bw = 0.5 * emission_bw_hz(gear);
    (center - half_bw, center + half_bw)
}

pub fn rf_edges_hz_for_profile(
    profile: &BandplanProfile,
    dial_hz: f64,
    carrier_hz: f64,
    gear: GearId,
) -> (f64, f64) {
    let center = dial_hz + carrier_hz;
    let half_bw = 0.5 * emission_bw_hz_for_profile(profile, gear);
    (center - half_bw, center + half_bw)
}

fn contained_in_any(lo_hz: f64, hi_hz: f64, segments: &[(f64, f64)]) -> bool {
    segments
        .iter()
        .any(|&(seg_lo, seg_hi)| lo_hz >= seg_lo && hi_hz <= seg_hi)
}

fn overlaps_any(lo_hz: f64, hi_hz: f64, segments: &[(f64, f64)]) -> bool {
    segments
        .iter()
        .any(|&(seg_lo, seg_hi)| hi_hz > seg_lo && lo_hz < seg_hi)
}

/// Check whether `[lo_hz, hi_hz]` is wholly covered by the union of profile segments
/// matching `pred` (merging adjacent/overlapping qualifying segments).
fn covered_by_segments<F>(
    profile: &BandplanProfile,
    lo_hz: f64,
    hi_hz: f64,
    pred: F,
) -> bool
where
    F: Fn(&SegmentDef) -> bool,
{
    let mut intervals: Vec<(f64, f64)> = Vec::new();
    for band in &profile.bands {
        if hi_hz < band.edges_hz[0] as f64 - 1.0 || lo_hz > band.edges_hz[1] as f64 + 1.0 {
            continue;
        }
        for seg in &band.segments {
            if !pred(seg) {
                continue;
            }
            let s_lo = seg.lo_hz as f64;
            let s_hi = seg.hi_hz as f64;
            if s_hi >= lo_hz - 1.0 && s_lo <= hi_hz + 1.0 {
                intervals.push((s_lo, s_hi));
            }
        }
    }
    if intervals.is_empty() {
        return false;
    }
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut cur_lo = intervals[0].0;
    let mut cur_hi = intervals[0].1;
    for &(s_lo, s_hi) in &intervals[1..] {
        if s_lo <= cur_hi + 1.0 {
            cur_hi = cur_hi.max(s_hi);
        } else {
            if cur_lo <= lo_hz + 1.0 && cur_hi >= hi_hz - 1.0 {
                return true;
            }
            cur_lo = s_lo;
            cur_hi = s_hi;
        }
    }
    cur_lo <= lo_hz + 1.0 && cur_hi >= hi_hz - 1.0
}

pub fn in_acds_wide_subband(dial_hz: f64, carrier_hz: f64, gear: GearId) -> bool {
    let (lo, hi) = rf_edges_hz(dial_hz, carrier_hz, gear);
    if lo >= 50_100_000.0 {
        return true;
    }
    contained_in_any(lo, hi, ACDS_WIDE_HF_SEGMENTS_HZ)
}

pub fn in_acds_narrow_subband(dial_hz: f64, carrier_hz: f64, gear: GearId) -> bool {
    if !gear.is_narrow() {
        return false;
    }
    let (lo, hi) = rf_edges_hz(dial_hz, carrier_hz, gear);
    if lo >= 50_100_000.0 {
        return true;
    }
    contained_in_any(lo, hi, HF_ACDS_NARROW_SEGMENTS_HZ)
}

pub fn in_auto_beacon_subband(dial_hz: f64, carrier_hz: f64, gear: GearId) -> bool {
    let (lo, hi) = rf_edges_hz(dial_hz, carrier_hz, gear);
    if lo >= 50_100_000.0 {
        return true;
    }
    contained_in_any(lo, hi, HF_AUTO_BEACON_SEGMENTS_HZ)
}

pub fn in_us_60m_channel(dial_hz: f64, carrier_hz: f64, gear: GearId) -> bool {
    let (lo, hi) = rf_edges_hz(dial_hz, carrier_hz, gear);
    US_60M_CHANNELS_HZ
        .iter()
        .any(|&(seg_lo, seg_hi)| lo >= (seg_lo - 10.0) && hi <= (seg_hi + 10.0))
}

pub fn in_6m_cw_only_segment(dial_hz: f64, carrier_hz: f64, gear: GearId) -> bool {
    let (lo, hi) = rf_edges_hz(dial_hz, carrier_hz, gear);
    overlaps_any(lo, hi, VHF_6M_CW_ONLY_SEGMENTS_HZ)
}

pub fn in_hf_data_no_phone_segment(dial_hz: f64, carrier_hz: f64, gear: GearId) -> bool {
    let (lo, hi) = rf_edges_hz(dial_hz, carrier_hz, gear);
    overlaps_any(lo, hi, HF_DATA_NO_PHONE_SEGMENTS_HZ)
}

pub fn in_hf_phone_no_data_segment(dial_hz: f64, carrier_hz: f64, gear: GearId) -> bool {
    let (lo, hi) = rf_edges_hz(dial_hz, carrier_hz, gear);
    overlaps_any(lo, hi, HF_PHONE_NO_DATA_SEGMENTS_HZ)
}

/// Profile-driven unattended wide-subband check.
pub fn in_profile_acds_wide(
    profile: &BandplanProfile,
    dial_hz: f64,
    carrier_hz: f64,
    gear: GearId,
) -> bool {
    let (lo, hi) = rf_edges_hz_for_profile(profile, dial_hz, carrier_hz, gear);
    if let Some(vhf) = profile.rules.unattended_vhf_above_hz {
        if lo >= vhf as f64 {
            return true;
        }
    }
    covered_by_segments(profile, lo, hi, |s| s.unattended == UnattendedRule::Wide)
}

/// Profile-driven unattended narrow interrogation-subband check.
pub fn in_profile_acds_narrow(
    profile: &BandplanProfile,
    dial_hz: f64,
    carrier_hz: f64,
    gear: GearId,
) -> bool {
    if !gear.is_narrow() {
        return false;
    }
    let (lo, hi) = rf_edges_hz_for_profile(profile, dial_hz, carrier_hz, gear);
    if let Some(vhf) = profile.rules.unattended_vhf_above_hz {
        if lo >= vhf as f64 {
            return true;
        }
    }
    covered_by_segments(profile, lo, hi, |s| {
        matches!(
            s.unattended,
            UnattendedRule::NarrowInterrogation | UnattendedRule::Wide
        )
    })
}

/// Profile-driven automatically controlled beacon subband check.
pub fn in_profile_auto_beacon(
    profile: &BandplanProfile,
    dial_hz: f64,
    carrier_hz: f64,
    gear: GearId,
) -> bool {
    let (lo, hi) = rf_edges_hz_for_profile(profile, dial_hz, carrier_hz, gear);
    if let Some(vhf) = profile.rules.unattended_vhf_above_hz {
        if lo >= vhf as f64 {
            return true;
        }
    }
    covered_by_segments(profile, lo, hi, |s| s.auto_beacon)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxPolicyDecision {
    pub allowed: bool,
    pub reason: String,
    pub force_narrow: bool,
    pub advisory: Option<BandplanAdvisory>,
}

impl TxPolicyDecision {
    pub fn allow(force_narrow: bool) -> Self {
        Self {
            allowed: true,
            reason: String::new(),
            force_narrow,
            advisory: None,
        }
    }

    pub fn allow_with_advisory(force_narrow: bool, advisory: Option<BandplanAdvisory>) -> Self {
        Self {
            allowed: true,
            reason: String::new(),
            force_narrow,
            advisory,
        }
    }

    pub fn block(reason: impl Into<String>, force_narrow: bool) -> Self {
        Self {
            allowed: false,
            reason: reason.into(),
            force_narrow,
            advisory: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct TxPolicyInput<'a> {
    pub unattended: bool,
    pub narrow_locked: bool,
    pub dial_hz: Option<f64>,
    pub has_live_cat: bool,
    pub gear: GearId,
    pub carrier_hz: f64,
    pub tx_kind: &'a str,
    pub stream_id: Option<u8>,
    pub is_interrogation_reply: bool,
}

/// Whether `seg` authorizes `mode`. Image streams are sent as ordinary modem data frames,
/// so a data segment authorizes them too (matching the pre-profile US rules and Python's
/// `regulatory.py`, which never mode-checked StreamID.IMAGE); phone/image segments list
/// `image` explicitly.
fn segment_allows_mode(seg: &SegmentDef, mode: EmissionMode) -> bool {
    seg.modes.contains(&mode)
        || (mode == EmissionMode::Image && seg.modes.contains(&EmissionMode::Data))
}

fn should_hard_block(tier: EnforcementTier, enforce_bandplan: bool) -> bool {
    tier == EnforcementTier::Legal || enforce_bandplan
}

fn profile_has_legal_voice_restrictions(profile: &BandplanProfile) -> bool {
    profile.bands.iter().any(|b| {
        b.segments.iter().any(|s| {
            s.effective_mode_enforcement() == EnforcementTier::Legal
                && !s.modes.contains(&EmissionMode::Voice)
        })
    })
}

/// Evaluate the non-blocking bandplan coaching advisory for the operator's current dial frequency and mode.
pub fn evaluate_bandplan_advisory(
    profile: &BandplanProfile,
    dial_hz: Option<f64>,
    carrier_hz: f64,
    narrow_only: bool,
) -> Option<BandplanAdvisory> {
    let dial = dial_hz.filter(|&f| f.is_finite() && f > 0.0)?;
    let probe_gear = if narrow_only { GearId::N1 } else { GearId::G2 };
    let dec = evaluate_tx_policy_with_profile(
        profile,
        false,
        TxPolicyInput {
            unattended: false,
            narrow_locked: false,
            dial_hz: Some(dial),
            has_live_cat: true,
            gear: probe_gear,
            carrier_hz,
            tx_kind: "data",
            stream_id: Some(StreamId::Chat as u8),
            is_interrogation_reply: false,
        },
    );
    if dec.allowed {
        dec.advisory
    } else {
        // Also surface legal blocks as an advisory banner so operators see immediately why TX won't fire here.
        let band = profile
            .band_for_freq(dial)
            .map(|b| b.band.clone())
            .unwrap_or_default();
        Some(BandplanAdvisory {
            kind: AdvisoryKind::ModeOrChannel,
            band,
            max_bw_hz: if dec.force_narrow {
                profile.rules.narrow_max_bw_hz
            } else {
                0
            },
            message: dec.reason,
        })
    }
}

/// Check whether a proposed transmission complies with `--narrow-only`, `--unattended`,
/// and the active [`BandplanProfile`].
pub fn evaluate_tx_policy_with_profile(
    profile: &BandplanProfile,
    enforce_bandplan: bool,
    inp: TxPolicyInput<'_>,
) -> TxPolicyDecision {
    let narrow = inp.gear.is_narrow();
    let mut advisory: Option<BandplanAdvisory> = None;

    // 1. Hard --narrow-only lock
    if inp.narrow_locked && !narrow {
        return TxPolicyDecision::block(
            format!(
                "Wide gear {} blocked: --narrow-only ceiling is locked (<={} Hz).",
                inp.gear.as_str(),
                profile.rules.narrow_max_bw_hz
            ),
            true,
        );
    }

    let is_voice = inp.stream_id == Some(StreamId::Voice as u8);
    let is_image = inp.stream_id == Some(StreamId::Image as u8);
    let req_mode = if is_voice {
        EmissionMode::Voice
    } else if is_image {
        EmissionMode::Image
    } else {
        EmissionMode::Data
    };

    // 2. Voice restrictions when unattended or dial frequency is unknown
    if is_voice {
        if inp.unattended {
            return TxPolicyDecision::block(
                "StreamID.VOICE (phone emission) is blocked in --unattended mode.",
                false,
            );
        }
        if inp.dial_hz.filter(|&f| f > 0.0).is_none()
            && profile_has_legal_voice_restrictions(profile)
        {
            return TxPolicyDecision::block(
                format!(
                    "StreamID.VOICE (phone emission) blocked under {}: dial frequency is unknown (configure CAT or --freq-hz in an authorized phone segment).",
                    profile.name
                ),
                false,
            );
        }
    }

    // 3. Band, channelized allocation, and segment evaluation (when dial frequency is known)
    if let Some(dial) = inp.dial_hz.filter(|&f| f.is_finite() && f > 0.0) {
        let bw_hz = emission_bw_hz_for_profile(profile, inp.gear);
        let (lo, hi) = rf_edges_hz_for_profile(profile, dial, inp.carrier_hz, inp.gear);

        for band in &profile.bands {
            let b_lo = band.edges_hz[0] as f64;
            let b_hi = band.edges_hz[1] as f64;
            let in_band = (dial >= b_lo && dial <= b_hi) || (hi > b_lo && lo < b_hi);
            if !in_band {
                continue;
            }

            // 3a. Channelized band containment (e.g. US 60m § 97.303(h), UK 60m Ofcom bandlets)
            if !band.channels.is_empty() {
                let in_channel = band
                    .channels
                    .iter()
                    .any(|ch| lo >= (ch.lo_hz as f64 - 10.0) && hi <= (ch.hi_hz as f64 + 10.0));
                if !in_channel {
                    let msg = if band.channel_note.is_empty() {
                        format!(
                            "{} emission ({}) at {:.4} MHz falls outside authorized {} channels ({}).",
                            band.band,
                            inp.tx_kind,
                            dial / 1e6,
                            band.band,
                            profile.name
                        )
                    } else {
                        format!(
                            "{} emission ({}) blocked at {:.4} MHz: {}",
                            band.band,
                            inp.tx_kind,
                            dial / 1e6,
                            band.channel_note
                        )
                    };
                    if should_hard_block(band.channel_enforcement, enforce_bandplan) {
                        return TxPolicyDecision::block(msg, false);
                    } else if advisory.is_none() {
                        advisory = Some(BandplanAdvisory {
                            kind: AdvisoryKind::ModeOrChannel,
                            band: band.band.clone(),
                            max_bw_hz: 0,
                            message: msg,
                        });
                    }
                }
            }

            // 3b. Overlapping segments inside this band
            for seg in &band.segments {
                let s_lo = seg.lo_hz as f64;
                let s_hi = seg.hi_hz as f64;
                if !(hi > s_lo && lo < s_hi) {
                    continue;
                }

                // Emission mode mismatch (e.g. Data in US phone-only segment, or Voice in data-only segment).
                // Checked BEFORE `max_bw_hz == 0` so a voluntary keep-out (`enforcement = "bandplan"`)
                // can never bypass a statutory `mode_enforcement = "legal"` boundary (e.g. 17m/12m split).
                if !seg.modes.is_empty() && !segment_allows_mode(seg, req_mode) {
                    let mode_tier = seg.effective_mode_enforcement();
                    let note = if seg.note.is_empty() {
                        format!(
                            "{:?} emission is not authorized in {} {:.3}–{:.3} MHz ({})",
                            req_mode,
                            band.band,
                            s_lo / 1e6,
                            s_hi / 1e6,
                            profile.name
                        )
                    } else {
                        seg.note.clone()
                    };
                    let msg = format!(
                        "{} ({}) blocked at {:.4} MHz: {}",
                        if is_voice {
                            "StreamID.VOICE (phone emission)"
                        } else {
                            "Data emission"
                        },
                        inp.tx_kind,
                        dial / 1e6,
                        note
                    );
                    if should_hard_block(mode_tier, enforce_bandplan) {
                        return TxPolicyDecision::block(msg, false);
                    }
                    // When `max_bw_hz == 0` and mode mismatch is only advisory (e.g. voluntary
                    // CW-only keep-out), fall through so it reports `AdvisoryKind::Keepout`.
                    if seg.max_bw_hz > 0 {
                        if advisory.is_none() {
                            advisory = Some(BandplanAdvisory {
                                kind: AdvisoryKind::ModeOrChannel,
                                band: band.band.clone(),
                                max_bw_hz: seg.max_bw_hz,
                                message: note,
                            });
                        }
                        continue;
                    }
                }

                // Keep-out / CW-only segment (`max_bw_hz == 0`)
                if seg.max_bw_hz == 0 {
                    let note = if seg.note.is_empty() {
                        format!(
                            "{} {:.3}–{:.3} MHz is a CW/beacon keep-out segment ({})",
                            band.band,
                            s_lo / 1e6,
                            s_hi / 1e6,
                            profile.name
                        )
                    } else {
                        seg.note.clone()
                    };
                    let msg = format!(
                        "Emission ({}) at {:.4} MHz: {}",
                        inp.tx_kind,
                        dial / 1e6,
                        note
                    );
                    if should_hard_block(seg.enforcement, enforce_bandplan) {
                        return TxPolicyDecision::block(msg, false);
                    }
                    advisory = Some(BandplanAdvisory {
                        kind: AdvisoryKind::Keepout,
                        band: band.band.clone(),
                        max_bw_hz: 0,
                        message: note,
                    });
                    continue;
                }

                // Bandwidth cap check (e.g. Wide 2.7/2.8 kHz in a 500 Hz narrowband segment)
                if bw_hz > seg.max_bw_hz as f64 + 10.0 {
                    let can_fit_narrow =
                        (profile.rules.narrow_max_bw_hz as f64) <= (seg.max_bw_hz as f64 + 10.0);
                    let note = if seg.note.is_empty() {
                        format!(
                            "{} bandplan limits {:.3}–{:.3} MHz to ≤{} Hz (switch to 500 Hz Narrow Only)",
                            profile.name,
                            s_lo / 1e6,
                            s_hi / 1e6,
                            seg.max_bw_hz
                        )
                    } else {
                        seg.note.clone()
                    };
                    if should_hard_block(seg.enforcement, enforce_bandplan) {
                        return TxPolicyDecision::block(
                            format!(
                                "Wide gear {} ({:.0} Hz) blocked at {:.4} MHz: {}",
                                inp.gear.as_str(),
                                bw_hz,
                                dial / 1e6,
                                note
                            ),
                            can_fit_narrow,
                        );
                    }
                    // Advisory: SuggestNarrow takes precedence over softer ModeOrChannel, yields to Keepout
                    let replace = match &advisory {
                        None => true,
                        Some(existing) => existing.kind != AdvisoryKind::Keepout,
                    };
                    if replace {
                        advisory = Some(BandplanAdvisory {
                            kind: AdvisoryKind::SuggestNarrow,
                            band: band.band.clone(),
                            max_bw_hz: seg.max_bw_hz,
                            message: note,
                        });
                    }
                }
            }
        }
    }

    // 4. Attended / local-control mode
    if !inp.unattended {
        return TxPolicyDecision::allow_with_advisory(false, advisory);
    }

    // 5. Unattended mode (--unattended): live CAT dial frequency
    let dial = match inp.dial_hz {
        Some(f) if (!profile.rules.unattended_requires_cat || inp.has_live_cat) && f > 0.0 => f,
        _ => {
            return TxPolicyDecision::block(
                "TX blocked in --unattended mode: live CAT dial frequency is unknown or stale.",
                false,
            );
        }
    };

    // 6. Unattended beacons
    if inp.tx_kind == "beacon" {
        if !in_profile_auto_beacon(profile, dial, inp.carrier_hz, inp.gear) {
            return TxPolicyDecision::block(
                format!(
                    "Unattended beacon blocked at {:.4} MHz under {}: outside authorized automatically controlled beacon subbands.",
                    dial / 1e6,
                    profile.name
                ),
                false,
            );
        }
        return TxPolicyDecision::allow_with_advisory(false, advisory);
    }

    // 7. Inside unattended wide subbands
    if in_profile_acds_wide(profile, dial, inp.carrier_hz, inp.gear) {
        return TxPolicyDecision::allow_with_advisory(false, advisory);
    }

    // 8. Outside unattended wide subbands -> narrow interrogation-only check
    if !narrow {
        return TxPolicyDecision::block(
            format!(
                "Wide gear {} blocked at {:.4} MHz in --unattended mode under {}: outside wide unattended subbands, bandwidth is capped at {} Hz.",
                inp.gear.as_str(),
                dial / 1e6,
                profile.name,
                profile.rules.narrow_max_bw_hz
            ),
            true,
        );
    }
    if !in_profile_acds_narrow(profile, dial, inp.carrier_hz, inp.gear) {
        return TxPolicyDecision::block(
            format!(
                "Unattended TX blocked at {:.4} MHz under {}: outside authorized unattended data subbands.",
                dial / 1e6,
                profile.name
            ),
            true,
        );
    }
    if !inp.is_interrogation_reply {
        return TxPolicyDecision::block(
            format!(
                "Unsolicited unattended TX ({}) blocked at {:.4} MHz under {}: outside wide unattended subbands, transmitting is permitted only when responding to interrogation.",
                inp.tx_kind,
                dial / 1e6,
                profile.name
            ),
            true,
        );
    }

    TxPolicyDecision::allow_with_advisory(true, advisory)
}

/// Legacy US FCC Part 97 policy evaluator (delegates to the built-in `us-fcc` profile).
pub fn evaluate_tx_policy(inp: TxPolicyInput<'_>) -> TxPolicyDecision {
    let us = default_profile();
    evaluate_tx_policy_with_profile(&us, false, inp)
}

#[cfg(test)]
mod keepout_legal_tests {
    use super::*;

    #[test]
    fn keepout_segment_still_enforces_legal_mode_restrictions_and_10m_beacon_floor() {
        let us = default_profile();

        // US 17m 18.1100-18.1105 MHz is phone-only (mode_enforcement="legal") AND a voluntary
        // beacon keep-out (max_bw_hz=0, enforcement="bandplan"). Data TX inside it MUST be hard-blocked.
        let data_in_17m_phone = evaluate_tx_policy_with_profile(
            &us,
            false,
            TxPolicyInput {
                unattended: false,
                narrow_locked: false,
                dial_hz: Some(18_108_750.0), // carrier 1500 Hz -> RF 18.11000-18.11050 MHz (N1)
                has_live_cat: true,
                gear: GearId::N1,
                carrier_hz: 1500.0,
                tx_kind: "data",
                stream_id: Some(StreamId::Chat as u8),
                is_interrogation_reply: false,
            },
        );
        assert!(
            !data_in_17m_phone.allowed,
            "17m phone-only segment must hard-block Data even when max_bw_hz=0: {:?}",
            data_in_17m_phone
        );

        // Voice TX inside 20m IBP keep-out (14.0995-14.1005 MHz, data-only legal) MUST be hard-blocked.
        let voice_in_20m_ibp = evaluate_tx_policy_with_profile(
            &us,
            false,
            TxPolicyInput {
                unattended: false,
                narrow_locked: false,
                dial_hz: Some(14_098_500.0), // carrier 1500 Hz -> RF 14.09975-14.10025 MHz (N1)
                has_live_cat: true,
                gear: GearId::N1,
                carrier_hz: 1500.0,
                tx_kind: "dgram",
                stream_id: Some(StreamId::Voice as u8),
                is_interrogation_reply: false,
            },
        );
        assert!(
            !voice_in_20m_ibp.allowed,
            "20m data-only IBP segment must hard-block Voice even when max_bw_hz=0"
        );

        // Unattended beacon below 28.200 MHz (RF 28.1995-28.2000) MUST be hard-blocked (§ 97.203(d)).
        let beacon_below_28200 = evaluate_tx_policy_with_profile(
            &us,
            false,
            TxPolicyInput {
                unattended: true,
                narrow_locked: true,
                dial_hz: Some(28_198_250.0), // carrier 1500 Hz -> RF 28.19950-28.20000 MHz
                has_live_cat: true,
                gear: GearId::G0,
                carrier_hz: 1500.0,
                tx_kind: "beacon",
                stream_id: None,
                is_interrogation_reply: false,
            },
        );
        assert!(
            !beacon_below_28200.allowed,
            "unattended 10m beacon below 28.200 MHz must be hard-blocked"
        );
    }
}
