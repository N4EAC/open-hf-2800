//! Shared-channel MAC (Virtual Carrier Sense NAV + CSMA/CA contention backoff),
//! `#TALKGROUP` normalization, and attended-only 1-hop skip-zone relay framing.

use std::time::Duration;

use ciborium::Value as CborValue;
use ohf_phy::BurstHeader;

use crate::callsign::{is_anycast_dest, CallsignAddress, CallsignError};
use crate::cbor::{
    cbor_as_bytes, cbor_as_i64, cbor_as_str, cbor_dumps, cbor_kv, cbor_loads, cbor_map_get,
    CodecError,
};
use crate::clock::MonoTime;
use crate::frames::FrameType;

/// Hard upper bound on any single NAV reservation (prevents malformed-header DoS).
pub const MAX_NAV_SEC: f64 = 8.0;
/// Quiet guard interval (DIFS) after physical BUSY + NAV clear before CSMA/CA backoff counts down.
pub const CSMA_DIFS_SEC: f64 = 0.25;
/// Contention slot duration for CSMA/CA random backoff.
pub const CSMA_SLOT_SEC: f64 = 0.25;
/// Initial CSMA/CA contention window (slots): `0..4` -> `0.25..1.00 s` including DIFS.
pub const CSMA_CW_MIN: u32 = 4;
/// Maximum CSMA/CA contention window (slots): `0..16` -> `0.25..4.00 s` including DIFS.
pub const CSMA_CW_MAX: u32 = 16;

/// Attended-only 1-hop skip-zone auto-relay backoff bounds (seconds).
pub const RELAY_BACKOFF_MIN_SEC: f64 = 1.2;
pub const RELAY_BACKOFF_SPAN_SEC: f64 = 1.6;
/// Minimum spacing between automatic 1-hop relays (rate limiter).
pub const RELAY_MIN_INTERVAL_SEC: f64 = 8.0;
/// Deduplication TTL for `(orig, seq, group)` roundtable & relay frames.
pub const RELAY_DEDUP_TTL_SEC: f64 = 180.0;
/// Maximum payload bytes carried inside a 1-hop relay envelope.
pub const MAX_RELAY_PAYLOAD_BYTES: usize = 2048;

/// Normalize and validate a `#TALKGROUP` name (uppercase, leading `#`, 1..=11 chars in `[0-9A-Z/]`).
pub fn normalize_talkgroup(raw: &str) -> Result<String, CallsignError> {
    let trimmed = raw.trim().to_ascii_uppercase();
    let stripped = trimmed.strip_prefix('#').unwrap_or(&trimmed).trim();
    if stripped.is_empty() || is_anycast_dest(stripped) {
        return Err(CallsignError::InvalidCallsign(raw.to_owned()));
    }
    let addr = CallsignAddress::parse(&format!("#{stripped}"))?;
    if !addr.broadcast {
        return Err(CallsignError::InvalidCallsign(raw.to_owned()));
    }
    Ok(addr.format_call())
}

/// Estimate total RF burst duration (seconds) from a decoded L1 `BurstHeader`.
pub fn estimate_burst_airtime_sec(hdr: &BurstHeader) -> f64 {
    if hdr.narrow_mode || hdr.gear_id.is_narrow() {
        // Narrow 500 Hz mode: 400 baud, ~2.66 s header+preamble, ~1.2 s per payload block (half for RV1/RV2)
        let base = 2.66;
        if hdr.is_beacon || hdr.n_payload_blocks == 0 {
            return base;
        }
        let blk_sec = if hdr.rv == 1 || hdr.rv == 2 { 0.65 } else { 1.25 };
        (base + (hdr.n_payload_blocks as f64) * blk_sec).min(20.0)
    } else {
        // Wide 2.4 kHz mode: 2400 baud, ~0.45 s header+preamble, ~0.16 s per payload block
        let base = 0.45;
        if hdr.is_beacon || hdr.n_payload_blocks == 0 {
            return base;
        }
        let blk_sec = if hdr.rv == 1 || hdr.rv == 2 { 0.085 } else { 0.165 };
        (base + (hdr.n_payload_blocks as f64) * blk_sec).min(15.0)
    }
}

