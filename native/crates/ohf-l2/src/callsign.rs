//! Compact 8-byte amateur callsign+SSID addressing & 47 CFR § 97.119 Station ID tracking.
//!
//! Direct bit-exact port of `modem/open_hf_l2/callsign.py`.

use std::fmt;
use crate::clock::MonoTime;

use thiserror::Error;

const ALPHABET: &[u8] = b" 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/";
const BASE: u64 = 38;
pub const CALLSIGN_MAX_CHARS: usize = 11;

pub const ANYCAST_DESTINATIONS: &[&str] = &["CQ", "APRS", "IGATE", "BEACON", "ALL", "QST"];

#[derive(Debug, Error)]
pub enum CallsignError {
    #[error("invalid callsign '{0}' (must be 1..={CALLSIGN_MAX_CHARS} chars in [0-9A-Z/])")]
    InvalidCallsign(String),
    #[error("invalid SSID {0} (must be 0..=15)")]
    InvalidSsid(u8),
    #[error("local station callsign cannot be CQ or broadcast: '{0}'")]
    BroadcastLocalStation(String),
    #[error("expected {expected} bytes for callsign, got {actual}")]
    BadLength { expected: usize, actual: usize },
    #[error("callsign '{0}' exceeds 8-char legacy 6-byte limit")]
    Exceeds6ByteLimit(String),
}

fn char_to_val(ch: u8) -> Option<u64> {
    ALPHABET.iter().position(|&c| c == ch).map(|i| i as u64)
}

pub fn is_anycast_dest(s: &str) -> bool {
    ANYCAST_DESTINATIONS.contains(&s)
}

/// Compact amateur callsign + SSID address (up to 11 base-38 chars + SSID `0..=15`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CallsignAddress {
    pub callsign: String,
    pub ssid: u8,
    pub broadcast: bool,
}

impl CallsignAddress {
    pub fn new(callsign: &str, ssid: u8, broadcast: bool) -> Result<Self, CallsignError> {
        let c = callsign.trim().to_ascii_uppercase();
        if c.is_empty() || c.len() > CALLSIGN_MAX_CHARS {
            return Err(CallsignError::InvalidCallsign(callsign.to_owned()));
        }
        for &b in c.as_bytes() {
            if b == b' ' || char_to_val(b).is_none() {
                return Err(CallsignError::InvalidCallsign(callsign.to_owned()));
            }
        }
        if ssid > 15 {
            return Err(CallsignError::InvalidSsid(ssid));
        }
        Ok(Self {
            callsign: c,
            ssid,
            broadcast,
        })
    }

    /// Parse `'NT7S'`, `'NT7S-7'`, `'VP2E/W1AB/P-15'`, `'CQ'`, `'APRS'`, `'IGATE'`, or `'#TALKGROUP'`.
    pub fn parse(text: &str) -> Result<Self, CallsignError> {
        let s = text.trim().to_ascii_uppercase();
        if let Some(grp) = s.strip_prefix('#') {
            return Self::new(grp.trim(), 0, true);
        }
        if is_anycast_dest(&s) {
            return Self::new(&s, 0, true);
        }
        if let Some(base) = s.strip_suffix("-0") {
            if is_anycast_dest(base) {
                return Self::new(base, 0, true);
            }
        }
        if let Some((base, ssid_s)) = s.rsplit_once('-') {
            let ssid_val: u32 = ssid_s
                .parse()
                .map_err(|_| CallsignError::InvalidCallsign(text.to_owned()))?;
            if ssid_val > 15 {
                return Err(CallsignError::InvalidSsid(ssid_val.min(255) as u8));
            }
            return Self::new(base, ssid_val as u8, false);
        }
        Self::new(&s, 0, false)
    }

    pub fn format_call(&self) -> String {
        if self.broadcast && is_anycast_dest(&self.callsign) && self.ssid == 0 {
            return self.callsign.clone();
        }
        if self.broadcast && self.ssid == 0 {
            return format!("#{}", self.callsign);
        }
        if self.ssid > 0 {
            format!("{}-{}", self.callsign, self.ssid)
        } else {
            self.callsign.clone()
        }
    }
}

