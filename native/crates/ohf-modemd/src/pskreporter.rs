//! Opt-in PSKReporter (UDP IPFIX, RFC 5101) reception reporter for `ohf-modemd`.
//!
//! Pure IPFIX encoding, spot filtering, and `(base_call, band)` deduplication are kept
//! separate from UDP I/O so they can be unit-tested completely offline. Reporting is
//! strictly opt-in (`enabled = false` by default); when disabled no thread is spawned
//! and no socket is opened.

use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ohf_l2::engine::NARROW_SNR_OFFSET_DB;
use ohf_proto::amateur_band_for_freq_hz;
use serde_json::{json, Map as JsonMap, Value as JsonValue};

/// Optional structured telemetry callback receiving `kind = "pskreporter"` JSONL field maps.
pub type PskEventSink = Arc<dyn Fn(JsonMap<String, JsonValue>) + Send + Sync>;

/// Cap on per-flush callsign list recorded in `pskreporter` JSONL telemetry events.
const MAX_LOGGED_FLUSH_CALLS: usize = 32;

pub use ohf_proto::pskreporter::{
    extract_base_call, is_valid_callsign, normalize_grid, normalized_station_callsign,
    sanitize_text_field, udp_backend_blocks_live_reporting, DEFAULT_HOST, DEFAULT_PORT,
};
pub const DEFAULT_MODE: &str = "OHF2800";

/// IPFIX protocol version (RFC 5101).
pub const IPFIX_VERSION: u16 = 0x000A;
/// IPFIX Set ID for Template Sets (RFC 5101).
pub const IPFIX_SET_ID_TEMPLATE: u16 = 0x0002;
/// IPFIX Set ID for Options Template Sets (RFC 5101).
pub const IPFIX_SET_ID_OPTIONS_TEMPLATE: u16 = 0x0003;
/// PSKReporter IANA Private Enterprise Number (30351 = 0x0000_768F).
pub const PSKREPORTER_PEN: u32 = 30351;

/// Distinct template link IDs for open-hf-2800 (deliberately distinct from
/// pskdev's `0x9992`/`0x9993`/`0x999F` and WSJT-X's `0x50e2`/`0x50e3`).
pub const RECEIVER_TEMPLATE_ID: u16 = 0x9A92;
pub const SENDER_TEMPLATE_ID: u16 = 0x9A93;

const IE_SENDER_CALLSIGN: u16 = 0x8001; // 30351.1, varlen string
const IE_RECEIVER_CALLSIGN: u16 = 0x8002; // 30351.2, varlen string
const IE_SENDER_LOCATOR: u16 = 0x8003; // 30351.3, varlen string
const IE_RECEIVER_LOCATOR: u16 = 0x8004; // 30351.4, varlen string
const IE_FREQUENCY: u16 = 0x8005; // 30351.5, 5-byte unsigned int (Hz)
const IE_SNR: u16 = 0x8006; // 30351.6, 1-byte signed int (dB)
const IE_DECODER_SOFTWARE: u16 = 0x8008; // 30351.8, varlen string
const IE_ANTENNA_INFO: u16 = 0x8009; // 30351.9, varlen string
const IE_MODE: u16 = 0x800A; // 30351.10, varlen string
const IE_INFO_SOURCE: u16 = 0x800B; // 30351.11, 1-byte int
const IE_RIG_INFO: u16 = 0x800D; // 30351.13, varlen string
const IE_FLOW_START_SECONDS: u16 = 0x0096; // 150 (IANA), 4-byte uint32

const VARLEN_FIELD_LENGTH: u16 = 0xFFFF;
/// PSKReporter caps variable-length string fields at 254 bytes (`0xFF` is RFC 5101 extended length).
pub const MAX_STRING_BYTES: usize = 254;
/// Automatically extracted reception report (`informationSource = 1`).
pub const INFO_SOURCE_AUTOMATIC: u8 = 0x01;

/// Safe UDP payload ceiling to avoid IP fragmentation while fitting dozens of spots.
pub const MAX_DATAGRAM_BYTES: usize = 1400;

/// Minimum interval between reports for the same `(base_call, band)`.
pub const DEDUPE_MIN_INTERVAL: Duration = Duration::from_secs(300);
/// Re-report interval when `(base_call, band)` has unchanged frequency and mode.
pub const DEDUPE_UNCHANGED_INTERVAL: Duration = Duration::from_secs(3600);
/// Same-band frequency delta (Hz) treated as a change eligible after the 5-minute minimum.
pub const DEDUPE_FREQ_CHANGE_HZ: u64 = 500;
const DEDUPE_PRUNE_AGE: Duration = Duration::from_secs(7200);

/// Base datagram flush interval (5 minutes) plus random 0..=60 s jitter from reporter start.
pub const SEND_INTERVAL_BASE: Duration = Duration::from_secs(300);
pub const SEND_JITTER_MAX_SECS: u64 = 60;

/// Templates are included in the first 3 datagrams and at least once per hour thereafter.
pub const INITIAL_TEMPLATE_PACKETS: u64 = 3;
pub const TEMPLATE_REFRESH_INTERVAL: Duration = Duration::from_secs(3600);

/// Bounded channel capacity between `EngineCallbacks` and the reporter thread.
pub const CHANNEL_CAPACITY: usize = 256;

/// Max overflow datagrams sent in a single flush cycle to prevent spin loops.
const MAX_OVERFLOW_PACKETS_PER_FLUSH: usize = 16;

/// Minimum plausible RF frequency (100 kHz, safely below 2200m at 135.7 kHz).
/// Rejects bogus audio-baseband values (e.g. 1500 Hz) if dial frequency was misreported.
const MIN_RF_FREQ_HZ: f64 = 100_000.0;

/// Maximum pending unique `(base_call, band)` spots retained while offline / awaiting flush.
pub const PENDING_MAX_ENTRIES: usize = 512;
/// Maximum age for an unsent pending spot before it is discarded as stale (20 minutes).
pub const PENDING_MAX_AGE: Duration = Duration::from_secs(20 * 60);

/// Refresh cached collector DNS address at least once per hour so connectionless UDP
/// follows collector IP rotations on 24/7 headless monitors.
const DNS_CACHE_TTL: Duration = Duration::from_secs(3600);

/// Maximum time `PskReporter::stop()` waits for the worker thread before detaching it.
const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

// ---------------------------------------------------------------------------
// Pure IPFIX Encoder (no I/O)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverInfo {
    pub callsign: String,
    pub locator: String,
    pub decoder_software: String,
    pub antenna: String,
    pub rig: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderReport {
    pub callsign: String,
    pub freq_hz: u64,
    pub snr_db: i8,
    pub mode: String,
    pub locator: String,
    pub info_source: u8,
    pub flow_start_secs: u32,
}

/// Append a variable-length IPFIX string (`1-byte length <= 254` + UTF-8 bytes).
/// Truncates cleanly on a UTF-8 character boundary if `s.len() > 254`.
pub fn push_varlen_str(buf: &mut Vec<u8>, s: &str) {
    let mut len = s.len().min(MAX_STRING_BYTES);
    while len > 0 && !s.is_char_boundary(len) {
        len -= 1;
    }
    buf.push(len as u8);
    buf.extend_from_slice(&s.as_bytes()[..len]);
}

/// Pad `buf` with zero bytes to a 4-byte boundary.
pub fn pad_to_4(buf: &mut Vec<u8>) {
    let rem = buf.len() % 4;
    if rem != 0 {
        buf.resize(buf.len() + (4 - rem), 0);
    }
}

/// Encode frequency in Hz as a big-endian 5-byte unsigned integer (up to ~1.099 THz).
pub fn encode_freq_5b(freq_hz: u64) -> [u8; 5] {
    let clamped = freq_hz.min(0x0000_00FF_FFFF_FFFF);
    let be = clamped.to_be_bytes();
    [be[3], be[4], be[5], be[6], be[7]]
}

fn push_enterprise_field(buf: &mut Vec<u8>, ie_id: u16, field_len: u16) {
    buf.extend_from_slice(&ie_id.to_be_bytes());
    buf.extend_from_slice(&field_len.to_be_bytes());
    buf.extend_from_slice(&PSKREPORTER_PEN.to_be_bytes());
}

fn push_standard_field(buf: &mut Vec<u8>, ie_id: u16, field_len: u16) {
    buf.extend_from_slice(&ie_id.to_be_bytes());
    buf.extend_from_slice(&field_len.to_be_bytes());
}

/// Encode the 5-field PSKReporter receiver Options Template Set (Set ID 3).
/// Fields: `receiverCallsign`, `receiverLocator`, `decoderSoftware`,
/// `antennaInformation`, `rigInformation`.
pub fn encode_receiver_template(template_id: u16) -> Vec<u8> {
    let mut set = Vec::with_capacity(52);
    set.extend_from_slice(&IPFIX_SET_ID_OPTIONS_TEMPLATE.to_be_bytes());
    set.extend_from_slice(&0u16.to_be_bytes()); // set length placeholder
    set.extend_from_slice(&template_id.to_be_bytes());
    set.extend_from_slice(&5u16.to_be_bytes()); // field count
    set.extend_from_slice(&1u16.to_be_bytes()); // scope field count
    push_enterprise_field(&mut set, IE_RECEIVER_CALLSIGN, VARLEN_FIELD_LENGTH);
    push_enterprise_field(&mut set, IE_RECEIVER_LOCATOR, VARLEN_FIELD_LENGTH);
    push_enterprise_field(&mut set, IE_DECODER_SOFTWARE, VARLEN_FIELD_LENGTH);
    push_enterprise_field(&mut set, IE_ANTENNA_INFO, VARLEN_FIELD_LENGTH);
    push_enterprise_field(&mut set, IE_RIG_INFO, VARLEN_FIELD_LENGTH);
    pad_to_4(&mut set);
    let len = set.len() as u16;
    set[2..4].copy_from_slice(&len.to_be_bytes());
    set
}

/// Encode the 7-field PSKReporter sender Template Set (Set ID 2).
/// Fields: `senderCallsign`, `frequency` (5B), `sNR` (1B), `mode`,
/// `senderLocator`, `informationSource` (1B), `flowStartSeconds` (4B).
pub fn encode_sender_template(template_id: u16) -> Vec<u8> {
    let mut set = Vec::with_capacity(60);
    set.extend_from_slice(&IPFIX_SET_ID_TEMPLATE.to_be_bytes());
    set.extend_from_slice(&0u16.to_be_bytes()); // set length placeholder
    set.extend_from_slice(&template_id.to_be_bytes());
    set.extend_from_slice(&7u16.to_be_bytes()); // field count
    push_enterprise_field(&mut set, IE_SENDER_CALLSIGN, VARLEN_FIELD_LENGTH);
    push_enterprise_field(&mut set, IE_FREQUENCY, 5);
    push_enterprise_field(&mut set, IE_SNR, 1);
    push_enterprise_field(&mut set, IE_MODE, VARLEN_FIELD_LENGTH);
    push_enterprise_field(&mut set, IE_SENDER_LOCATOR, VARLEN_FIELD_LENGTH);
    push_enterprise_field(&mut set, IE_INFO_SOURCE, 1);
    push_standard_field(&mut set, IE_FLOW_START_SECONDS, 4);
    pad_to_4(&mut set);
    let len = set.len() as u16;
    set[2..4].copy_from_slice(&len.to_be_bytes());
    set
}