/// Compute a Virtual Carrier Sense (NAV) turnaround reservation after overhearing a third-party
/// burst that expects an immediate reply from a peer who may be hidden in our skip zone.
///
/// Never sets NAV for frames addressed to us or transmitted by our active connected peer.
pub fn nav_reservation_for_overheard(
    ftype: Option<FrameType>,
    hdr: &BurstHeader,
    ack_req: bool,
    addressed_to_us: bool,
    from_our_peer: bool,
) -> Option<(f64, String)> {
    if addressed_to_us || from_our_peer || hdr.is_beacon {
        return None;
    }
    let narrow = hdr.narrow_mode || hdr.gear_id.is_narrow();
    let call = if hdr.callsign.is_empty() {
        "PEER"
    } else {
        hdr.callsign.as_str()
    };
    let (dur, tag): (f64, &str) = match ftype {
        Some(FrameType::Connect) => (if narrow { 4.0 } else { 2.5 }, "CONNECT"),
        Some(FrameType::Data | FrameType::DataBurst) => (if narrow { 3.5 } else { 2.0 }, "DATA"),
        Some(FrameType::Dgram) if ack_req => (if narrow { 3.5 } else { 2.0 }, "DGRAM+ACK"),
        Some(FrameType::Sack) => (if narrow { 2.5 } else { 1.5 }, "SACK"),
        Some(FrameType::QsyReq | FrameType::QsyAck) => (if narrow { 3.0 } else { 2.0 }, "QSY"),
        None => (if narrow { 3.0 } else { 2.0 }, "HDR"),
        _ => return None,
    };
    Some((dur.min(MAX_NAV_SEC), format!("{call} {tag}")))
}

/// Shared-channel MAC state (Virtual Carrier Sense NAV + CSMA/CA contention backoff).
#[derive(Debug, Clone)]
pub struct SharedChannelMac {
    nav_until: Option<MonoTime>,
    nav_source: Option<String>,
    csma_backoff_until: Option<MonoTime>,
    csma_cw: u32,
    csma_was_deferred: bool,
}

impl Default for SharedChannelMac {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedChannelMac {
    pub fn new() -> Self {
        Self {
            nav_until: None,
            nav_source: None,
            csma_backoff_until: None,
            csma_cw: CSMA_CW_MIN,
            csma_was_deferred: false,
        }
    }

    /// Extend NAV to at least `now + dur_sec` (clamped to `MAX_NAV_SEC`).
    pub fn set_nav(&mut self, now: MonoTime, dur_sec: f64, source: impl Into<String>) {
        let clamped = dur_sec.clamp(0.0, MAX_NAV_SEC);
        if clamped <= 0.0 {
            return;
        }
        let target = now + Duration::from_secs_f64(clamped);
        let should_update = self.nav_until.is_none_or(|cur| target > cur);
        if should_update {
            self.nav_until = Some(target);
            self.nav_source = Some(source.into());
        }
    }

    pub fn clear_nav(&mut self) {
        self.nav_until = None;
        self.nav_source = None;
    }

    /// Reset NAV and CSMA/CA state (e.g. on QSY >= 100 Hz).
    pub fn reset_on_qsy(&mut self) {
        self.clear_nav();
        self.csma_backoff_until = None;
        self.csma_cw = CSMA_CW_MIN;
        self.csma_was_deferred = false;
    }

    /// Remaining NAV reservation in seconds (`0.0` if expired).
    pub fn nav_remaining_sec(&self, now: MonoTime) -> f64 {
        match self.nav_until {
            Some(until) if until > now => until.saturating_duration_since(now).as_secs_f64(),
            _ => 0.0,
        }
    }

    pub fn is_nav_active(&self, now: MonoTime) -> bool {
        self.nav_remaining_sec(now) > 0.0
    }

    pub fn nav_source(&self, now: MonoTime) -> Option<&str> {
        if self.is_nav_active(now) {
            self.nav_source.as_deref()
        } else {
            None
        }
    }

    pub fn nav_until(&self) -> Option<MonoTime> {
        self.nav_until
    }

    pub fn csma_backoff_until(&self) -> Option<MonoTime> {
        self.csma_backoff_until
    }

    /// Remaining CSMA/CA contention backoff in seconds (`0.0` if ready).
    pub fn csma_remaining_sec(&self, now: MonoTime) -> f64 {
        match self.csma_backoff_until {
            Some(until) if until > now => until.saturating_duration_since(now).as_secs_f64(),
            _ => 0.0,
        }
    }

    /// Record that a shared-channel TX could not fire immediately because the channel or NAV was busy.
    pub fn note_deferred(&mut self) {
        self.csma_was_deferred = true;
        self.csma_backoff_until = None;
    }