impl fmt::Display for CallsignAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_call())
    }
}

/// Pack `CallsignAddress` into exact 8 big-endian bytes (L2 Wire v2).
pub fn pack_callsign_8b(addr: &CallsignAddress) -> [u8; 8] {
    let bytes = addr.callsign.as_bytes();
    let mut val: u64 = 0;
    for i in 0..CALLSIGN_MAX_CHARS {
        let ch = if i < bytes.len() { bytes[i] } else { b' ' };
        val = val * BASE + char_to_val(ch).unwrap_or(0);
    }
    let flags: u64 = if addr.broadcast { 0x01 } else { 0x00 };
    let word = (val << 6) | (((addr.ssid & 0x0F) as u64) << 2) | (flags & 0x03);
    word.to_be_bytes()
}

/// Unpack 8 big-endian bytes into `CallsignAddress` (L2 Wire v2).
pub fn unpack_callsign_8b(raw: &[u8]) -> Result<CallsignAddress, CallsignError> {
    if raw.len() != 8 {
        return Err(CallsignError::BadLength {
            expected: 8,
            actual: raw.len(),
        });
    }
    let arr: [u8; 8] = raw.try_into().unwrap();
    let word = u64::from_be_bytes(arr);
    let flags = (word & 0x03) as u8;
    let ssid = ((word >> 2) & 0x0F) as u8;
    let mut val = word >> 6;
    let mut chars = [b' '; CALLSIGN_MAX_CHARS];
    for i in (0..CALLSIGN_MAX_CHARS).rev() {
        let rem = (val % BASE) as usize;
        val /= BASE;
        chars[i] = ALPHABET[rem];
    }
    let call_s = std::str::from_utf8(&chars).unwrap_or("").trim();
    let call = if call_s.is_empty() { "CQ" } else { call_s };
    CallsignAddress::new(call, ssid, (flags & 0x01) != 0)
}

/// Legacy 6-byte packer (up to 8 chars + SSID `0..=15`).
pub fn pack_callsign_6b(addr: &CallsignAddress) -> Result<[u8; 6], CallsignError> {
    if addr.callsign.len() > 8 {
        return Err(CallsignError::Exceeds6ByteLimit(addr.callsign.clone()));
    }
    let bytes = addr.callsign.as_bytes();
    let mut val: u64 = 0;
    for i in 0..8 {
        let ch = if i < bytes.len() { bytes[i] } else { b' ' };
        val = val * BASE + char_to_val(ch).unwrap_or(0);
    }
    let flags: u64 = if addr.broadcast { 0x01 } else { 0x00 };
    let word = (val << 6) | (((addr.ssid & 0x0F) as u64) << 2) | (flags & 0x03);
    let b8 = word.to_be_bytes();
    Ok([b8[2], b8[3], b8[4], b8[5], b8[6], b8[7]])
}

/// Legacy 6-byte unpacker.
pub fn unpack_callsign_6b(raw: &[u8]) -> Result<CallsignAddress, CallsignError> {
    if raw.len() != 6 {
        return Err(CallsignError::BadLength {
            expected: 6,
            actual: raw.len(),
        });
    }
    let b8 = [0, 0, raw[0], raw[1], raw[2], raw[3], raw[4], raw[5]];
    let word = u64::from_be_bytes(b8);
    let flags = (word & 0x03) as u8;
    let ssid = ((word >> 2) & 0x0F) as u8;
    let mut val = word >> 6;
    let mut chars = [b' '; 8];
    for i in (0..8).rev() {
        let rem = (val % BASE) as usize;
        val /= BASE;
        chars[i] = ALPHABET[rem];
    }
    let call_s = std::str::from_utf8(&chars).unwrap_or("").trim();
    let call = if call_s.is_empty() { "CQ" } else { call_s };
    CallsignAddress::new(call, ssid, (flags & 0x01) != 0)
}

/// Central 47 CFR § 97.119 Station Identification compliance tracker.
#[derive(Debug, Clone)]
pub struct StationIdTracker {
    pub address: CallsignAddress,
    pub max_interval_sec: f64,
    pub last_id_monotonic: Option<MonoTime>,
    pub last_tx_monotonic: Option<MonoTime>,
    pub tx_since_last_id: bool,
    pub id_count: u64,
}

