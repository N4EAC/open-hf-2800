//! Fail-Safe Coordinated CAT QSY Handshake (`QSY_REQ` / `QSY_ACK`) for `ohf-l2`.
//!
//! Moves an active 1-to-1 connected session off a shared calling channel (or across bands
//! with explicit operator confirmation or an `auto_bands` antenna/ATU whitelist), probing the
//! target frequency and atomically rolling back to the original dial frequency if bidirectional
//! contact is not verified within `fallback_sec`.

use ciborium::Value as CborValue;

use crate::cbor::{
    cbor_as_bool, cbor_as_i64, cbor_as_str, cbor_as_u64, cbor_kv, cbor_map_get, CodecError,
};
use crate::clock::MonoTime;
use ohf_proto::GearId;

/// Default wait on the target frequency before rolling back. Sized to 30 s so 500 Hz `N1`/`G0`
/// bursts (4.3-12.7 s) plus turnaround/BUSY hold have room for a retry on the new channel.
pub const QSY_DEFAULT_FALLBACK_SEC: u16 = 30;
pub const QSY_MIN_FALLBACK_SEC: u16 = 6;
pub const QSY_MAX_FALLBACK_SEC: u16 = 60;
pub const QSY_SAME_BAND_AUTO_MAX_DELTA_HZ: f64 = 25_000.0;
pub const QSY_PROPOSAL_RETRY_SEC: f64 = 4.0;
pub const QSY_PROPOSAL_TIMEOUT_SEC: f64 = 12.0;

/// Return `(retry_sec, timeout_sec)` for the initiator waiting on `QSY_ACK` after `QSY_REQ`.
///
/// Slower 500 Hz control gears (`N1..N3` ~4.3–5.5 s, `G0` ~7.9–10.3 s per frame) need a longer
/// retry interval and total deadline so the peer can decode the second `QSY_REQ`, turn around,
/// and deliver `QSY_ACK` before the initiator abandons the proposal.
pub fn qsy_proposal_timing(ctrl_gear: GearId) -> (f64, f64) {
    match ctrl_gear {
        GearId::G0 => (14.0, 42.0),
        GearId::N1 | GearId::N2 | GearId::N3 => (9.0, 30.0),
        _ => (QSY_PROPOSAL_RETRY_SEC, QSY_PROPOSAL_TIMEOUT_SEC),
    }
}
pub const QSY_APPROVAL_TIMEOUT_SEC: f64 = 20.0;
pub const QSY_SETTLE_DELAY_SEC: f64 = 0.4;
/// Longest a responder waits for its queued `QSY_ACK(accept)` to go on air before giving up.
pub const QSY_ACCEPT_TX_TIMEOUT_SEC: f64 = 20.0;
pub const MAX_QSY_REASON_CHARS: usize = 48;

/// Valid amateur band identifiers for the `auto_bands` antenna/ATU whitelist.
pub const VALID_AUTO_BANDS: [&str; 12] = [
    "160m", "80m", "60m", "40m", "30m", "20m", "17m", "15m", "12m", "10m", "6m", "4m",
];

/// Map an HF/6m dial frequency (Hz) to its amateur band name. Uses the shared
/// [`ohf_proto::amateur_band_for_freq_hz`] table so the GUI/TUI cross-band pre-checks agree.
pub fn freq_to_band_name(freq_hz: f64) -> Option<&'static str> {
    ohf_proto::amateur_band_for_freq_hz(freq_hz)
}

/// Normalize and validate an `auto_bands` antenna/ATU whitelist (lowercase, deduplicated).
pub fn normalize_auto_bands(raw: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for item in raw {
        let low = item.trim().to_ascii_lowercase();
        if low.is_empty() {
            continue;
        }
        if !VALID_AUTO_BANDS.contains(&low.as_str()) {
            return Err(format!(
                "Unsupported band {item:?} in auto_bands (valid: {})",
                VALID_AUTO_BANDS.join(", ")
            ));
        }
        if !out.contains(&low) {
            out.push(low);
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QsyConfig {
    /// Allow auto-accepting clean same-band QSY shifts (<= 25 kHz) when live CAT is active
    /// and target frequency has no legal block or bandplan advisory.
    pub auto_accept_same_band: bool,
    /// Pre-configured antenna/ATU band whitelist (e.g. `["40m", "20m"]`) allowed to
    /// auto-accept cross-band QSY requests without operator confirmation.
    pub auto_bands: Vec<String>,
}

impl Default for QsyConfig {
    fn default() -> Self {
        Self {
            auto_accept_same_band: true,
            auto_bands: Vec::new(),
        }
    }
}

impl QsyConfig {
    pub fn band_is_whitelisted(&self, band: Option<&str>) -> bool {
        let Some(b) = band else {
            return false;
        };
        self.auto_bands.iter().any(|x| x.eq_ignore_ascii_case(b))
    }
}

/// Wire payload of `FrameType::QsyReq` (`0x0B`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QsyReqPayload {
    pub qid: u16,
    pub freq_hz: u64,
    pub fallback_sec: u16,
    pub narrow: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QsyAckStage {
    Accept,
    Confirm,
    /// Initiator → responder: "I have committed on the target frequency" (ends the
    /// responder's post-commit guard).
    Commit,
    Reject,
}

impl QsyAckStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::Confirm => "confirm",
            Self::Commit => "commit",
            Self::Reject => "reject",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "accept" => Some(Self::Accept),
            "confirm" => Some(Self::Confirm),
            "commit" => Some(Self::Commit),
            "reject" => Some(Self::Reject),
            _ => None,
        }
    }
}