/// Encode the single Receiver Information Data Set matching [`encode_receiver_template`].
pub fn encode_receiver_data_set(template_id: u16, receiver: &ReceiverInfo) -> Vec<u8> {
    let mut set = Vec::with_capacity(96);
    set.extend_from_slice(&template_id.to_be_bytes());
    set.extend_from_slice(&0u16.to_be_bytes()); // set length placeholder
    push_varlen_str(&mut set, &receiver.callsign);
    push_varlen_str(&mut set, &receiver.locator);
    push_varlen_str(&mut set, &receiver.decoder_software);
    push_varlen_str(&mut set, &receiver.antenna);
    push_varlen_str(&mut set, &receiver.rig);
    pad_to_4(&mut set);
    let len = set.len() as u16;
    set[2..4].copy_from_slice(&len.to_be_bytes());
    set
}

fn encode_sender_record(buf: &mut Vec<u8>, report: &SenderReport) {
    push_varlen_str(buf, &report.callsign);
    buf.extend_from_slice(&encode_freq_5b(report.freq_hz));
    buf.push(report.snr_db as u8);
    push_varlen_str(buf, &report.mode);
    push_varlen_str(buf, &report.locator);
    buf.push(report.info_source);
    buf.extend_from_slice(&report.flow_start_secs.to_be_bytes());
}

fn padded_len(n: usize) -> usize {
    (n + 3) & !3
}

/// Build one complete IPFIX datagram, returning `(datagram_bytes, reports_included)`.
///
/// The receiver data set is always included. When `reports` is empty, a valid
/// receiver-only datagram is emitted (no empty sender set). When `reports` is
/// non-empty, as many prefix records as fit within `max_datagram_bytes` are
/// encoded (always at least one record as long as the packet stays within `u16::MAX`).
pub fn encode_datagram(
    receiver: &ReceiverInfo,
    reports: &[SenderReport],
    include_templates: bool,
    export_time_secs: u32,
    sequence_number: u32,
    observation_domain_id: u32,
    max_datagram_bytes: usize,
) -> (Vec<u8>, usize) {
    let cap = max_datagram_bytes.min(u16::MAX as usize);
    let mut pkt = Vec::with_capacity(cap.min(2048));

    // 16-byte IPFIX header
    pkt.extend_from_slice(&IPFIX_VERSION.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes()); // total length placeholder
    pkt.extend_from_slice(&export_time_secs.to_be_bytes());
    pkt.extend_from_slice(&sequence_number.to_be_bytes());
    pkt.extend_from_slice(&observation_domain_id.to_be_bytes());

    if include_templates {
        pkt.extend_from_slice(&encode_receiver_template(RECEIVER_TEMPLATE_ID));
        pkt.extend_from_slice(&encode_sender_template(SENDER_TEMPLATE_ID));
    }

    pkt.extend_from_slice(&encode_receiver_data_set(RECEIVER_TEMPLATE_ID, receiver));

    let mut included = 0usize;
    if !reports.is_empty() {
        let mut sender_set = Vec::with_capacity(256);
        sender_set.extend_from_slice(&SENDER_TEMPLATE_ID.to_be_bytes());
        sender_set.extend_from_slice(&0u16.to_be_bytes());

        let mut rec_buf = Vec::with_capacity(64);
        for report in reports {
            rec_buf.clear();
            encode_sender_record(&mut rec_buf, report);
            let candidate_set_len = padded_len(sender_set.len() + rec_buf.len());
            let candidate_total = pkt.len() + candidate_set_len;
            if candidate_total > u16::MAX as usize {
                break;
            }
            if included > 0 && candidate_total > max_datagram_bytes {
                break;
            }
            sender_set.extend_from_slice(&rec_buf);
            included += 1;
        }

        if included > 0 {
            pad_to_4(&mut sender_set);
            let set_len = sender_set.len() as u16;
            sender_set[2..4].copy_from_slice(&set_len.to_be_bytes());
            pkt.extend_from_slice(&sender_set);
        }
    }

    let total_len = pkt.len() as u16;
    pkt[2..4].copy_from_slice(&total_len.to_be_bytes());
    (pkt, included)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedDatagram {
    pub bytes: Vec<u8>,
    pub reports_included: usize,
    pub included_templates: bool,
}

/// Stateful per-session IPFIX framing tracker (sequence count, template schedule, domain ID).
#[derive(Debug, Clone)]
pub struct SessionEncoder {
    observation_domain_id: u32,
    sequence_number: u32,
    packets_sent: u64,
    last_templates_sent_at: Option<Duration>,
}

impl SessionEncoder {
    pub fn new(observation_domain_id: u32) -> Self {
        Self {
            observation_domain_id,
            sequence_number: 0,
            packets_sent: 0,
            last_templates_sent_at: None,
        }
    }

    #[cfg(test)]
    pub fn sequence_number(&self) -> u32 {
        self.sequence_number
    }

    /// Templates go in the first 3 datagrams and at least once per hour thereafter.
    pub fn templates_due(&self, now_mono: Duration) -> bool {
        if self.packets_sent < INITIAL_TEMPLATE_PACKETS {
            return true;
        }
        match self.last_templates_sent_at {
            None => true,
            Some(last) => now_mono.saturating_sub(last) >= TEMPLATE_REFRESH_INTERVAL,
        }
    }

    pub fn build_next_datagram(
        &self,
        receiver: &ReceiverInfo,
        reports: &[SenderReport],
        now_mono: Duration,
        export_time_secs: u32,
        max_datagram_bytes: usize,
    ) -> PreparedDatagram {
        let include_templates = self.templates_due(now_mono);
        let (bytes, reports_included) = encode_datagram(
            receiver,
            reports,
            include_templates,
            export_time_secs,
            self.sequence_number,
            self.observation_domain_id,
            max_datagram_bytes,
        );
        PreparedDatagram {
            bytes,
            reports_included,
            included_templates: include_templates,
        }
    }

    /// Advance session state after a datagram has been handed to the network.
    pub fn commit_sent(&mut self, prepared: &PreparedDatagram, now_mono: Duration) {
        self.packets_sent = self.packets_sent.saturating_add(1);
        // RFC 7011 §3.1: the sequence number counts every Data Record sent, and each
        // datagram carries one receiver (options) data record besides the sender records.
        self.sequence_number = self
            .sequence_number
            .wrapping_add(1 + prepared.reports_included as u32);
        if prepared.included_templates {
            self.last_templates_sent_at = Some(now_mono);
        }
    }
}

// ---------------------------------------------------------------------------
// Spot Validation, Filtering & Deduplication (pure, no I/O)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotCandidate {
    pub sender_callsign: String,
    pub base_callsign: String,
    pub rf_freq_hz: u64,
    pub band: String,
    pub snr_db: i8,
    pub mode: String,
    pub sender_locator: String,
    pub flow_start_secs: u32,
}

impl SpotCandidate {
    pub fn to_sender_report(&self) -> SenderReport {
        SenderReport {
            callsign: self.sender_callsign.clone(),
            freq_hz: self.rf_freq_hz,
            snr_db: self.snr_db,
            mode: self.mode.clone(),
            locator: self.sender_locator.clone(),
            info_source: INFO_SOURCE_AUTOMATIC,
            flow_start_secs: self.flow_start_secs,
        }
    }
}

/// Band key for deduplication (`"20m"`, `"40m"`, etc., with a MHz bucket fallback outside
/// the standard HF/6m/4m table).
pub fn band_for_freq_hz(freq_hz: u64) -> String {
    if let Some(band) = amateur_band_for_freq_hz(freq_hz as f64) {
        band.to_owned()
    } else {
        format!("{}mhz", freq_hz / 1_000_000)
    }
}

/// Round and clamp an SNR value in dB to PSKReporter's signed 1-byte integer range.
pub fn clamp_snr_i8(snr_db: f64) -> i8 {
    if !snr_db.is_finite() {
        return 0;
    }
    snr_db.round().clamp(i8::MIN as f64, i8::MAX as f64) as i8
}

/// Apply all spot gates (TX active, callsign validity, self-spot, null/invalid frequency)
/// to a JSON spot payload emitted by `OpenHFLinkEngine::record_heard_and_spot`.
pub fn filter_spot_json(
    spot: &JsonValue,
    local_callsign: &str,
    mode_override: &str,
    tx_active: bool,
    now_unix_secs: u32,
) -> Option<SpotCandidate> {
    if tx_active {
        return None;
    }

    let src_raw = spot.get("src")?.as_str()?;
    let (sender_callsign, base_callsign) = extract_base_call(src_raw)?;
    if !is_valid_callsign(&base_callsign) {
        return None;
    }

    // Never spot ourselves (check both configured local callsign and spot's rx_call, ignoring SSID).
    if let Some((local_norm, local_base)) = extract_base_call(local_callsign) {
        if sender_callsign == local_norm || base_callsign == local_base {
            return None;
        }
    }
    if let Some(rx_raw) = spot.get("rx_call").and_then(JsonValue::as_str) {
        if let Some((rx_norm, rx_base)) = extract_base_call(rx_raw) {
            if sender_callsign == rx_norm || base_callsign == rx_base {
                return None;
            }
        }
    }

    let rf_freq_f = spot.get("rf_freq_hz")?.as_f64()?;
    if !rf_freq_f.is_finite() || rf_freq_f < MIN_RF_FREQ_HZ || rf_freq_f >= 1_000_000_000_000.0 {
        return None;
    }
    let rf_freq_hz = rf_freq_f.round() as u64;
    if rf_freq_hz == 0 {
        return None;
    }

    let spot_mode = spot
        .get("mode")
        .and_then(JsonValue::as_str)
        .map(sanitize_text_field)
        .unwrap_or_default();
    let is_narrow = spot_mode.eq_ignore_ascii_case("OHF500");

    let snr_db = spot
        .get("snr_db")
        .and_then(JsonValue::as_f64)
        .map_or(0, |raw| {
            let adjusted = if is_narrow {
                raw - NARROW_SNR_OFFSET_DB
            } else {
                raw
            };
            clamp_snr_i8(adjusted)
        });
    let sender_locator = spot
        .get("tx_grid")
        .and_then(JsonValue::as_str)
        .map(normalize_grid)
        .unwrap_or_default();
    let mode_clean = {
        let ov = sanitize_text_field(mode_override);
        if !ov.is_empty() {
            ov
        } else if !spot_mode.is_empty() {
            spot_mode
        } else {
            DEFAULT_MODE.to_owned()
        }
    };

    Some(SpotCandidate {
        // PSKReporter keys spots on the station's callsign: an L2 `-SSID` would make
        // `NT7S-7` a different (invalid) callsign there, so report the base call.
        sender_callsign: base_callsign.clone(),
        base_callsign,
        rf_freq_hz,
        band: band_for_freq_hz(rf_freq_hz),
        snr_db,
        mode: mode_clean,
        sender_locator,
        flow_start_secs: now_unix_secs,
    })
}

pub type DedupeKey = (String, String);

#[derive(Debug, Clone)]
struct SentEntry {
    sent_at: Duration,
    freq_hz: u64,
    mode: String,
}

#[derive(Debug, Clone)]
struct PendingEntry {
    candidate: SpotCandidate,
    received_at: Duration,
}

/// Per-`(base_call, band)` deduplicator and best-SNR pending queue.
#[derive(Debug, Default)]
pub struct SpotDeduper {
    pending: BTreeMap<DedupeKey, PendingEntry>,
    last_sent: HashMap<DedupeKey, SentEntry>,
}

impl SpotDeduper {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Drop pending spots older than `PENDING_MAX_AGE` so prolonged offline periods do not
    /// grow memory unboundedly or upload hours-old spots when connectivity returns.
    pub fn prune_stale_pending(&mut self, now_mono: Duration) {
        self.pending
            .retain(|_, entry| now_mono.saturating_sub(entry.received_at) < PENDING_MAX_AGE);
    }