    /// Evaluate CSMA/CA readiness for a shared-channel TX (`DGRAM` / broadcast / bulletin / unsolicited `CONNECT`).
    ///
    /// - When `channel_or_nav_busy` is true: marks deferred, clears any running countdown, returns `false`.
    /// - When the channel clears after a deferral: arms `DIFS + random(0..cw) * SLOT` and doubles `cw`
    ///   (up to `CSMA_CW_MAX`), returning `false` until the countdown expires.
    /// - Returns `true` when both the channel/NAV and any contention backoff are clear.
    pub fn poll_csma_ready(
        &mut self,
        now: MonoTime,
        channel_or_nav_busy: bool,
        rng_u32: u32,
    ) -> bool {
        if channel_or_nav_busy {
            self.csma_was_deferred = true;
            self.csma_backoff_until = None;
            return false;
        }
        if self.csma_was_deferred {
            let cw = self.csma_cw.clamp(CSMA_CW_MIN, CSMA_CW_MAX);
            let slot = rng_u32 % cw;
            let delay = CSMA_DIFS_SEC + (slot as f64) * CSMA_SLOT_SEC;
            self.csma_backoff_until = Some(now + Duration::from_secs_f64(delay));
            self.csma_cw = (cw.saturating_mul(2)).min(CSMA_CW_MAX);
            self.csma_was_deferred = false;
            return false;
        }
        if let Some(until) = self.csma_backoff_until {
            if now < until {
                return false;
            }
            self.csma_backoff_until = None;
        }
        true
    }

    /// Reset contention window after a shared-channel TX transmits cleanly.
    pub fn on_shared_tx_completed(&mut self) {
        self.csma_cw = CSMA_CW_MIN;
        self.csma_was_deferred = false;
        self.csma_backoff_until = None;
    }
}

/// Compact CBOR payload carried inside `FrameType::Dgram` on `StreamId::Relay (14)`.
///
/// The transmitting relay station puts its *own* callsign in the L1/L2 `src` header
/// (§ 97.119 station ID compliance) and preserves the original author + sequence number
/// inside this envelope with `hop = 1`. Receivers never re-relay `StreamId::Relay`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayEnvelope {
    pub orig: String,
    pub seq: u16,
    pub hop: u8,
    pub stream_id: u8,
    pub payload: Vec<u8>,
}

pub fn pack_relay_envelope(env: &RelayEnvelope) -> Result<Vec<u8>, CodecError> {
    if env.hop == 0 || env.hop > 1 {
        return Err(CodecError::CborDecode(format!(
            "relay hop count must be 1, got {}",
            env.hop
        )));
    }
    if env.orig.trim().is_empty() || env.payload.len() > MAX_RELAY_PAYLOAD_BYTES {
        return Err(CodecError::CborDecode(
            "invalid relay originator or oversized payload".into(),
        ));
    }
    let map = CborValue::Map(vec![
        cbor_kv("v", CborValue::Integer(1.into())),
        cbor_kv("orig", CborValue::Text(env.orig.trim().to_ascii_uppercase())),
        cbor_kv("seq", CborValue::Integer((env.seq as u64).into())),
        cbor_kv("hop", CborValue::Integer((env.hop as u64).into())),
        cbor_kv("sid", CborValue::Integer((env.stream_id as u64).into())),
        cbor_kv("data", CborValue::Bytes(env.payload.clone())),
    ]);
    cbor_dumps(&map)
}