/// Wire payload of `FrameType::QsyAck` (`0x0C`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QsyAckPayload {
    pub qid: u16,
    pub ok: bool,
    pub stage: QsyAckStage,
    pub freq_hz: u64,
    pub reason: String,
}

pub fn pack_qsy_req_meta(p: &QsyReqPayload) -> Vec<(CborValue, CborValue)> {
    let mut m = vec![
        cbor_kv("qid", CborValue::Integer((p.qid as u64).into())),
        cbor_kv("freq_hz", CborValue::Integer(p.freq_hz.into())),
        cbor_kv(
            "fallback_sec",
            CborValue::Integer((p.fallback_sec.clamp(QSY_MIN_FALLBACK_SEC, QSY_MAX_FALLBACK_SEC) as u64).into()),
        ),
        cbor_kv("narrow", CborValue::Bool(p.narrow)),
    ];
    let short_reason: String = p.reason.trim().chars().take(MAX_QSY_REASON_CHARS).collect();
    if !short_reason.is_empty() {
        m.push(cbor_kv("reason", CborValue::Text(short_reason)));
    }
    m
}

pub fn unpack_qsy_req_meta(entries: &[(CborValue, CborValue)]) -> Result<QsyReqPayload, CodecError> {
    let qid = cbor_map_get(entries, "qid")
        .and_then(cbor_as_i64)
        .and_then(|n| u16::try_from(n).ok())
        .filter(|&q| q >= 1)
        .ok_or_else(|| CodecError::CborDecode("QSY_REQ missing valid 'qid'".into()))?;
    let freq_hz = cbor_map_get(entries, "freq_hz")
        .and_then(cbor_as_u64)
        .filter(|&f| (1_800_000..=54_000_000).contains(&f) || (70_000_000..=71_000_000).contains(&f))
        .ok_or_else(|| CodecError::CborDecode("QSY_REQ missing valid HF/6m/4m 'freq_hz'".into()))?;
    let fallback_sec = cbor_map_get(entries, "fallback_sec")
        .and_then(cbor_as_i64)
        .and_then(|n| u16::try_from(n).ok())
        .unwrap_or(QSY_DEFAULT_FALLBACK_SEC)
        .clamp(QSY_MIN_FALLBACK_SEC, QSY_MAX_FALLBACK_SEC);
    let narrow = cbor_map_get(entries, "narrow")
        .and_then(cbor_as_bool)
        .unwrap_or(false);
    let reason: String = cbor_map_get(entries, "reason")
        .and_then(cbor_as_str)
        .unwrap_or("")
        .trim()
        .chars()
        .take(MAX_QSY_REASON_CHARS)
        .collect();
    Ok(QsyReqPayload {
        qid,
        freq_hz,
        fallback_sec,
        narrow,
        reason,
    })
}

pub fn pack_qsy_ack_meta(p: &QsyAckPayload) -> Vec<(CborValue, CborValue)> {
    let mut m = vec![
        cbor_kv("qid", CborValue::Integer((p.qid as u64).into())),
        cbor_kv("ok", CborValue::Bool(p.ok)),
        cbor_kv("stage", CborValue::Text(p.stage.as_str().into())),
        cbor_kv("freq_hz", CborValue::Integer(p.freq_hz.into())),
    ];
    let short_reason: String = p.reason.trim().chars().take(MAX_QSY_REASON_CHARS).collect();
    if !short_reason.is_empty() {
        m.push(cbor_kv("reason", CborValue::Text(short_reason)));
    }
    m
}