    /// Submit a filtered spot candidate. Returns `true` if accepted into the pending batch
    /// (or merged with an existing pending spot), `false` if suppressed by deduplication.
    pub fn submit(&mut self, candidate: SpotCandidate, now_mono: Duration) -> bool {
        self.prune_stale_pending(now_mono);
        let key = (candidate.base_callsign.clone(), candidate.band.clone());
        if let Some(prev) = self.last_sent.get(&key) {
            let elapsed = now_mono.saturating_sub(prev.sent_at);
            if elapsed < DEDUPE_MIN_INTERVAL {
                return false;
            }
            let changed = prev.mode != candidate.mode
                || prev.freq_hz.abs_diff(candidate.rf_freq_hz) >= DEDUPE_FREQ_CHANGE_HZ;
            if !changed && elapsed < DEDUPE_UNCHANGED_INTERVAL {
                return false;
            }
        }

        match self.pending.get_mut(&key) {
            Some(existing) => {
                if candidate.snr_db > existing.candidate.snr_db {
                    let keep_grid = if candidate.sender_locator.is_empty() {
                        existing.candidate.sender_locator.clone()
                    } else {
                        candidate.sender_locator.clone()
                    };
                    existing.candidate = candidate;
                    existing.candidate.sender_locator = keep_grid;
                    existing.received_at = now_mono;
                } else if existing.candidate.sender_locator.is_empty()
                    && !candidate.sender_locator.is_empty()
                {
                    existing.candidate.sender_locator = candidate.sender_locator;
                }
            }
            None => {
                if self.pending.len() >= PENDING_MAX_ENTRIES {
                    if let Some(oldest_key) = self
                        .pending
                        .iter()
                        .min_by_key(|(_, entry)| entry.received_at)
                        .map(|(k, _)| k.clone())
                    {
                        self.pending.remove(&oldest_key);
                    }
                }
                self.pending.insert(
                    key,
                    PendingEntry {
                        candidate,
                        received_at: now_mono,
                    },
                );
            }
        }
        true
    }

    /// Snapshot pending spots in deterministic `(base_call, band)` order.
    pub fn pending_snapshot(&self) -> Vec<(DedupeKey, SenderReport)> {
        self.pending
            .iter()
            .map(|(k, entry)| (k.clone(), entry.candidate.to_sender_report()))
            .collect()
    }

    /// Record that the given `(key, freq_hz, mode)` entries were transmitted at `now_mono`.
    pub fn mark_sent(&mut self, sent: &[(DedupeKey, u64, String)], now_mono: Duration) {
        for (key, freq_hz, mode) in sent {
            self.pending.remove(key);
            self.last_sent.insert(
                key.clone(),
                SentEntry {
                    sent_at: now_mono,
                    freq_hz: *freq_hz,
                    mode: mode.clone(),
                },
            );
        }
        self.last_sent
            .retain(|_, entry| now_mono.saturating_sub(entry.sent_at) < DEDUPE_PRUNE_AGE);
    }
}

// ---------------------------------------------------------------------------
// Transport Abstraction & Worker Thread
// ---------------------------------------------------------------------------

trait DatagramTransport: Send {
    fn send_datagram(&mut self, host: &str, port: u16, payload: &[u8]) -> io::Result<()>;
}

struct UdpTransport {
    socket_v4: UdpSocket,
    socket_v6: Option<UdpSocket>,
    cached_target: Option<(String, u16, SocketAddr, Instant)>,
}

impl UdpTransport {
    fn bind() -> io::Result<Self> {
        let socket_v4 = UdpSocket::bind("0.0.0.0:0")?;
        Ok(Self {
            socket_v4,
            socket_v6: None,
            cached_target: None,
        })
    }

    fn resolve_target(&mut self, host: &str, port: u16) -> io::Result<SocketAddr> {
        if let Some(addr) = self
            .cached_target
            .as_ref()
            .filter(|(h, p, _, at)| h == host && *p == port && at.elapsed() < DNS_CACHE_TTL)
            .map(|(_, _, addr, _)| *addr)
        {
            return Ok(addr);
        }
        let target = match host.parse::<IpAddr>() {
            Ok(ip) => SocketAddr::from((ip, port)),
            Err(_) => {
                let addrs: Vec<SocketAddr> = (host, port).to_socket_addrs()?.collect();
                addrs
                    .iter()
                    .copied()
                    .find(SocketAddr::is_ipv4)
                    .or_else(|| addrs.first().copied())
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::AddrNotAvailable, "no IP address resolved")
                    })?
            }
        };
        self.cached_target = Some((host.to_owned(), port, target, Instant::now()));
        Ok(target)
    }
}

impl DatagramTransport for UdpTransport {
    fn send_datagram(&mut self, host: &str, port: u16, payload: &[u8]) -> io::Result<()> {
        let target = self.resolve_target(host, port)?;
        let res = match target {
            SocketAddr::V4(_) => self.socket_v4.send_to(payload, target),
            SocketAddr::V6(_) => {
                if self.socket_v6.is_none() {
                    self.socket_v6 = Some(UdpSocket::bind("[::]:0")?);
                }
                self.socket_v6.as_ref().unwrap().send_to(payload, target)
            }
        };
        if let Err(e) = res {
            self.cached_target = None;
            return Err(e);
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct PskReporterConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub mode: String,
    pub receiver_callsign: String,
    pub receiver_locator: String,
    pub decoder_software: String,
    pub antenna: String,
    pub rig: String,
    pub include_hdr_only: bool,
}

impl Default for PskReporterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: DEFAULT_HOST.to_owned(),
            port: DEFAULT_PORT,
            mode: String::new(),
            receiver_callsign: String::new(),
            receiver_locator: String::new(),
            decoder_software: format!("open-hf-2800 {}", env!("CARGO_PKG_VERSION")),
            antenna: String::new(),
            rig: String::new(),
            include_hdr_only: false,
        }
    }
}

/// Collector `(host, port)` the reporter actually sends to: the sanitized host, or [`DEFAULT_HOST`]
/// when blank, and [`DEFAULT_PORT`] for port 0. `main.rs` logs this same target in the `startup`
/// JSONL event so the session log never disagrees with where spots go.
pub fn effective_target(host: &str, port: u16) -> (String, u16) {
    let h = sanitize_text_field(host);
    let h = if h.is_empty() { DEFAULT_HOST.to_owned() } else { h };
    (h, if port > 0 { port } else { DEFAULT_PORT })
}

impl PskReporterConfig {
    fn normalized_receiver(&self) -> ReceiverInfo {
        // Report the station base callsign, not an L2 `-SSID` alias (see `filter_spot_json`).
        let callsign = normalized_station_callsign(&self.receiver_callsign).unwrap_or_default();
        ReceiverInfo {
            callsign,
            locator: normalize_grid(&self.receiver_locator),
            decoder_software: sanitize_text_field(&self.decoder_software),
            antenna: sanitize_text_field(&self.antenna),
            rig: sanitize_text_field(&self.rig),
        }
    }

    fn effective_host(&self) -> String {
        effective_target(&self.host, self.port).0
    }

    fn effective_port(&self) -> u16 {
        effective_target(&self.host, self.port).1
    }

    fn mode_override(&self) -> String {
        sanitize_text_field(&self.mode)
    }
}

enum ReporterMsg {
    Spot(SpotCandidate),
    Shutdown,
}

/// Tiny SplitMix64 PRNG seeded from `std::collections::hash_map::RandomState` (OS entropy).
struct SimpleRng(u64);

impl SimpleRng {
    fn from_os_entropy() -> Self {
        let rs = RandomState::new();
        let mut h = rs.build_hasher();
        h.write_u32(std::process::id());
        if let Ok(d) = SystemTime::now().duration_since(UNIX_EPOCH) {
            h.write_u128(d.as_nanos());
        }
        let mut seed = h.finish();
        if seed == 0 {
            seed = 0x9E37_79B9_7F4A_7C15;
        }
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    fn jitter_duration(&mut self, max_secs: u64) -> Duration {
        if max_secs == 0 {
            return Duration::ZERO;
        }
        Duration::from_secs(self.next_u64() % (max_secs + 1))
    }
}

fn unix_now_secs() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs().min(u32::MAX as u64) as u32)
}

fn shown_field(s: &str, empty: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        empty.to_owned()
    } else {
        t.to_owned()
    }
}

pub fn format_startup_log(
    callsign: &str,
    grid: &str,
    host: &str,
    port: u16,
    mode: &str,
    rig: &str,
) -> String {
    format!(
        "[ohf-modemd] PSKReporter: started {}/{} -> {host}:{port} (mode {}, rig {})",
        shown_field(callsign, "(unset)"),
        shown_field(grid, "(unset)"),
        shown_field(mode, "per-spot"),
        shown_field(rig, "(none)")
    )
}

pub fn format_flush_log(host: &str, port: u16, spots_sent: usize) -> String {
    if spots_sent == 0 {
        format!("[ohf-modemd] PSKReporter: sent 0 spot(s) to {host}:{port} (receiver-only)")
    } else {
        format!("[ohf-modemd] PSKReporter: sent {spots_sent} spot(s) to {host}:{port}")
    }
}

fn emit_psk_event(sink: Option<&PskEventSink>, fields: JsonMap<String, JsonValue>) {
    if let Some(cb) = sink {
        cb(fields);
    }
}

struct FlushCtx<'a> {
    encoder: &'a mut SessionEncoder,
    deduper: &'a mut SpotDeduper,
    transport: &'a mut dyn DatagramTransport,
    last_err_log: &'a mut Option<Instant>,
    event_sink: Option<&'a PskEventSink>,
}

/// Send the pending batch (plus receiver record) in up to `MAX_OVERFLOW_PACKETS_PER_FLUSH`
/// datagrams. Paused (no valid callsign/grid) means nothing is sent. `stop` aborts between
/// datagrams when set; the final flush on shutdown passes `None`.
fn flush_pending(
    ctx: &mut FlushCtx<'_>,
    receiver: &ReceiverInfo,
    host: &str,
    port: u16,
    started_at: Instant,
    stop: Option<&AtomicBool>,
) {
    if receiver.callsign.is_empty() || receiver.locator.is_empty() {
        return;
    }
    ctx.deduper.prune_stale_pending(started_at.elapsed());
    let mut sent_datagrams = 0usize;
    let mut sent_spots = 0usize;
    let mut sent_calls: Vec<String> = Vec::new();
    for packet_idx in 0..MAX_OVERFLOW_PACKETS_PER_FLUSH {
        if stop.is_some_and(|f| f.load(Ordering::Relaxed)) {
            break;
        }
        let snapshot = ctx.deduper.pending_snapshot();
        if packet_idx > 0 && snapshot.is_empty() {
            break;
        }
        let reports: Vec<SenderReport> = snapshot.iter().map(|(_, r)| r.clone()).collect();
        let now_mono = started_at.elapsed();
        let prepared = ctx.encoder.build_next_datagram(
            receiver,
            &reports,
            now_mono,
            unix_now_secs(),
            MAX_DATAGRAM_BYTES,
        );
        match ctx.transport.send_datagram(host, port, &prepared.bytes) {
            Ok(()) => {
                ctx.encoder.commit_sent(&prepared, now_mono);
                sent_datagrams += 1;
                sent_spots += prepared.reports_included;
                if prepared.reports_included > 0 {
                    let sent_meta: Vec<(DedupeKey, u64, String)> = snapshot
                        [..prepared.reports_included]
                        .iter()
                        .map(|(k, r)| {
                            if sent_calls.len() < MAX_LOGGED_FLUSH_CALLS
                                && !sent_calls.contains(&r.callsign)
                            {
                                sent_calls.push(r.callsign.clone());
                            }
                            (k.clone(), r.freq_hz, r.mode.clone())
                        })
                        .collect();
                    ctx.deduper.mark_sent(&sent_meta, now_mono);
                }
                if ctx.deduper.pending_len() == 0 {
                    break;
                }
            }
            Err(e) => {
                let should_log = ctx
                    .last_err_log
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(300));
                if should_log {
                    eprintln!("[ohf-modemd] PSKReporter send to {host}:{port} failed: {e}");
                    let mut m = JsonMap::new();
                    m.insert("status".into(), json!("send_error"));
                    m.insert("host".into(), json!(host));
                    m.insert("port".into(), json!(port));
                    m.insert("error".into(), json!(e.to_string()));
                    emit_psk_event(ctx.event_sink, m);
                    *ctx.last_err_log = Some(Instant::now());
                }
                break;
            }
        }
    }
    if sent_datagrams > 0 {
        eprintln!("{}", format_flush_log(host, port, sent_spots));
        let mut m = JsonMap::new();
        m.insert("status".into(), json!("flushed"));
        m.insert("host".into(), json!(host));
        m.insert("port".into(), json!(port));
        m.insert("spots_sent".into(), json!(sent_spots));
        m.insert("datagrams_sent".into(), json!(sent_datagrams));
        m.insert("receiver_only".into(), json!(sent_spots == 0));
        if !sent_calls.is_empty() {
            m.insert("spot_calls".into(), json!(sent_calls));
        }
        emit_psk_event(ctx.event_sink, m);
    }
}