pub fn unpack_relay_envelope(raw: &[u8]) -> Result<RelayEnvelope, CodecError> {
    let val = cbor_loads(raw)?;
    let CborValue::Map(entries) = val else {
        return Err(CodecError::CborDecode("relay body must be a CBOR map".into()));
    };
    let v = cbor_map_get(&entries, "v").and_then(cbor_as_i64).unwrap_or(0);
    if v != 1 {
        return Err(CodecError::CborDecode(format!(
            "unsupported relay envelope version {v}"
        )));
    }
    let orig = cbor_map_get(&entries, "orig")
        .and_then(cbor_as_str)
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CodecError::CborDecode("relay envelope missing orig".into()))?;
    // Validate orig callsign syntax
    let _ = CallsignAddress::parse(&orig)
        .map_err(|_| CodecError::CborDecode(format!("invalid relay orig callsign {orig:?}")))?;
    let seq = cbor_map_get(&entries, "seq")
        .and_then(cbor_as_i64)
        .and_then(|n| u16::try_from(n).ok())
        .ok_or_else(|| CodecError::CborDecode("relay envelope invalid seq".into()))?;
    let hop = cbor_map_get(&entries, "hop")
        .and_then(cbor_as_i64)
        .and_then(|n| u8::try_from(n).ok())
        .filter(|&h| h == 1)
        .ok_or_else(|| CodecError::CborDecode("relay envelope hop must be 1".into()))?;
    let stream_id = cbor_map_get(&entries, "sid")
        .and_then(cbor_as_i64)
        .and_then(|n| u8::try_from(n).ok())
        .unwrap_or(ohf_proto::StreamId::Chat as u8);
    let payload = cbor_map_get(&entries, "data")
        .and_then(cbor_as_bytes)
        .ok_or_else(|| CodecError::CborDecode("relay envelope missing data".into()))?
        .to_vec();
    if payload.len() > MAX_RELAY_PAYLOAD_BYTES {
        return Err(CodecError::CborDecode(format!(
            "relay payload {} bytes exceeds {MAX_RELAY_PAYLOAD_BYTES}",
            payload.len()
        )));
    }
    Ok(RelayEnvelope {
        orig,
        seq,
        hop,
        stream_id,
        payload,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_proto::GearId;

    fn sample_hdr(call: &str, gear: GearId, narrow: bool) -> BurstHeader {
        BurstHeader {
            gear_id: gear,
            narrow_mode: narrow,
            n_payload_blocks: 2,
            payload_len: 120,
            callsign: call.to_owned(),
            seq_num: 1,
            version: 2,
            rv: 0,
            is_beacon: false,
            beacon: None,
        }
    }

    #[test]
    fn talkgroup_normalization_enforces_hash_and_rejects_anycast() {
        assert_eq!(normalize_talkgroup("pnwnet").unwrap(), "#PNWNET");
        assert_eq!(normalize_talkgroup(" #EmComm ").unwrap(), "#EMCOMM");
        assert!(normalize_talkgroup("CQ").is_err());
        assert!(normalize_talkgroup("#ALL").is_err());
        assert!(normalize_talkgroup("").is_err());
        assert!(normalize_talkgroup("#WAYTOOLONGTALKGROUPNAME").is_err());
    }

    #[test]
    fn nav_defers_third_party_exchanges_but_never_our_own_peer() {
        let hdr_w = sample_hdr("W7AW", GearId::G4, false);
        let hdr_n = sample_hdr("W7AW", GearId::N1, true);

        // Third-party DATA reserves turnaround window for hidden peer's SACK
        let (dur_w, src_w) =
            nav_reservation_for_overheard(Some(FrameType::Data), &hdr_w, false, false, false)
                .unwrap();
        assert!((dur_w - 2.0).abs() < 1e-6);
        assert!(src_w.contains("W7AW") && src_w.contains("DATA"));

        let (dur_n, _) =
            nav_reservation_for_overheard(Some(FrameType::Connect), &hdr_n, false, false, false)
                .unwrap();
        assert!((dur_n - 4.0).abs() < 1e-6);

        // Plain broadcast DGRAM without ack_req does not reserve a reply window
        assert!(nav_reservation_for_overheard(
            Some(FrameType::Dgram),
            &hdr_w,
            false,
            false,
            false
        )
        .is_none());
        // DGRAM with ack_req does reserve
        assert!(nav_reservation_for_overheard(
            Some(FrameType::Dgram),
            &hdr_w,
            true,
            false,
            false
        )
        .is_some());

        // Addressed to us or from our active connected peer: NEVER reserve NAV
        assert!(nav_reservation_for_overheard(
            Some(FrameType::Data),
            &hdr_w,
            false,
            true,
            false
        )
        .is_none());
        assert!(nav_reservation_for_overheard(
            Some(FrameType::Data),
            &hdr_w,
            false,
            false,
            true
        )
        .is_none());
    }

    #[test]
    fn csma_ca_backs_off_after_busy_or_nav_and_doubles_cw() {
        let mut mac = SharedChannelMac::new();
        let t0 = MonoTime::from_secs_f64(100.0);

        // Clean channel with no prior deferral transmits immediately
        assert!(mac.poll_csma_ready(t0, false, 3));

        // Channel becomes busy -> defers
        assert!(!mac.poll_csma_ready(t0, true, 0));

        // Channel clears -> arms DIFS + slot * SLOT (slot = 2 % 4 = 2 -> 0.25 + 0.50 = 0.75s)
        let t1 = t0 + Duration::from_secs(1);
        assert!(!mac.poll_csma_ready(t1, false, 2));
        assert!((mac.csma_remaining_sec(t1) - 0.75).abs() < 1e-6);

        // Still backing off at +0.50s
        assert!(!mac.poll_csma_ready(t1 + Duration::from_millis(500), false, 0));

        // Ready at +0.75s
        assert!(mac.poll_csma_ready(t1 + Duration::from_millis(750), false, 0));

        // Completing TX resets contention window back to CSMA_CW_MIN
        mac.on_shared_tx_completed();
        assert_eq!(mac.csma_cw, CSMA_CW_MIN);
    }

    #[test]
    fn relay_envelope_roundtrips_and_enforces_single_hop() {
        let env = RelayEnvelope {
            orig: "W7AW".into(),
            seq: 4242,
            hop: 1,
            stream_id: ohf_proto::StreamId::Chat as u8,
            payload: b"Check in from Seattle".to_vec(),
        };
        let bytes = pack_relay_envelope(&env).unwrap();
        let dec = unpack_relay_envelope(&bytes).unwrap();
        assert_eq!(dec, env);

        // Hop != 1 must be rejected on pack and unpack
        let mut bad = env.clone();
        bad.hop = 2;
        assert!(pack_relay_envelope(&bad).is_err());
    }
}