pub fn unpack_qsy_ack_meta(entries: &[(CborValue, CborValue)]) -> Result<QsyAckPayload, CodecError> {
    let qid = cbor_map_get(entries, "qid")
        .and_then(cbor_as_i64)
        .and_then(|n| u16::try_from(n).ok())
        .filter(|&q| q >= 1)
        .ok_or_else(|| CodecError::CborDecode("QSY_ACK missing valid 'qid'".into()))?;
    let ok = cbor_map_get(entries, "ok")
        .and_then(cbor_as_bool)
        .ok_or_else(|| CodecError::CborDecode("QSY_ACK missing 'ok'".into()))?;
    let stage = cbor_map_get(entries, "stage")
        .and_then(cbor_as_str)
        .and_then(QsyAckStage::parse)
        .ok_or_else(|| CodecError::CborDecode("QSY_ACK missing valid 'stage'".into()))?;
    let freq_hz = cbor_map_get(entries, "freq_hz")
        .and_then(cbor_as_u64)
        .unwrap_or(0);
    let reason: String = cbor_map_get(entries, "reason")
        .and_then(cbor_as_str)
        .unwrap_or("")
        .trim()
        .chars()
        .take(MAX_QSY_REASON_CHARS)
        .collect();
    Ok(QsyAckPayload {
        qid,
        ok,
        stage,
        freq_hz,
        reason,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QsyRole {
    Initiator,
    Responder,
}

/// Active coordinated CAT QSY handshake state machine.
#[derive(Debug, Clone, Default)]
pub enum QsyState {
    #[default]
    Idle,
    Proposing {
        qid: u16,
        peer: String,
        old_freq_hz: f64,
        target_freq_hz: f64,
        old_narrow: bool,
        target_narrow: bool,
        is_cross_band: bool,
        fallback_sec: u16,
        reason: String,
        advisory: Option<String>,
        next_retry_at: MonoTime,
        retries_sent: u8,
        deadline: MonoTime,
    },
    AwaitingApproval {
        qid: u16,
        peer: String,
        old_freq_hz: f64,
        target_freq_hz: f64,
        old_narrow: bool,
        target_narrow: bool,
        is_cross_band: bool,
        fallback_sec: u16,
        reason: String,
        advisory: Option<String>,
        deadline: MonoTime,
    },
    /// Responder has queued `QSY_ACK(accept)` on `old_freq_hz` and will tune CAT immediately
    /// after that burst finishes transmitting.
    TuningAfterAccept {
        qid: u16,
        peer: String,
        old_freq_hz: f64,
        target_freq_hz: f64,
        old_narrow: bool,
        target_narrow: bool,
        is_cross_band: bool,
        fallback_sec: u16,
        reason: String,
        advisory: Option<String>,
        accept_ctrl_id: u64,
        /// Give up (and stay put) if the accept has not gone on air by then.
        deadline: MonoTime,
    },
    /// Station has tuned to `target_freq_hz` and is verifying bidirectional contact before
    /// `deadline`, otherwise it atomically rolls back to `old_freq_hz`.
    Probing {
        role: QsyRole,
        qid: u16,
        peer: String,
        old_freq_hz: f64,
        target_freq_hz: f64,
        old_narrow: bool,
        target_narrow: bool,
        is_cross_band: bool,
        fallback_sec: u16,
        reason: String,
        advisory: Option<String>,
        next_probe_at: Option<MonoTime>,
        probes_sent: u8,
        deadline: MonoTime,
    },
}

impl QsyState {
    pub fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    pub fn is_probing(&self) -> bool {
        matches!(self, Self::Probing { .. })
    }

    /// The qid of a transaction the *peer* originated (we are the responder), if any.
    /// Initiator and responder allocate qids independently, so duplicate detection for
    /// incoming `QSY_REQ`s must only compare against peer-originated qids.
    pub fn responder_qid(&self) -> Option<u16> {
        match self {
            Self::AwaitingApproval { qid, .. } | Self::TuningAfterAccept { qid, .. } => Some(*qid),
            Self::Probing {
                role: QsyRole::Responder,
                qid,
                ..
            } => Some(*qid),
            _ => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Proposing { .. } => "proposing",
            Self::AwaitingApproval { .. } => "awaiting_approval",
            Self::TuningAfterAccept { .. } => "tuning",
            Self::Probing { .. } => "probing",
        }
    }

    pub fn qid(&self) -> Option<u16> {
        match self {
            Self::Idle => None,
            Self::Proposing { qid, .. }
            | Self::AwaitingApproval { qid, .. }
            | Self::TuningAfterAccept { qid, .. }
            | Self::Probing { qid, .. } => Some(*qid),
        }
    }

    pub fn target_freq_hz(&self) -> Option<f64> {
        match self {
            Self::Idle => None,
            Self::Proposing { target_freq_hz, .. }
            | Self::AwaitingApproval { target_freq_hz, .. }
            | Self::TuningAfterAccept { target_freq_hz, .. }
            | Self::Probing { target_freq_hz, .. } => Some(*target_freq_hz),
        }
    }

    pub fn old_freq_hz(&self) -> Option<f64> {
        match self {
            Self::Idle => None,
            Self::Proposing { old_freq_hz, .. }
            | Self::AwaitingApproval { old_freq_hz, .. }
            | Self::TuningAfterAccept { old_freq_hz, .. }
            | Self::Probing { old_freq_hz, .. } => Some(*old_freq_hz),
        }
    }

    pub fn is_cross_band(&self) -> bool {
        match self {
            Self::Idle => false,
            Self::Proposing { is_cross_band, .. }
            | Self::AwaitingApproval { is_cross_band, .. }
            | Self::TuningAfterAccept { is_cross_band, .. }
            | Self::Probing { is_cross_band, .. } => *is_cross_band,
        }
    }

    pub fn reason(&self) -> Option<String> {
        let s = match self {
            Self::Idle => "",
            Self::Proposing { reason, .. }
            | Self::AwaitingApproval { reason, .. }
            | Self::TuningAfterAccept { reason, .. }
            | Self::Probing { reason, .. } => reason.as_str(),
        };
        if s.is_empty() {
            None
        } else {
            Some(s.to_owned())
        }
    }

    pub fn advisory(&self) -> Option<String> {
        match self {
            Self::Idle => None,
            Self::Proposing { advisory, .. }
            | Self::AwaitingApproval { advisory, .. }
            | Self::TuningAfterAccept { advisory, .. }
            | Self::Probing { advisory, .. } => advisory.clone(),
        }
    }

    pub fn remaining_sec(&self, now: MonoTime) -> f32 {
        let dl = match self {
            Self::Proposing { deadline, .. }
            | Self::AwaitingApproval { deadline, .. }
            | Self::TuningAfterAccept { deadline, .. }
            | Self::Probing { deadline, .. } => *deadline,
            Self::Idle => return 0.0,
        };
        if now >= dl {
            0.0
        } else {
            dl.saturating_duration_since(now).as_secs_f32()
        }
    }

    pub fn next_timer_deadline(&self) -> Option<MonoTime> {
        match self {
            Self::Idle => None,
            Self::TuningAfterAccept { deadline, .. } => Some(*deadline),
            Self::Proposing {
                next_retry_at,
                deadline,
                ..
            } => Some((*next_retry_at).min(*deadline)),
            Self::AwaitingApproval { deadline, .. } => Some(*deadline),
            Self::Probing {
                next_probe_at,
                deadline,
                ..
            } => Some(match next_probe_at {
                Some(p) => (*p).min(*deadline),
                None => *deadline,
            }),
        }
    }
}

/// Responder-side guard after committing on the initiator's `confirm`.
///
/// The responder commits as soon as it hears the initiator on the target frequency, but the
/// initiator only commits once it hears the responder's reply. If every reply is lost the
/// initiator rolls back alone. To keep the two stations together, the responder keeps the old
/// frequency until it hears the initiator's `commit` notice (or ordinary session traffic) on the
/// target; it re-probes with `confirm` meanwhile and rolls back itself if `deadline` passes.
#[derive(Debug, Clone)]
pub struct QsyCommitGuard {
    pub qid: u16,
    pub peer: String,
    pub old_freq_hz: f64,
    pub target_freq_hz: f64,
    pub old_narrow: bool,
    pub target_narrow: bool,
    pub fallback_sec: u16,
    pub advisory: Option<String>,
    pub next_probe_at: Option<MonoTime>,
    pub probes_sent: u8,
    pub deadline: MonoTime,
}

/// Callback event emitted by `OpenHFLinkEngine` on every coordinated QSY transition.
#[derive(Debug, Clone)]
pub struct QsyPhaseEvent {
    pub phase: String,
    pub qid: u16,
    pub peer: String,
    pub from_hz: f64,
    pub to_hz: f64,
    pub from_band: Option<String>,
    pub to_band: Option<String>,
    pub is_cross_band: bool,
    pub narrow: bool,
    pub fallback_sec: u16,
    pub requires_confirm: bool,
    pub advisory: Option<String>,
    pub reason: Option<String>,
}

impl QsyPhaseEvent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        phase: &str,
        qid: u16,
        peer: String,
        from_hz: f64,
        to_hz: f64,
        narrow: bool,
        fallback_sec: u16,
        requires_confirm: bool,
        advisory: Option<String>,
        reason: Option<String>,
    ) -> Self {
        let fb = freq_to_band_name(from_hz).map(str::to_owned);
        let tb = freq_to_band_name(to_hz).map(str::to_owned);
        let is_cross_band = fb != tb || fb.is_none();
        Self {
            phase: phase.to_owned(),
            qid,
            peer,
            from_hz,
            to_hz,
            from_band: fb,
            to_band: tb,
            is_cross_band,
            narrow,
            fallback_sec,
            requires_confirm,
            advisory,
            reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn band_classification_and_auto_bands_validation() {
        assert_eq!(freq_to_band_name(3_581_000.0), Some("80m"));
        assert_eq!(freq_to_band_name(7_088_000.0), Some("40m"));
        assert_eq!(freq_to_band_name(14_115_000.0), Some("20m"));
        assert_eq!(freq_to_band_name(50_200_000.0), Some("6m"));
        assert_eq!(freq_to_band_name(10_000_000.0), None);
        // 60m per ADIF (5.06-5.45 MHz), same as ohf-app's ADIF/GUI/TUI table.
        assert_eq!(freq_to_band_name(5_100_000.0), Some("60m"));
        assert_eq!(freq_to_band_name(5_480_000.0), None);

        let norm = normalize_auto_bands(&["20M".into(), "40m".into(), "20m".into()]).unwrap();
        assert_eq!(norm, vec!["20m".to_owned(), "40m".to_owned()]);
        assert!(normalize_auto_bands(&["2m".into()]).is_err());
    }

    #[test]
    fn qsy_req_and_ack_cbor_meta_roundtrip_and_bounds() {
        let req = QsyReqPayload {
            qid: 7,
            freq_hz: 14_120_000,
            fallback_sec: 15,
            narrow: false,
            reason: "off-calling".into(),
        };
        let meta = pack_qsy_req_meta(&req);
        let back = unpack_qsy_req_meta(&meta).unwrap();
        assert_eq!(back, req);

        // Out-of-band frequency rejected
        let bad_meta = vec![
            cbor_kv("qid", CborValue::Integer(1u64.into())),
            cbor_kv("freq_hz", CborValue::Integer(144_390_000u64.into())),
        ];
        assert!(unpack_qsy_req_meta(&bad_meta).is_err());

        // Omitted fallback_sec defaults to QSY_DEFAULT_FALLBACK_SEC (30 s for 500 Hz safety margin).
        assert_eq!(QSY_DEFAULT_FALLBACK_SEC, 30);
        let default_fb_meta = vec![
            cbor_kv("qid", CborValue::Integer(2u64.into())),
            cbor_kv("freq_hz", CborValue::Integer(7_057_000u64.into())),
        ];
        assert_eq!(unpack_qsy_req_meta(&default_fb_meta).unwrap().fallback_sec, 30);

        // QSY_ACK stages round-trip
        for (stage, ok, reason) in [
            (QsyAckStage::Accept, true, ""),
            (QsyAckStage::Confirm, true, ""),
            (QsyAckStage::Commit, true, ""),
            (QsyAckStage::Reject, false, "cross_band_denied"),
        ] {
            let ack = QsyAckPayload {
                qid: 7,
                ok,
                stage,
                freq_hz: 14_120_000,
                reason: reason.into(),
            };
            let m = pack_qsy_ack_meta(&ack);
            assert_eq!(unpack_qsy_ack_meta(&m).unwrap(), ack);
        }
    }

    #[test]
    fn qsy_proposal_timing_scales_for_narrow_control_gears() {
        assert_eq!(qsy_proposal_timing(GearId::G1), (4.0, 12.0));
        assert_eq!(qsy_proposal_timing(GearId::G2), (4.0, 12.0));
        // N1: M9IAN/GM0DYU needed ~21.2 s for 2×5.54 s QSY_REQ + turnaround + 5.54 s QSY_ACK.
        for g in [GearId::N1, GearId::N2, GearId::N3] {
            let (retry, timeout) = qsy_proposal_timing(g);
            assert!(retry >= 8.0 && timeout >= 28.0, "{g:?}: ({retry}, {timeout})");
        }
        let (g0_retry, g0_timeout) = qsy_proposal_timing(GearId::G0);
        assert!(g0_retry >= 12.0 && g0_timeout >= 38.0);
    }
}