/// Handle to the running PSKReporter background thread.
pub struct PskReporter {
    tx: SyncSender<ReporterMsg>,
    stop_flag: Arc<AtomicBool>,
    local_callsign: String,
    mode: String,
    include_hdr_only: bool,
    target_summary: String,
    worker: std::sync::Mutex<Option<JoinHandle<()>>>,
}

impl PskReporter {
    /// Start the PSKReporter worker thread if `cfg.enabled` is true, with an optional structured
    /// telemetry sink (for writing `kind = "pskreporter"` events into `FieldTrialLogger`).
    /// Returns `None` immediately without opening any socket or spawning any thread
    /// when `cfg.enabled` is `false`.
    pub fn start_with_event_sink(
        cfg: PskReporterConfig,
        event_sink: Option<PskEventSink>,
    ) -> Option<Self> {
        Self::start_with_transport_and_sink(
            cfg,
            SEND_INTERVAL_BASE,
            SEND_JITTER_MAX_SECS,
            event_sink,
            || UdpTransport::bind().map(|u| Box::new(u) as Box<dyn DatagramTransport>),
        )
    }

    #[cfg(test)]
    fn start_with_transport<F>(
        cfg: PskReporterConfig,
        send_interval_base: Duration,
        jitter_max_secs: u64,
        transport_factory: F,
    ) -> Option<Self>
    where
        F: FnOnce() -> io::Result<Box<dyn DatagramTransport>> + Send + 'static,
    {
        Self::start_with_transport_and_sink(
            cfg,
            send_interval_base,
            jitter_max_secs,
            None,
            transport_factory,
        )
    }

    fn start_with_transport_and_sink<F>(
        cfg: PskReporterConfig,
        send_interval_base: Duration,
        jitter_max_secs: u64,
        event_sink: Option<PskEventSink>,
        transport_factory: F,
    ) -> Option<Self>
    where
        F: FnOnce() -> io::Result<Box<dyn DatagramTransport>> + Send + 'static,
    {
        if !cfg.enabled {
            return None;
        }

        let host = cfg.effective_host();
        let port = cfg.effective_port();
        let mode = cfg.mode_override();
        let receiver = cfg.normalized_receiver();
        let include_hdr_only = cfg.include_hdr_only;
        let local_callsign = cfg.receiver_callsign.trim().to_ascii_uppercase();
        let mode_label = shown_field(&mode, "per-spot");
        let target_summary = format!("{host}:{port} ({mode_label})");

        if receiver.callsign.is_empty() && !local_callsign.is_empty() {
            eprintln!(
                "[ohf-modemd] PSKReporter enabled ({target_summary}) but paused: receiver callsign \"{local_callsign}\" is not a valid station callsign."
            );
            let mut m = JsonMap::new();
            m.insert("status".into(), json!("paused"));
            m.insert("reason".into(), json!("invalid_callsign"));
            m.insert("callsign".into(), json!(local_callsign));
            m.insert("host".into(), json!(host));
            m.insert("port".into(), json!(port));
            emit_psk_event(event_sink.as_ref(), m);
            return None;
        } else if receiver.callsign.is_empty() || receiver.locator.is_empty() {
            eprintln!(
                "[ohf-modemd] PSKReporter enabled ({target_summary}) but paused: set both callsign and valid Maidenhead grid to send reports."
            );
            let mut m = JsonMap::new();
            m.insert("status".into(), json!("paused"));
            m.insert("reason".into(), json!("missing_callsign_or_grid"));
            m.insert("callsign".into(), json!(receiver.callsign));
            m.insert("grid".into(), json!(receiver.locator));
            m.insert("host".into(), json!(host));
            m.insert("port".into(), json!(port));
            emit_psk_event(event_sink.as_ref(), m);
            return None;
        }

        let mut transport = match transport_factory() {
            Ok(t) => t,
            Err(e) => {
                eprintln!("[ohf-modemd] PSKReporter failed to bind UDP socket: {e}");
                let mut m = JsonMap::new();
                m.insert("status".into(), json!("bind_failed"));
                m.insert("host".into(), json!(host));
                m.insert("port".into(), json!(port));
                m.insert("error".into(), json!(e.to_string()));
                emit_psk_event(event_sink.as_ref(), m);
                return None;
            }
        };

        eprintln!(
            "{}",
            format_startup_log(&receiver.callsign, &receiver.locator, &host, port, &mode, &receiver.rig)
        );
        {
            let mut m = JsonMap::new();
            m.insert("status".into(), json!("started"));
            m.insert("callsign".into(), json!(receiver.callsign));
            m.insert("grid".into(), json!(receiver.locator));
            m.insert("host".into(), json!(host));
            m.insert("port".into(), json!(port));
            m.insert("mode".into(), json!(mode_label));
            m.insert("antenna".into(), json!(receiver.antenna));
            m.insert("rig".into(), json!(receiver.rig));
            m.insert("include_hdr_only".into(), json!(include_hdr_only));
            emit_psk_event(event_sink.as_ref(), m);
        }

        let (tx, rx) = mpsc::sync_channel::<ReporterMsg>(CHANNEL_CAPACITY);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop_flag);

        let handle = thread::Builder::new()
            .name("ohf-pskreporter".into())
            .spawn(move || {
                let mut rng = SimpleRng::from_os_entropy();
                let mut encoder = SessionEncoder::new(rng.next_u32().max(1));
                let mut deduper = SpotDeduper::new();
                let started_at = Instant::now();
                let mut next_flush =
                    started_at + send_interval_base + rng.jitter_duration(jitter_max_secs);
                let mut last_err_log: Option<Instant> = None;

                while !stop_worker.load(Ordering::Relaxed) {
                    let now = Instant::now();
                    let wait = next_flush
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(100));
                    match rx.recv_timeout(wait) {
                        Ok(ReporterMsg::Spot(cand)) => {
                            deduper.submit(cand, started_at.elapsed());
                        }
                        Ok(ReporterMsg::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                        Err(RecvTimeoutError::Timeout) => {}
                    }

                    if stop_worker.load(Ordering::Relaxed) {
                        break;
                    }

                    if Instant::now() >= next_flush {
                        // Drain any spots already sitting in the channel before building the batch.
                        let mut shutdown_requested = false;
                        while let Ok(msg) = rx.try_recv() {
                            match msg {
                                ReporterMsg::Spot(cand) => {
                                    deduper.submit(cand, started_at.elapsed());
                                }
                                ReporterMsg::Shutdown => {
                                    shutdown_requested = true;
                                    break;
                                }
                            }
                        }
                        if shutdown_requested || stop_worker.load(Ordering::Relaxed) {
                            break;
                        }

                        flush_pending(
                            &mut FlushCtx {
                                encoder: &mut encoder,
                                deduper: &mut deduper,
                                transport: transport.as_mut(),
                                last_err_log: &mut last_err_log,
                                event_sink: event_sink.as_ref(),
                            },
                            &receiver,
                            &host,
                            port,
                            started_at,
                            Some(&stop_worker),
                        );

                        next_flush = Instant::now()
                            + send_interval_base
                            + rng.jitter_duration(jitter_max_secs);
                    }
                }

                // Stopping (Save & Start / Restart Modem, SIGTERM): send what is still pending
                // instead of dropping up to one flush interval (5–6 min) of decodes. The
                // bounded `stop()` wait detaches us if DNS or the send hangs.
                while let Ok(msg) = rx.try_recv() {
                    if let ReporterMsg::Spot(cand) = msg {
                        deduper.submit(cand, started_at.elapsed());
                    }
                }
                if deduper.pending_len() > 0 {
                    flush_pending(
                        &mut FlushCtx {
                            encoder: &mut encoder,
                            deduper: &mut deduper,
                            transport: transport.as_mut(),
                            last_err_log: &mut last_err_log,
                            event_sink: event_sink.as_ref(),
                        },
                        &receiver,
                        &host,
                        port,
                        started_at,
                        None,
                    );
                }
            })
            .ok()?;

        Some(Self {
            tx,
            stop_flag,
            local_callsign,
            mode,
            include_hdr_only,
            target_summary,
            worker: std::sync::Mutex::new(Some(handle)),
        })
    }

    pub fn target_summary(&self) -> &str {
        &self.target_summary
    }

    pub fn include_hdr_only(&self) -> bool {
        self.include_hdr_only
    }

    /// Filter and enqueue a decoded spot JSON record without ever blocking the decode thread.
    /// Drops the spot if the bounded channel is full.
    pub fn submit_spot_json(&self, spot: &JsonValue, tx_active: bool) {
        if let Some(cand) = filter_spot_json(
            spot,
            &self.local_callsign,
            &self.mode,
            tx_active,
            unix_now_secs(),
        ) {
            let _ = self.tx.try_send(ReporterMsg::Spot(cand));
        }
    }

    /// Filter and enqueue a decoded Deep-SNR `OHFD30/60/120` spot, preserving the spot's own
    /// `mode` string instead of overriding it with `--pskreporter-mode`.
    /// Returns `true` if the spot passed filtering and was accepted into the bounded queue.
    pub fn submit_ohfd_spot_json(&self, spot: &JsonValue) -> bool {
        if let Some(cand) = filter_spot_json(
            spot,
            &self.local_callsign,
            "",
            false,
            unix_now_secs(),
        ) {
            self.tx.try_send(ReporterMsg::Spot(cand)).is_ok()
        } else {
            false
        }
    }

    /// Stop the reporter thread and wait up to `STOP_WAIT_TIMEOUT` for it to exit cleanly,
    /// detaching it if it is still blocked in a slow DNS lookup or UDP send.
    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let _ = self.tx.try_send(ReporterMsg::Shutdown);
        let handle = self.worker.lock().ok().and_then(|mut guard| guard.take());
        if let Some(handle) = handle {
            let deadline = Instant::now() + STOP_WAIT_TIMEOUT;
            while !handle.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(15));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                eprintln!(
                    "[ohf-modemd] PSKReporter: worker did not stop within 2 s (slow DNS or send); detaching it"
                );
                drop(handle);
            }
        }
    }
}

impl Drop for PskReporter {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// Unit Tests (strictly offline — zero network I/O)
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;
    use std::sync::Mutex;

    pub(crate) type CapturedPackets = Arc<Mutex<Vec<(String, u16, Vec<u8>)>>>;