impl StationIdTracker {
    pub fn new(callsign: &str, max_interval_sec: f64) -> Result<Self, CallsignError> {
        let address = CallsignAddress::parse(callsign)?;
        if address.broadcast || address.callsign == "CQ" {
            return Err(CallsignError::BroadcastLocalStation(callsign.to_owned()));
        }
        Ok(Self {
            address,
            max_interval_sec,
            last_id_monotonic: None,
            last_tx_monotonic: None,
            tx_since_last_id: false,
            id_count: 0,
        })
    }

    pub fn record_tx(&mut self, now: MonoTime, included_explicit_id: bool) {
        self.last_tx_monotonic = Some(now);
        if included_explicit_id {
            self.last_id_monotonic = Some(now);
            self.tx_since_last_id = false;
            self.id_count += 1;
        } else {
            if self.last_id_monotonic.is_none() {
                self.last_id_monotonic = Some(now);
            }
            self.tx_since_last_id = true;
        }
    }

    pub fn record_id_sent(&mut self, now: MonoTime) {
        self.last_id_monotonic = Some(now);
        self.tx_since_last_id = false;
        self.id_count += 1;
    }

    /// Clear any pending periodic/EOT station-ID debt without claiming an explicit ID was sent
    /// (used when a session ends via ABORT or timeout so an idle modem never keys up minutes later).
    pub fn clear_pending_id(&mut self) {
        self.tx_since_last_id = false;
    }

    pub fn id_due_periodic(&self, now: MonoTime) -> bool {
        if !self.tx_since_last_id {
            return false;
        }
        match self.last_id_monotonic {
            Some(last) => now.saturating_duration_since(last).as_secs_f64() >= self.max_interval_sec,
            None => false,
        }
    }

    pub fn id_due_eot(&self) -> bool {
        self.tx_since_last_id
    }

    pub fn seconds_until_id_due(&self, now: MonoTime) -> f64 {
        if !self.tx_since_last_id {
            return self.max_interval_sec;
        }
        match self.last_id_monotonic {
            Some(last) => {
                (self.max_interval_sec - now.saturating_duration_since(last).as_secs_f64()).max(0.0)
            }
            None => self.max_interval_sec,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn callsign_parse_talkgroups_anycast_and_6b_limits() {
        let tg = CallsignAddress::parse("#pota").unwrap();
        assert!(tg.broadcast);
        assert_eq!(tg.format_call(), "#POTA");
        assert_eq!(unpack_callsign_8b(&pack_callsign_8b(&tg)).unwrap(), tg);

        let long_cs = CallsignAddress::parse("VP2E/W1AB/P-15").unwrap();
        assert_eq!(long_cs.ssid, 15);
        assert!(pack_callsign_6b(&long_cs).is_err());
        assert_eq!(
            unpack_callsign_8b(&pack_callsign_8b(&long_cs)).unwrap(),
            long_cs
        );

        let short_cs = CallsignAddress::parse("NT7S-7").unwrap();
        let p6 = pack_callsign_6b(&short_cs).unwrap();
        assert_eq!(unpack_callsign_6b(&p6).unwrap(), short_cs);
    }

    #[test]
    fn station_id_tracker_enforces_periodic_and_eot_rules() {
        let mut tr = StationIdTracker::new("NT7S", 540.0).unwrap();
        let t0 = MonoTime::from_secs_f64(86_400.0);
        assert!(!tr.id_due_eot());
        assert!(!tr.id_due_periodic(t0));

        tr.record_tx(t0, false);
        assert!(tr.id_due_eot());
        assert!(!tr.id_due_periodic(t0 + Duration::from_secs(100)));
        assert!(tr.id_due_periodic(t0 + Duration::from_secs(541)));

        tr.record_id_sent(t0 + Duration::from_secs(541));
        assert!(!tr.id_due_eot());
        assert!(!tr.id_due_periodic(t0 + Duration::from_secs(1000)));
        assert_eq!(tr.id_count, 1);
    }
}