    pub(crate) struct CaptureTransport {
        pub(crate) sent: CapturedPackets,
    }

    impl DatagramTransport for CaptureTransport {
        fn send_datagram(&mut self, host: &str, port: u16, payload: &[u8]) -> io::Result<()> {
            self.sent
                .lock()
                .unwrap()
                .push((host.to_owned(), port, payload.to_vec()));
            Ok(())
        }
    }

    pub(crate) fn start_mock_reporter() -> (PskReporter, CapturedPackets) {
        start_mock_reporter_with_hdr_only(false)
    }

    pub(crate) fn start_mock_reporter_with_hdr_only(
        include_hdr_only: bool,
    ) -> (PskReporter, CapturedPackets) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sent_c = Arc::clone(&sent);
        let cfg = PskReporterConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 14739,
            mode: String::new(),
            receiver_callsign: "K5PO".into(),
            receiver_locator: "EM12ab".into(),
            decoder_software: "open-hf-2800 test".into(),
            antenna: "Dipole".into(),
            rig: "Flex 6400".into(),
            include_hdr_only,
        };
        let rep = PskReporter::start_with_transport(
            cfg,
            Duration::from_millis(20),
            0,
            move || Ok(Box::new(CaptureTransport { sent: sent_c })),
        )
        .expect("mock reporter starts");
        (rep, sent)
    }

    pub(crate) fn packet_has_sender_data(bytes: &[u8]) -> bool {
        let mut off = 16usize;
        while off + 4 <= bytes.len() {
            let set_id = u16::from_be_bytes([bytes[off], bytes[off + 1]]);
            let set_len = u16::from_be_bytes([bytes[off + 2], bytes[off + 3]]) as usize;
            if set_len < 4 || off + set_len > bytes.len() {
                return false;
            }
            if set_id == SENDER_TEMPLATE_ID {
                return true;
            }
            off += set_len;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    fn sample_receiver() -> ReceiverInfo {
        ReceiverInfo {
            callsign: "K5PO".into(),
            locator: "EM12ab".into(),
            decoder_software: "open-hf-2800 0.5.2-beta.1".into(),
            antenna: "40/20m Dipole".into(),
            rig: "Flex 6400".into(),
        }
    }

    fn sample_report(call: &str, freq_hz: u64, snr_db: i8, locator: &str, ts: u32) -> SenderReport {
        SenderReport {
            callsign: call.into(),
            freq_hz,
            snr_db,
            mode: "OHF2800".into(),
            locator: locator.into(),
            info_source: INFO_SOURCE_AUTOMATIC,
            flow_start_secs: ts,
        }
    }

    #[test]
    fn template_link_ids_are_valid_and_distinct_from_wsjtx_and_pskdev() {
        const {
            assert!(RECEIVER_TEMPLATE_ID >= 256);
            assert!(SENDER_TEMPLATE_ID >= 256);
            assert!(RECEIVER_TEMPLATE_ID != SENDER_TEMPLATE_ID);
        }
        for reserved in [0x9992u16, 0x9993, 0x999F, 0x50E2, 0x50E3] {
            assert_ne!(RECEIVER_TEMPLATE_ID, reserved);
            assert_ne!(SENDER_TEMPLATE_ID, reserved);
        }
    }

    #[test]
    fn receiver_and_sender_templates_match_ipfix_wire_spec() {
        let rx_tpl = encode_receiver_template(RECEIVER_TEMPLATE_ID);
        assert_eq!(rx_tpl.len(), 52);
        assert_eq!(rx_tpl.len() % 4, 0);
        // Set ID = 3 (Options Template), Length = 52 (0x0034), Template ID, 5 fields, 1 scope
        assert_eq!(&rx_tpl[0..2], &[0x00, 0x03]);
        assert_eq!(&rx_tpl[2..4], &[0x00, 0x34]);
        assert_eq!(&rx_tpl[4..6], &RECEIVER_TEMPLATE_ID.to_be_bytes());
        assert_eq!(&rx_tpl[6..8], &[0x00, 0x05]);
        assert_eq!(&rx_tpl[8..10], &[0x00, 0x01]);
        // Enterprise PEN 30351 = 0x0000768F in all 5 fields
        let expected_rx_fields: &[u8] = &[
            0x80, 0x02, 0xFF, 0xFF, 0x00, 0x00, 0x76, 0x8F, // receiverCallsign
            0x80, 0x04, 0xFF, 0xFF, 0x00, 0x00, 0x76, 0x8F, // receiverLocator
            0x80, 0x08, 0xFF, 0xFF, 0x00, 0x00, 0x76, 0x8F, // decoderSoftware
            0x80, 0x09, 0xFF, 0xFF, 0x00, 0x00, 0x76, 0x8F, // antennaInformation
            0x80, 0x0D, 0xFF, 0xFF, 0x00, 0x00, 0x76, 0x8F, // rigInformation
            0x00, 0x00, // 2-byte zero pad to 4-byte boundary
        ];
        assert_eq!(&rx_tpl[10..], expected_rx_fields);

        let tx_tpl = encode_sender_template(SENDER_TEMPLATE_ID);
        assert_eq!(tx_tpl.len(), 60);
        assert_eq!(tx_tpl.len() % 4, 0);
        assert_eq!(&tx_tpl[0..2], &[0x00, 0x02]);
        assert_eq!(&tx_tpl[2..4], &[0x00, 0x3C]);
        assert_eq!(&tx_tpl[4..6], &SENDER_TEMPLATE_ID.to_be_bytes());
        assert_eq!(&tx_tpl[6..8], &[0x00, 0x07]);
        let expected_tx_fields: &[u8] = &[
            0x80, 0x01, 0xFF, 0xFF, 0x00, 0x00, 0x76, 0x8F, // senderCallsign
            0x80, 0x05, 0x00, 0x05, 0x00, 0x00, 0x76, 0x8F, // frequency (5B)
            0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 0x76, 0x8F, // sNR (1B)
            0x80, 0x0A, 0xFF, 0xFF, 0x00, 0x00, 0x76, 0x8F, // mode
            0x80, 0x03, 0xFF, 0xFF, 0x00, 0x00, 0x76, 0x8F, // senderLocator
            0x80, 0x0B, 0x00, 0x01, 0x00, 0x00, 0x76, 0x8F, // informationSource (1B)
            0x00, 0x96, 0x00, 0x04, // flowStartSeconds (IANA 150, 4B)
        ];
        assert_eq!(&tx_tpl[8..], expected_tx_fields);
    }

    #[test]
    fn golden_datagram_bytes_lengths_padding_and_5byte_frequency() {
        let rx = ReceiverInfo {
            callsign: "N1DQ".into(),
            locator: "FN42hn".into(),
            decoder_software: "Homebrew v5.6".into(),
            antenna: String::new(),
            rig: String::new(),
        };
        let reports = vec![
            SenderReport {
                callsign: "N1DQ".into(),
                freq_hz: 14_070_567,
                snr_db: -12,
                mode: "PSK".into(),
                locator: "FN42".into(),
                info_source: 1,
                flow_start_secs: 1_200_960_084, // 0x47953254
            },
            SenderReport {
                callsign: "KB1MBX".into(),
                freq_hz: 10_368_100_000, // > u32::MAX (10 GHz) to verify 5-byte frequency
                snr_db: 15,
                mode: "OHF2800".into(),
                locator: String::new(),
                info_source: 1,
                flow_start_secs: 1_200_960_104, // 0x47953268
            },
        ];

        let (pkt, included) = encode_datagram(
            &rx,
            &reports,
            true,
            1_200_960_114, // 0x47953272
            1,
            0x1234_5678,
            MAX_DATAGRAM_BYTES,
        );
        assert_eq!(included, 2);
        assert_eq!(pkt.len() % 4, 0);

        // Verify IPFIX header
        assert_eq!(&pkt[0..2], &[0x00, 0x0A]);
        assert_eq!(u16::from_be_bytes([pkt[2], pkt[3]]) as usize, pkt.len());
        assert_eq!(&pkt[4..8], &1_200_960_114u32.to_be_bytes());
        assert_eq!(&pkt[8..12], &1u32.to_be_bytes());
        assert_eq!(&pkt[12..16], &0x1234_5678u32.to_be_bytes());

        // Walk every IPFIX set and verify set headers & exact byte contents
        let mut off = 16usize;

        // Set 1: Receiver template (52B)
        assert_eq!(u16::from_be_bytes([pkt[off], pkt[off + 1]]), IPFIX_SET_ID_OPTIONS_TEMPLATE);
        let rx_tpl_len = u16::from_be_bytes([pkt[off + 2], pkt[off + 3]]) as usize;
        assert_eq!(rx_tpl_len, 52);
        off += rx_tpl_len;

        // Set 2: Sender template (60B)
        assert_eq!(u16::from_be_bytes([pkt[off], pkt[off + 1]]), IPFIX_SET_ID_TEMPLATE);
        let tx_tpl_len = u16::from_be_bytes([pkt[off + 2], pkt[off + 3]]) as usize;
        assert_eq!(tx_tpl_len, 60);
        off += tx_tpl_len;

        // Set 3: Receiver data set (4 hdr + 5 + 7 + 14 + 1 + 1 = 32 bytes -> 0 pad!)
        assert_eq!(u16::from_be_bytes([pkt[off], pkt[off + 1]]), RECEIVER_TEMPLATE_ID);
        let rx_data_len = u16::from_be_bytes([pkt[off + 2], pkt[off + 3]]) as usize;
        assert_eq!(rx_data_len, 32);
        let expected_rx_data: &[u8] = &[
            0x04, b'N', b'1', b'D', b'Q',
            0x06, b'F', b'N', b'4', b'2', b'h', b'n',
            0x0D, b'H', b'o', b'm', b'e', b'b', b'r', b'e', b'w', b' ', b'v', b'5', b'.', b'6',
            0x00, // empty antenna
            0x00, // empty rig
        ];
        assert_eq!(&pkt[off + 4..off + rx_data_len], expected_rx_data);
        off += rx_data_len;

        // Set 4: Sender data set
        assert_eq!(u16::from_be_bytes([pkt[off], pkt[off + 1]]), SENDER_TEMPLATE_ID);
        let tx_data_len = u16::from_be_bytes([pkt[off + 2], pkt[off + 3]]) as usize;
        assert_eq!(tx_data_len % 4, 0);
        let mut expected_tx_data: Vec<u8> = vec![
            // Record 1: N1DQ, 14070567 (0x0000D6B327), -12 (0xF4), "PSK", "FN42", 1, 0x47953254
            0x04, b'N', b'1', b'D', b'Q',
            0x00, 0x00, 0xD6, 0xB3, 0x27,
            (-12i8) as u8,
            0x03, b'P', b'S', b'K',
            0x04, b'F', b'N', b'4', b'2',
            0x01,
            0x47, 0x95, 0x32, 0x54,
            // Record 2: KB1MBX, 10368100000 (0x0269FCA6A0), +15 (0x0F), "OHF2800", "", 1, 0x47953268
            0x06, b'K', b'B', b'1', b'M', b'B', b'X',
            0x02, 0x69, 0xFC, 0xA6, 0xA0,
            15u8,
            0x07, b'O', b'H', b'F', b'2', b'8', b'0', b'0',
            0x00,
            0x01,
            0x47, 0x95, 0x32, 0x68,
        ];
        // Pad data portion so (4 + data.len()) % 4 == 0
        while !(4 + expected_tx_data.len()).is_multiple_of(4) {
            expected_tx_data.push(0);
        }
        assert_eq!(tx_data_len, 4 + expected_tx_data.len());
        assert_eq!(&pkt[off + 4..off + tx_data_len], expected_tx_data.as_slice());
        off += tx_data_len;

        assert_eq!(off, pkt.len());
    }

    #[test]
    fn variable_length_strings_respect_254_byte_cap_and_utf8_boundaries() {
        let mut buf = Vec::new();
        push_varlen_str(&mut buf, "");
        assert_eq!(buf, vec![0x00]);

        // ASCII > 254 bytes caps strictly at 254 (never 0xFF)
        let ascii_long = "A".repeat(300);
        buf.clear();
        push_varlen_str(&mut buf, &ascii_long);
        assert_eq!(buf[0], 254);
        assert_eq!(buf.len(), 255);

        // Multi-byte UTF-8: 253 ASCII bytes + a 3-byte char ("€" = E2 82 AC) must truncate to 253, not split UTF-8
        let mut utf8_edge = "x".repeat(253);
        utf8_edge.push('€');
        buf.clear();
        push_varlen_str(&mut buf, &utf8_edge);
        assert_eq!(buf[0], 253);
        assert_eq!(std::str::from_utf8(&buf[1..]).unwrap(), "x".repeat(253));
    }

    #[test]
    fn padding_covers_all_four_remainder_classes() {
        for base_len in 0..=7 {
            let rx = ReceiverInfo {
                callsign: "A".repeat(base_len),
                locator: String::new(),
                decoder_software: String::new(),
                antenna: String::new(),
                rig: String::new(),
            };
            let set = encode_receiver_data_set(RECEIVER_TEMPLATE_ID, &rx);
            assert_eq!(set.len() % 4, 0, "base_len={base_len}");
            assert_eq!(u16::from_be_bytes([set[2], set[3]]) as usize, set.len());
            let raw_end = 4 + 1 + base_len + 4; // 4 hdr + call + 4 empty strings
            let pad = &set[raw_end..];
            assert!(pad.len() < 4);
            assert!(pad.iter().all(|&b| b == 0));
        }
    }

    #[test]
    fn session_encoder_tracks_sequence_by_data_record_count_and_template_schedule() {
        let rx = sample_receiver();
        let mut enc = SessionEncoder::new(0xDEAD_BEEF);
        let two_spots = vec![
            sample_report("NT7S", 14_116_500, 8, "CN85", 1_700_000_000),
            sample_report("W1AW", 14_116_500, -4, "FN31", 1_700_000_010),
        ];

        // Sequence = Data Records sent so far (RFC 7011): 1 receiver record + N sender records.
        // Packet 1 (t=5m): templates YES, seq=0, 1 rx + 2 reports -> next seq=3
        let t1 = Duration::from_secs(300);
        let p1 = enc.build_next_datagram(&rx, &two_spots, t1, 1_700_000_300, MAX_DATAGRAM_BYTES);
        assert!(p1.included_templates);
        assert_eq!(p1.reports_included, 2);
        assert_eq!(u32::from_be_bytes(p1.bytes[8..12].try_into().unwrap()), 0);
        enc.commit_sent(&p1, t1);
        assert_eq!(enc.sequence_number(), 3);

        // Packet 2 (t=10m, idle receiver-only): templates YES, seq=3, 1 rx record -> next seq=4
        let t2 = Duration::from_secs(600);
        let p2 = enc.build_next_datagram(&rx, &[], t2, 1_700_000_600, MAX_DATAGRAM_BYTES);
        assert!(p2.included_templates);
        assert_eq!(p2.reports_included, 0);
        assert_eq!(u32::from_be_bytes(p2.bytes[8..12].try_into().unwrap()), 3);
        // Idle packet contains header(16) + rx_tpl(52) + tx_tpl(60) + rx_data, NO sender set
        let rx_data_len = encode_receiver_data_set(RECEIVER_TEMPLATE_ID, &rx).len();
        assert_eq!(p2.bytes.len(), 16 + 52 + 60 + rx_data_len);
        enc.commit_sent(&p2, t2);
        assert_eq!(enc.sequence_number(), 4);

        // Packet 3 (t=15m, 1 report): templates YES (3rd packet), seq=4 -> next seq=6
        let t3 = Duration::from_secs(900);
        let p3 = enc.build_next_datagram(&rx, &two_spots[..1], t3, 1_700_000_900, MAX_DATAGRAM_BYTES);
        assert!(p3.included_templates);
        assert_eq!(p3.reports_included, 1);
        assert_eq!(u32::from_be_bytes(p3.bytes[8..12].try_into().unwrap()), 4);
        enc.commit_sent(&p3, t3);
        assert_eq!(enc.sequence_number(), 6);

        // Packet 4 (t=20m, idle): templates NO, receiver record STILL included!
        let t4 = Duration::from_secs(1200);
        let p4 = enc.build_next_datagram(&rx, &[], t4, 1_700_001_200, MAX_DATAGRAM_BYTES);
        assert!(!p4.included_templates);
        assert_eq!(p4.bytes.len(), 16 + rx_data_len);
        assert_eq!(u16::from_be_bytes([p4.bytes[16], p4.bytes[17]]), RECEIVER_TEMPLATE_ID);
        enc.commit_sent(&p4, t4);
        assert_eq!(enc.sequence_number(), 7);

        // Packet 5 at t3 + 3599s: still < 1h since last templates -> templates NO
        let t5 = t3 + Duration::from_secs(3599);
        assert!(!enc.templates_due(t5));

        // Packet 6 at t3 + 3600s: >= 1h since last templates -> templates YES again
        let t6 = t3 + Duration::from_secs(3600);
        assert!(enc.templates_due(t6));
        let p6 = enc.build_next_datagram(&rx, &two_spots, t6, 1_700_004_500, MAX_DATAGRAM_BYTES);
        assert!(p6.included_templates);
        assert_eq!(u32::from_be_bytes(p6.bytes[8..12].try_into().unwrap()), 7);
        enc.commit_sent(&p6, t6);
        assert_eq!(enc.sequence_number(), 10);
    }

    #[test]
    fn datagram_splits_when_reports_exceed_max_payload() {
        let rx = sample_receiver();
        let reports: Vec<SenderReport> = (0..80)
            .map(|i| sample_report(&format!("K5P{i:02}"), 14_116_500 + i, 5, "EM12", 1_700_000_000))
            .collect();
        let (pkt, included) = encode_datagram(&rx, &reports, true, 1_700_000_300, 0, 42, 600);
        assert!(included > 0 && included < reports.len());
        assert!(pkt.len() <= 600);
        assert_eq!(u16::from_be_bytes([pkt[2], pkt[3]]) as usize, pkt.len());
    }

    #[test]
    fn callsign_validation_and_spot_filtering_gates() {
        // Valid calls
        for good in ["NT7S", "K5PO", "W1AW/7", "VP2E/W1AB/P", "2E0ABC", "9A1A"] {
            assert!(is_valid_callsign(good), "{good} should be valid");
        }
        // Invalid calls & broadcast tokens
        for bad in [
            "", "K5", "CQ", "QST", "ALL", "BEACON", "APRS", "IGATE", "TEST", "DE", "ID",
            "ABCDEF", "123456", "/K5PO", "K5PO/", "K5//PO", "K5PO$1", "ABCDEFGHIJ12",
        ] {
            assert!(!is_valid_callsign(bad), "{bad} should be rejected");
        }

        // Valid spot passes
        let ok_spot = json!({
            "rx_call": "K5PO",
            "src": "NT7S-7",
            "rf_freq_hz": 14_116_500.4,
            "snr_db": 11.6,
            "tx_grid": "cn85ab",
        });
        let cand = filter_spot_json(&ok_spot, "K5PO-1", "", false, 1_700_000_000).unwrap();
        // PSKReporter gets the station callsign, never the L2 `-SSID` alias.
        assert_eq!(cand.sender_callsign, "NT7S");
        assert_eq!(cand.base_callsign, "NT7S");
        assert_eq!(cand.rf_freq_hz, 14_116_500);
        assert_eq!(cand.band, "20m");
        assert_eq!(cand.snr_db, 12);
        assert_eq!(cand.mode, "OHF2800");
        assert_eq!(cand.sender_locator, "CN85ab");

        // Self-spot gates (exact, SSID variants, rx_call match)
        for self_src in ["K5PO", "K5PO-0", "K5PO-7", "k5po-1"] {
            let s = json!({ "rx_call": "K5PO", "src": self_src, "rf_freq_hz": 14_116_500.0, "snr_db": 5.0 });
            assert!(filter_spot_json(&s, "K5PO", "", false, 100).is_none(), "self-spot {self_src} must be dropped");
        }

        // TX active gate
        assert!(filter_spot_json(&ok_spot, "K5PO", "", true, 100).is_none());

        // Null / missing / zero / negative frequency gates
        for bad_freq in [JsonValue::Null, json!(0.0), json!(-14_116_500.0), json!("14116500")] {
            let s = json!({ "rx_call": "K5PO", "src": "NT7S", "rf_freq_hz": bad_freq, "snr_db": 5.0 });
            assert!(filter_spot_json(&s, "K5PO", "", false, 100).is_none());
        }

        // Talkgroup / broadcast / malformed SSID gates
        for bad_src in ["CQ", "#PNWNET", "NT7S-16", "NT7S-AB", "12345", "NOPE"] {
            let s = json!({ "rx_call": "K5PO", "src": bad_src, "rf_freq_hz": 14_116_500.0, "snr_db": 5.0 });
            assert!(filter_spot_json(&s, "K5PO", "", false, 100).is_none(), "bad src {bad_src}");
        }

        // SNR clamping
        assert_eq!(clamp_snr_i8(-200.0), -128);
        assert_eq!(clamp_snr_i8(200.0), 127);
        assert_eq!(clamp_snr_i8(f64::NAN), 0);
    }

    #[test]
    fn filter_spot_json_uses_per_spot_mode_and_narrow_snr_reference_bandwidth() {
        let base_spot = |mode: Option<&str>, snr_db: f64| {
            let mut obj = json!({
                "rx_call": "K5PO",
                "src": "NT7S",
                "rf_freq_hz": 14_116_500.0,
                "snr_db": snr_db,
            });
            if let Some(m) = mode {
                obj["mode"] = json!(m);
            }
            obj
        };

        // Narrow spot (OHF500): reports OHF500 and subtracts NARROW_SNR_OFFSET_DB (10.0 - 7.8 = 2.2 -> 2)
        let narrow = filter_spot_json(&base_spot(Some("OHF500"), 10.0), "K5PO", "", false, 1_700_000_000).unwrap();
        assert_eq!(narrow.mode, "OHF500");
        assert_eq!(narrow.snr_db, 2);

        // Wide spot (OHF2800): reports OHF2800 and leaves SNR unchanged (10.0 -> 10)
        let wide = filter_spot_json(&base_spot(Some("OHF2800"), 10.0), "K5PO", "", false, 1_700_000_000).unwrap();
        assert_eq!(wide.mode, "OHF2800");
        assert_eq!(wide.snr_db, 10);

        // Spot without mode (missing or empty): falls back to OHF2800
        let missing = filter_spot_json(&base_spot(None, 10.0), "K5PO", "", false, 1_700_000_000).unwrap();
        assert_eq!(missing.mode, "OHF2800");
        assert_eq!(missing.snr_db, 10);
        let empty = filter_spot_json(&base_spot(Some("  "), 10.0), "K5PO", "", false, 1_700_000_000).unwrap();
        assert_eq!(empty.mode, "OHF2800");
        assert_eq!(empty.snr_db, 10);

        // Explicit mode override replaces reported mode, but narrow SNR adjustment still uses spot's own mode
        let overridden = filter_spot_json(&base_spot(Some("OHF500"), 10.0), "K5PO", "OHF2800", false, 1_700_000_000).unwrap();
        assert_eq!(overridden.mode, "OHF2800");
        assert_eq!(overridden.snr_db, 2);

        // Very low narrow SNR still clamps cleanly to i8::MIN (-128)
        let clamped = filter_spot_json(&base_spot(Some("OHF500"), -125.0), "K5PO", "", false, 1_700_000_000).unwrap();
        assert_eq!(clamped.mode, "OHF500");
        assert_eq!(clamped.snr_db, i8::MIN);
    }

    #[test]
    fn deduper_enforces_5min_min_1hr_unchanged_band_key_and_best_snr() {
        let mut deduper = SpotDeduper::new();
        let make = |src: &str, freq: u64, snr: i8, grid: &str, mode: &str| {
            let (norm, base) = extract_base_call(src).unwrap();
            SpotCandidate {
                sender_callsign: norm,
                base_callsign: base,
                rf_freq_hz: freq,
                band: band_for_freq_hz(freq),
                snr_db: snr,
                mode: mode.into(),
                sender_locator: grid.into(),
                flow_start_secs: 1_700_000_000,
            }
        };

        // Multiple hears before flush: keep best SNR, preserve grid, dedupe SSIDs on same base call
        assert!(deduper.submit(make("NT7S", 14_116_500, 4, "CN85", "OHF2800"), Duration::from_secs(10)));
        assert!(deduper.submit(make("NT7S-7", 14_116_500, 11, "", "OHF2800"), Duration::from_secs(20)));
        assert!(deduper.submit(make("NT7S", 14_116_500, 2, "", "OHF2800"), Duration::from_secs(30)));
        assert_eq!(deduper.pending_len(), 1);
        let snap = deduper.pending_snapshot();
        assert_eq!(snap[0].1.snr_db, 11);
        assert_eq!(snap[0].1.locator, "CN85");

        // Flush at t=300s
        let t_flush = Duration::from_secs(300);
        let sent_meta: Vec<_> = snap.iter().map(|(k, r)| (k.clone(), r.freq_hz, r.mode.clone())).collect();
        deduper.mark_sent(&sent_meta, t_flush);
        assert_eq!(deduper.pending_len(), 0);

        // Within 5 minutes: dropped even if frequency changed significantly
        assert!(!deduper.submit(make("NT7S", 14_125_000, 15, "", "OHF2800"), t_flush + Duration::from_secs(299)));

        // Different band (40m) for same callsign: allowed immediately!
        assert!(deduper.submit(make("NT7S", 7_105_000, 6, "", "OHF2800"), t_flush + Duration::from_secs(60)));
        assert_eq!(deduper.pending_len(), 1);

        // After 5 minutes on 20m with UNCHANGED freq & mode: suppressed until 1 hour
        assert!(!deduper.submit(make("NT7S", 14_116_600, 12, "", "OHF2800"), t_flush + Duration::from_secs(300)));
        assert!(!deduper.submit(make("NT7S", 14_116_500, 12, "", "OHF2800"), t_flush + Duration::from_secs(3599)));

        // After 5 minutes on 20m with CHANGED frequency (>= 500 Hz): accepted
        assert!(deduper.submit(make("NT7S", 14_118_000, 9, "", "OHF2800"), t_flush + Duration::from_secs(300)));
        let snap2 = deduper.pending_snapshot();
        let sent2: Vec<_> = snap2.iter().map(|(k, r)| (k.clone(), r.freq_hz, r.mode.clone())).collect();
        deduper.mark_sent(&sent2, t_flush + Duration::from_secs(305));

        // After 1 hour with UNCHANGED freq & mode: accepted again
        assert!(deduper.submit(
            make("NT7S", 14_118_000, 7, "", "OHF2800"),
            t_flush + Duration::from_secs(305 + 3600)
        ));
    }

    use super::tests_support::{CaptureTransport, CapturedPackets};

    #[test]
    fn default_off_opens_no_socket_and_sends_nothing() {
        let cfg = PskReporterConfig::default();
        assert!(!cfg.enabled, "PSKReporter must be opt-in (default off)");

        let factory_calls = Arc::new(AtomicUsize::new(0));
        let calls_c = Arc::clone(&factory_calls);
        let reporter = PskReporter::start_with_transport(
            cfg,
            Duration::from_millis(10),
            0,
            move || {
                calls_c.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(CaptureTransport {
                    sent: Arc::new(Mutex::new(Vec::new())),
                }))
            },
        );
        assert!(reporter.is_none());
        assert_eq!(
            factory_calls.load(Ordering::SeqCst),
            0,
            "no socket must be opened when disabled"
        );
    }

    #[test]
    fn enabled_worker_emits_idle_monitor_and_spot_datagrams_via_mock_transport() {
        let sent: CapturedPackets = Arc::new(Mutex::new(Vec::new()));
        let sent_c = Arc::clone(&sent);
        let cfg = PskReporterConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 14739,
            mode: String::new(),
            receiver_callsign: "K5PO".into(),
            receiver_locator: "EM12ab".into(),
            decoder_software: "open-hf-2800 test".into(),
            antenna: "Dipole".into(),
            rig: "Flex 6400".into(),
            include_hdr_only: false,
        };
        let reporter = PskReporter::start_with_transport(
            cfg,
            Duration::from_millis(30),
            0,
            move || Ok(Box::new(CaptureTransport { sent: sent_c })),
        )
        .expect("enabled reporter starts");

        // Wait for at least one idle receiver-only datagram
        let deadline = Instant::now() + Duration::from_secs(2);
        while sent.lock().unwrap().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            !sent.lock().unwrap().is_empty(),
            "idle enabled reporter should send receiver-only datagram"
        );

        // Submit a spot and verify a packet carrying a sender set is emitted
        let spot = json!({
            "rx_call": "K5PO",
            "src": "NT7S",
            "rf_freq_hz": 14_116_500.0,
            "snr_db": 9.0,
            "tx_grid": "CN85",
        });
        reporter.submit_spot_json(&spot, false);

        let deadline2 = Instant::now() + Duration::from_secs(2);
        while !sent
            .lock()
            .unwrap()
            .iter()
            .any(|(_, _, b)| tests_support::packet_has_sender_data(b))
            && Instant::now() < deadline2
        {
            thread::sleep(Duration::from_millis(15));
        }
        reporter.stop();

        let packets = sent.lock().unwrap();
        assert!(packets.iter().all(|(h, p, _)| h == "127.0.0.1" && *p == 14739));
        assert!(
            packets
                .iter()
                .any(|(_, _, bytes)| tests_support::packet_has_sender_data(bytes)),
            "submitted spot should produce a sender data set"
        );
    }

    #[test]
    fn enabled_worker_pauses_when_grid_is_missing() {
        let bound = Arc::new(AtomicBool::new(false));
        let bound_c = Arc::clone(&bound);
        let cfg = PskReporterConfig {
            enabled: true,
            receiver_callsign: "K5PO".into(),
            receiver_locator: String::new(),
            ..Default::default()
        };
        let reporter = PskReporter::start_with_transport(
            cfg,
            Duration::from_millis(20),
            0,
            move || {
                bound_c.store(true, Ordering::SeqCst);
                Ok(Box::new(CaptureTransport {
                    sent: Arc::new(Mutex::new(Vec::new())),
                }))
            },
        );
        assert!(
            reporter.is_none(),
            "missing receiver locator must pause without spawning worker"
        );
        assert!(
            !bound.load(Ordering::SeqCst),
            "paused reporter must not bind a UDP socket"
        );
    }

    #[test]
    fn startup_and_flush_log_lines_name_the_target_and_spot_count() {
        assert_eq!(
            format_startup_log("K5PO", "EM26vl", "report.pskreporter.info", 4739, "", "Flex 6400"),
            "[ohf-modemd] PSKReporter: started K5PO/EM26vl -> report.pskreporter.info:4739 (mode per-spot, rig Flex 6400)"
        );
        assert_eq!(
            format_startup_log("  ", "", "127.0.0.1", 14739, "OHF2800", ""),
            "[ohf-modemd] PSKReporter: started (unset)/(unset) -> 127.0.0.1:14739 (mode OHF2800, rig (none))"
        );
        assert_eq!(
            format_flush_log("report.pskreporter.info", 4739, 0),
            "[ohf-modemd] PSKReporter: sent 0 spot(s) to report.pskreporter.info:4739 (receiver-only)"
        );
        assert_eq!(
            format_flush_log("127.0.0.1", 14739, 2),
            "[ohf-modemd] PSKReporter: sent 2 spot(s) to 127.0.0.1:14739"
        );
    }

    #[test]
    fn receiver_callsign_validation_pauses_placeholder_and_invalid_and_allows_valid() {
        for bad_call in ["N0CALL", "n0call", "N0CALL-1", "12345", "NOPE"] {
            let bound = Arc::new(AtomicBool::new(false));
            let bound_c = Arc::clone(&bound);
            let cfg = PskReporterConfig {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 14739,
                receiver_callsign: bad_call.into(),
                receiver_locator: "EM12ab".into(),
                ..Default::default()
            };
            assert!(
                cfg.normalized_receiver().callsign.is_empty(),
                "{bad_call} must normalize to empty receiver callsign"
            );
            let reporter = PskReporter::start_with_transport(
                cfg,
                Duration::from_millis(20),
                0,
                move || {
                    bound_c.store(true, Ordering::SeqCst);
                    Ok(Box::new(CaptureTransport {
                        sent: Arc::new(Mutex::new(Vec::new())),
                    }))
                },
            );
            assert!(
                reporter.is_none(),
                "invalid receiver callsign {bad_call} must pause without spawning worker"
            );
            assert!(
                !bound.load(Ordering::SeqCst),
                "invalid receiver callsign {bad_call} must not bind a UDP socket"
            );
        }

        for (raw, expected) in [("K5PO", "K5PO"), ("K5PO-1", "K5PO"), ("k5po-0", "K5PO")] {
            let sent = Arc::new(Mutex::new(Vec::new()));
            let sent_c = Arc::clone(&sent);
            let cfg = PskReporterConfig {
                enabled: true,
                host: "127.0.0.1".into(),
                port: 14739,
                receiver_callsign: raw.into(),
                receiver_locator: "EM12ab".into(),
                ..Default::default()
            };
            assert_eq!(cfg.normalized_receiver().callsign, expected);
            let reporter = PskReporter::start_with_transport(
                cfg,
                Duration::from_millis(20),
                0,
                move || Ok(Box::new(CaptureTransport { sent: sent_c })),
            )
            .expect("valid receiver callsign starts");

            let deadline = Instant::now() + Duration::from_secs(2);
            while sent.lock().unwrap().is_empty() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(15));
            }
            reporter.stop();
            assert!(
                !sent.lock().unwrap().is_empty(),
                "valid receiver callsign {raw} should emit datagrams"
            );
        }
    }

    #[test]
    fn udp_transport_caches_literal_ipv4_and_sends_to_loopback() {
        let receiver = UdpSocket::bind("127.0.0.1:0").expect("bind loopback receiver");
        let port = receiver.local_addr().unwrap().port();
        receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();

        let mut transport = UdpTransport::bind().expect("bind UdpTransport");
        assert!(transport.cached_target.is_none());

        transport
            .send_datagram("127.0.0.1", port, b"first")
            .expect("first send");
        let expected: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        assert_eq!(
            transport.cached_target.as_ref().map(|(_, _, a, _)| *a),
            Some(expected)
        );

        transport
            .send_datagram("127.0.0.1", port, b"second")
            .expect("second send reuses cache");
        assert_eq!(
            transport.cached_target.as_ref().map(|(_, _, a, _)| *a),
            Some(expected)
        );

        // Expired DNS cache refreshes cleanly on next send.
        if let Some(entry) = transport.cached_target.as_mut() {
            entry.3 = Instant::now() - DNS_CACHE_TTL - Duration::from_secs(1);
        }
        let refreshed = transport.resolve_target("127.0.0.1", port).expect("refresh");
        assert_eq!(refreshed, expected);
        assert!(
            transport
                .cached_target
                .as_ref()
                .is_some_and(|(_, _, _, at)| at.elapsed() < Duration::from_secs(5))
        );

        let mut buf = [0u8; 16];
        let (n1, _) = receiver.recv_from(&mut buf).expect("recv first");
        assert_eq!(&buf[..n1], b"first");
        let (n2, _) = receiver.recv_from(&mut buf).expect("recv second");
        assert_eq!(&buf[..n2], b"second");

        // IPv6 loopback (::1) works when the host has an IPv6 loopback interface.
        if let Ok(rx6) = UdpSocket::bind("[::1]:0") {
            let port6 = rx6.local_addr().unwrap().port();
            rx6.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            transport
                .send_datagram("::1", port6, b"ipv6-ok")
                .expect("IPv6 loopback send");
            let (n6, _) = rx6.recv_from(&mut buf).expect("recv IPv6");
            assert_eq!(&buf[..n6], b"ipv6-ok");
        }
    }

    #[test]
    fn stop_detaches_worker_when_send_blocks_beyond_timeout() {
        struct SlowTransport {
            entered: Arc<AtomicBool>,
        }

        impl DatagramTransport for SlowTransport {
            fn send_datagram(&mut self, _host: &str, _port: u16, _payload: &[u8]) -> io::Result<()> {
                self.entered.store(true, Ordering::SeqCst);
                thread::sleep(Duration::from_secs(4));
                Ok(())
            }
        }

        let entered = Arc::new(AtomicBool::new(false));
        let entered_c = Arc::clone(&entered);
        let cfg = PskReporterConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 14739,
            receiver_callsign: "K5PO".into(),
            receiver_locator: "EM12ab".into(),
            ..Default::default()
        };
        let reporter = PskReporter::start_with_transport(
            cfg,
            Duration::from_millis(20),
            0,
            move || Ok(Box::new(SlowTransport { entered: entered_c })),
        )
        .expect("slow mock reporter starts");

        let wait_deadline = Instant::now() + Duration::from_secs(1);
        while !entered.load(Ordering::SeqCst) && Instant::now() < wait_deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            entered.load(Ordering::SeqCst),
            "mock send_datagram should be in progress before stop()"
        );

        let t0 = Instant::now();
        reporter.stop();
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "stop() should bound wait and detach blocked worker, took {elapsed:?}"
        );

        // Calling stop() a second time must be a safe, immediate no-op.
        let t1 = Instant::now();
        reporter.stop();
        assert!(
            t1.elapsed() < Duration::from_millis(100),
            "second stop() should return immediately"
        );
    }

    #[test]
    fn stop_flushes_pending_spots_instead_of_dropping_them() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sent_c = Arc::clone(&sent);
        let cfg = PskReporterConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 14739,
            receiver_callsign: "K5PO".into(),
            receiver_locator: "EM12ab".into(),
            ..Default::default()
        };
        // Hour-long interval: no periodic flush can happen during the test.
        let reporter = PskReporter::start_with_transport(
            cfg,
            Duration::from_secs(3600),
            0,
            move || Ok(Box::new(CaptureTransport { sent: sent_c })),
        )
        .expect("starts");
        reporter.submit_spot_json(
            &json!({
                "src": "NT7S-7",
                "rf_freq_hz": 14_116_500.0,
                "snr_db": 6.0,
                "mode": "OHF2800",
                "tx_grid": "CN85",
            }),
            false,
        );
        thread::sleep(Duration::from_millis(150)); // let the worker take it off the channel
        assert!(sent.lock().unwrap().is_empty(), "no periodic flush yet");
        reporter.stop();

        let pkts = sent.lock().unwrap();
        assert_eq!(pkts.len(), 1, "stop must send the pending batch once");
        let bytes = &pkts[0].2;
        let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
        assert!(has(b"NT7S"), "spot must be in the final datagram");
        assert!(!has(b"NT7S-7"), "SSID must not be reported");
    }

    #[test]
    fn filter_rejects_n0call_sender_and_sub_lf_freq_and_handles_compound_ssid() {
        // Placeholder N0CALL must never be spotted as a sender either.
        for bad_src in ["N0CALL", "n0call-7", "N0CALL-0"] {
            let spot = json!({
                "src": bad_src,
                "rf_freq_hz": 14_145_000.0,
                "snr_db": 5.0,
                "mode": "OHF2800",
            });
            assert!(
                filter_spot_json(&spot, "K5PO", "", false, 1_770_000_000).is_none(),
                "{bad_src} sender must be rejected"
            );
        }

        // Bogus baseband/audio frequency (< 100 kHz) must be rejected; 2200m (136 kHz) passes.
        let audio_spot = json!({
            "src": "NT7S",
            "rf_freq_hz": 1_500.0,
            "snr_db": 5.0,
        });
        assert!(filter_spot_json(&audio_spot, "K5PO", "", false, 1_770_000_000).is_none());
        let lf_spot = json!({
            "src": "NT7S",
            "rf_freq_hz": 136_000.0,
            "snr_db": 5.0,
        });
        assert!(filter_spot_json(&lf_spot, "K5PO", "", false, 1_770_000_000).is_some());

        // Compound callsign with SSID strips SSID while keeping slash prefix/suffix.
        let compound = json!({
            "src": "VE3/W1AW/P-7",
            "rf_freq_hz": 14_145_000.0,
            "snr_db": 10.0,
            "mode": "ohf500",
        });
        let cand = filter_spot_json(&compound, "K5PO", "", false, 1_770_000_000)
            .expect("compound callsign passes");
        assert_eq!(cand.sender_callsign, "VE3/W1AW/P");
        assert_eq!(cand.snr_db, 2); // 10.0 - 7.8 = 2.2 -> 2
    }

    #[test]
    fn deduper_prunes_stale_pending_spots_and_caps_pending_queue() {
        let mut deduper = SpotDeduper::new();
        let make_cand = |idx: usize| SpotCandidate {
            sender_callsign: format!("K{idx}TST"),
            base_callsign: format!("K{idx}TST"),
            rf_freq_hz: 14_145_000,
            band: "20m".into(),
            snr_db: 5,
            mode: "OHF2800".into(),
            sender_locator: String::new(),
            flow_start_secs: 1_770_000_000,
        };

        // Pending spot older than PENDING_MAX_AGE is pruned cleanly.
        assert!(deduper.submit(make_cand(1), Duration::from_secs(10)));
        assert_eq!(deduper.pending_len(), 1);
        deduper.prune_stale_pending(Duration::from_secs(10) + PENDING_MAX_AGE + Duration::from_secs(1));
        assert_eq!(deduper.pending_len(), 0);

        // Queue length never exceeds PENDING_MAX_ENTRIES and evicts the oldest entry.
        for i in 0..(PENDING_MAX_ENTRIES + 25) {
            assert!(deduper.submit(make_cand(i), Duration::from_secs(100 + i as u64)));
        }
        assert_eq!(deduper.pending_len(), PENDING_MAX_ENTRIES);
        let keys: Vec<String> = deduper
            .pending_snapshot()
            .into_iter()
            .map(|((call, _), _)| call)
            .collect();
        assert!(!keys.contains(&"K0TST".to_owned()), "oldest entry must be evicted");
        assert!(
            keys.contains(&format!("K{}TST", PENDING_MAX_ENTRIES + 24)),
            "newest entry must be retained"
        );
    }

    #[test]
    fn effective_target_matches_what_the_reporter_sends_to() {
        assert_eq!(effective_target("", 0), (DEFAULT_HOST.to_owned(), DEFAULT_PORT));
        assert_eq!(effective_target("  \t", 14739), (DEFAULT_HOST.to_owned(), 14739));
        assert_eq!(effective_target("127.0.0.1", 0), ("127.0.0.1".to_owned(), DEFAULT_PORT));
        let cfg = PskReporterConfig {
            host: String::new(),
            port: 0,
            ..Default::default()
        };
        assert_eq!(
            (cfg.effective_host(), cfg.effective_port()),
            effective_target(&cfg.host, cfg.port),
            "startup JSONL and the reporter must agree on the collector"
        );
    }

    #[test]
    fn event_sink_records_paused_started_flushed_and_send_error_events() {
        let events: Arc<Mutex<Vec<JsonMap<String, JsonValue>>>> = Arc::new(Mutex::new(Vec::new()));
        let make_sink = || -> PskEventSink {
            let ev = Arc::clone(&events);
            Arc::new(move |m| ev.lock().unwrap().push(m))
        };

        // 1. Paused on missing grid
        let paused_cfg = PskReporterConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 14739,
            receiver_callsign: "K5PO".into(),
            receiver_locator: String::new(),
            ..Default::default()
        };
        assert!(PskReporter::start_with_transport_and_sink(
            paused_cfg,
            Duration::from_millis(50),
            0,
            Some(make_sink()),
            || Ok(Box::new(CaptureTransport {
                sent: Arc::new(Mutex::new(Vec::new())),
            })),
        )
        .is_none());
        {
            let ev = events.lock().unwrap();
            assert_eq!(ev.len(), 1);
            assert_eq!(ev[0].get("status").and_then(JsonValue::as_str), Some("paused"));
            assert_eq!(
                ev[0].get("reason").and_then(JsonValue::as_str),
                Some("missing_callsign_or_grid")
            );
        }
        events.lock().unwrap().clear();

        // 2. Started + receiver-only flush + spot flush on stop
        let sent: CapturedPackets = Arc::new(Mutex::new(Vec::new()));
        let sent_c = Arc::clone(&sent);
        let ok_cfg = PskReporterConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port: 14739,
            receiver_callsign: "K5PO".into(),
            receiver_locator: "EM26vl".into(),
            rig: "Flex 8600".into(),
            ..Default::default()
        };
        let reporter = PskReporter::start_with_transport_and_sink(
            ok_cfg,
            Duration::from_millis(40),
            0,
            Some(make_sink()),
            move || Ok(Box::new(CaptureTransport { sent: sent_c })),
        )
        .expect("starts");

        // Wait for at least one periodic receiver-only flush
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.get("status").and_then(JsonValue::as_str) == Some("flushed"))
            {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        reporter.submit_spot_json(
            &json!({
                "src": "N9BAV",
                "rf_freq_hz": 14_146_150.0,
                "snr_db": 12.0,
                "mode": "OHF500",
                "tx_grid": "EM12gt",
            }),
            false,
        );
        thread::sleep(Duration::from_millis(80));
        reporter.stop();

        let ev = events.lock().unwrap();
        assert_eq!(ev[0].get("status").and_then(JsonValue::as_str), Some("started"));
        assert_eq!(ev[0].get("callsign").and_then(JsonValue::as_str), Some("K5PO"));
        assert_eq!(ev[0].get("grid").and_then(JsonValue::as_str), Some("EM26vl"));
        assert!(
            ev.iter().any(|e| {
                e.get("status").and_then(JsonValue::as_str) == Some("flushed")
                    && e.get("receiver_only").and_then(JsonValue::as_bool) == Some(true)
            }),
            "must log receiver-only flush: {ev:?}"
        );
        assert!(
            ev.iter().any(|e| {
                e.get("status").and_then(JsonValue::as_str) == Some("flushed")
                    && e.get("spots_sent").and_then(JsonValue::as_u64) == Some(1)
                    && e.get("spot_calls")
                        .and_then(JsonValue::as_array)
                        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some("N9BAV")))
            }),
            "must log spot flush with N9BAV: {ev:?}"
        );
    }
}
