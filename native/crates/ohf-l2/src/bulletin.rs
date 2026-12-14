//! FLAMP-style multicast bulletin protocol (`StreamId::Bulletin = 13`).
//!
//! Splits a broadcast bulletin (up to 64 KiB, optionally zstd-compressed) into
//! self-contained numbered blocks sent over `FrameType::Dgram` to any `#TALKGROUP`
//! or broadcast target (`QST`, `ALL`, `CQ`). Receiving stations assemble blocks in
//! any order, request only missing block indices via compact `op="req"` fill requests,
//! and the sender (or any station holding the completed bulletin, in attended mode)
//! rebroadcasts the union of requested missing blocks in one pass.

use std::collections::{BTreeMap, BTreeSet};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use ciborium::Value as CborValue;
use ohf_phy::framing::crc16_ccitt;
use ohf_proto::{MAX_BULLETIN_BLOCKS, MAX_BULLETIN_BYTES};
use sha2::{Digest, Sha256};

use crate::callsign::CallsignAddress;
use crate::cbor::{
    cbor_as_bool, cbor_as_bytes, cbor_as_i64, cbor_as_str, cbor_dumps, cbor_kv, cbor_loads,
    cbor_map_get, compress_payload, decompress_payload_bounded, CodecError, COMP_NONE,
};
use crate::clock::MonoTime;

pub const MAX_BULLETIN_TITLE_BYTES: usize = 64;
pub const MAX_FILL_REQ_INDICES: usize = 64;
pub const MAX_ACTIVE_RX_BULLETINS: usize = 16;
pub const MAX_ACTIVE_TX_BULLETINS: usize = 16;
pub const DEFAULT_BULLETIN_BLOCK_WIDE: usize = 384;
pub const DEFAULT_BULLETIN_BLOCK_NARROW: usize = 128;

/// Wire operations carried inside `FrameType::Dgram` with `stream_id = StreamId::Bulletin (13)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BulletinOp {
    /// `orig` is the bulletin's author. It travels on the wire so that a station other than the
    /// author can rebroadcast header/blocks (attended fills) and receivers still file them under
    /// the author's bulletin. Empty means "unknown": receivers fall back to the frame's `src`.
    Header {
        bid: u16,
        orig: String,
        title: String,
        total_bytes: u32,
        total_blocks: u16,
        block_size: u16,
        comp: u8,
        sha8: [u8; 8],
    },
    Block {
        bid: u16,
        orig: String,
        idx: u16,
        total_blocks: u16,
        data: Vec<u8>,
    },
    FillReq {
        bid: u16,
        orig: String,
        want_header: bool,
        missing: Vec<u16>,
    },
}

fn push_orig(m: &mut Vec<(CborValue, CborValue)>, orig: &str) {
    let o = orig.trim().to_ascii_uppercase();
    if !o.is_empty() {
        m.push(cbor_kv("orig", CborValue::Text(o)));
    }
}

/// Optional `orig` (bulletin author) on `hdr` / `blk`: uppercase, must parse as a callsign,
/// otherwise empty (receiver then falls back to the frame's `src`).
fn parse_orig(entries: &[(CborValue, CborValue)]) -> String {
    cbor_map_get(entries, "orig")
        .and_then(cbor_as_str)
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty() && CallsignAddress::parse(s).is_ok_and(|a| !a.broadcast))
        .unwrap_or_default()
}

pub fn pack_bulletin_op(op: &BulletinOp) -> Result<Vec<u8>, CodecError> {
    let map = match op {
        BulletinOp::Header {
            bid,
            orig,
            title,
            total_bytes,
            total_blocks,
            block_size,
            comp,
            sha8,
        } => {
            let short_title: String = title.chars().take(MAX_BULLETIN_TITLE_BYTES).collect();
            let mut m = vec![
                cbor_kv("op", CborValue::Text("hdr".into())),
                cbor_kv("bid", CborValue::Integer((*bid as u64).into())),
            ];
            push_orig(&mut m, orig);
            m.extend([
                cbor_kv("title", CborValue::Text(short_title)),
                cbor_kv("size", CborValue::Integer((*total_bytes as u64).into())),
                cbor_kv("nblk", CborValue::Integer((*total_blocks as u64).into())),
                cbor_kv("bsz", CborValue::Integer((*block_size as u64).into())),
                cbor_kv("comp", CborValue::Integer((*comp as u64).into())),
                cbor_kv("sha8", CborValue::Bytes(sha8.to_vec())),
            ]);
            CborValue::Map(m)
        }
        BulletinOp::Block {
            bid,
            orig,
            idx,
            total_blocks,
            data,
        } => {
            let mut m = vec![
                cbor_kv("op", CborValue::Text("blk".into())),
                cbor_kv("bid", CborValue::Integer((*bid as u64).into())),
            ];
            push_orig(&mut m, orig);
            m.extend([
                cbor_kv("idx", CborValue::Integer((*idx as u64).into())),
                cbor_kv("nblk", CborValue::Integer((*total_blocks as u64).into())),
                cbor_kv("data", CborValue::Bytes(data.clone())),
            ]);
            CborValue::Map(m)
        }
        BulletinOp::FillReq {
            bid,
            orig,
            want_header,
            missing,
        } => {
            let arr: Vec<CborValue> = missing
                .iter()
                .take(MAX_FILL_REQ_INDICES)
                .map(|&i| CborValue::Integer((i as u64).into()))
                .collect();
            CborValue::Map(vec![
                cbor_kv("op", CborValue::Text("req".into())),
                cbor_kv("bid", CborValue::Integer((*bid as u64).into())),
                cbor_kv("orig", CborValue::Text(orig.trim().to_ascii_uppercase())),
                cbor_kv("hdr", CborValue::Bool(*want_header)),
                cbor_kv("miss", CborValue::Array(arr)),
            ])
        }
    };
    cbor_dumps(&map)
}

pub fn unpack_bulletin_op(raw: &[u8]) -> Result<BulletinOp, CodecError> {
    let val = cbor_loads(raw)?;
    let CborValue::Map(entries) = val else {
        return Err(CodecError::CborDecode("bulletin frame must be a CBOR map".into()));
    };
    let op_s = cbor_map_get(&entries, "op")
        .and_then(cbor_as_str)
        .ok_or_else(|| CodecError::CborDecode("bulletin missing 'op'".into()))?;
    let bid = cbor_map_get(&entries, "bid")
        .and_then(cbor_as_i64)
        .and_then(|n| u16::try_from(n).ok())
        .ok_or_else(|| CodecError::CborDecode("bulletin invalid 'bid'".into()))?;

    match op_s {
        "hdr" => {
            let title = cbor_map_get(&entries, "title")
                .and_then(cbor_as_str)
                .unwrap_or("")
                .chars()
                .take(MAX_BULLETIN_TITLE_BYTES)
                .collect();
            let total_bytes = cbor_map_get(&entries, "size")
                .and_then(cbor_as_i64)
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| CodecError::CborDecode("bulletin invalid 'size'".into()))?;
            if total_bytes == 0 || (total_bytes as usize) > MAX_BULLETIN_BYTES {
                return Err(CodecError::CborDecode(format!(
                    "bulletin size {total_bytes} out of range (1..={MAX_BULLETIN_BYTES})"
                )));
            }
            let total_blocks = cbor_map_get(&entries, "nblk")
                .and_then(cbor_as_i64)
                .and_then(|n| u16::try_from(n).ok())
                .filter(|&n| (1..=MAX_BULLETIN_BLOCKS).contains(&n))
                .ok_or_else(|| CodecError::CborDecode("bulletin invalid 'nblk'".into()))?;
            let block_size = cbor_map_get(&entries, "bsz")
                .and_then(cbor_as_i64)
                .and_then(|n| u16::try_from(n).ok())
                .filter(|&n| (16..=1024).contains(&n))
                .ok_or_else(|| CodecError::CborDecode("bulletin invalid 'bsz'".into()))?;
            let comp = cbor_map_get(&entries, "comp")
                .and_then(cbor_as_i64)
                .and_then(|n| u8::try_from(n).ok())
                .unwrap_or(COMP_NONE);
            let sha_slice = cbor_map_get(&entries, "sha8")
                .and_then(cbor_as_bytes)
                .filter(|b| b.len() == 8)
                .ok_or_else(|| CodecError::CborDecode("bulletin missing 8-byte 'sha8'".into()))?;
            let mut sha8 = [0u8; 8];
            sha8.copy_from_slice(sha_slice);
            Ok(BulletinOp::Header {
                bid,
                orig: parse_orig(&entries),
                title,
                total_bytes,
                total_blocks,
                block_size,
                comp,
                sha8,
            })
        }
        "blk" => {
            let total_blocks = cbor_map_get(&entries, "nblk")
                .and_then(cbor_as_i64)
                .and_then(|n| u16::try_from(n).ok())
                .filter(|&n| (1..=MAX_BULLETIN_BLOCKS).contains(&n))
                .ok_or_else(|| CodecError::CborDecode("bulletin block invalid 'nblk'".into()))?;
            let idx = cbor_map_get(&entries, "idx")
                .and_then(cbor_as_i64)
                .and_then(|n| u16::try_from(n).ok())
                .filter(|&i| i < total_blocks)
                .ok_or_else(|| CodecError::CborDecode("bulletin block invalid 'idx'".into()))?;
            let data = cbor_map_get(&entries, "data")
                .and_then(cbor_as_bytes)
                .filter(|b| !b.is_empty() && b.len() <= 1024)
                .ok_or_else(|| CodecError::CborDecode("bulletin block invalid 'data'".into()))?
                .to_vec();
            Ok(BulletinOp::Block {
                bid,
                orig: parse_orig(&entries),
                idx,
                total_blocks,
                data,
            })
        }
        "req" => {
            let orig = cbor_map_get(&entries, "orig")
                .and_then(cbor_as_str)
                .map(|s| s.trim().to_ascii_uppercase())
                .unwrap_or_default();
            let want_header = cbor_map_get(&entries, "hdr")
                .and_then(cbor_as_bool)
                .unwrap_or(false);
            let mut missing = Vec::new();
            if let Some(CborValue::Array(arr)) = cbor_map_get(&entries, "miss") {
                for item in arr.iter().take(MAX_FILL_REQ_INDICES) {
                    if let Some(n) = cbor_as_i64(item).and_then(|v| u16::try_from(v).ok()) {
                        if n < MAX_BULLETIN_BLOCKS && !missing.contains(&n) {
                            missing.push(n);
                        }
                    }
                }
            }
            missing.sort_unstable();
            Ok(BulletinOp::FillReq {
                bid,
                orig,
                want_header,
                missing,
            })
        }
        other => Err(CodecError::CborDecode(format!(
            "unknown bulletin op {other:?}"
        ))),
    }
}

/// Prepared outbound (or locally completed) multicast bulletin that can answer fill requests.
#[derive(Debug, Clone)]
pub struct TxBulletin {
    pub bid: u16,
    pub orig: String,
    pub dst: String,
    pub title: String,
    pub total_bytes: u32,
    pub total_blocks: u16,
    pub block_size: u16,
    pub comp: u8,
    pub sha8: [u8; 8],
    pub blocks: Vec<Vec<u8>>,
    pub pending_fill_blocks: BTreeSet<u16>,
    pub pending_want_header: bool,
    pub updated_at: MonoTime,
}

impl TxBulletin {
    pub fn prepare(
        orig: &str,
        dst: &str,
        title: &str,
        raw_payload: &[u8],
        block_size: usize,
        compress: bool,
        now: MonoTime,
    ) -> Result<Self, String> {
        if raw_payload.is_empty() {
            return Err("bulletin payload must not be empty".into());
        }
        if raw_payload.len() > MAX_BULLETIN_BYTES {
            return Err(format!(
                "bulletin size {} bytes exceeds maximum {} bytes (64 KiB)",
                raw_payload.len(),
                MAX_BULLETIN_BYTES
            ));
        }
        let bsz = block_size.clamp(64, 768);
        let digest = Sha256::digest(raw_payload);
        let mut sha8 = [0u8; 8];
        sha8.copy_from_slice(&digest[..8]);

        let (wire_body, comp) = if compress {
            compress_payload(raw_payload, true, 4)
        } else {
            (raw_payload.to_vec(), COMP_NONE)
        };

        let blocks: Vec<Vec<u8>> = wire_body.chunks(bsz).map(|c| c.to_vec()).collect();
        if blocks.is_empty() || blocks.len() > MAX_BULLETIN_BLOCKS as usize {
            return Err(format!(
                "bulletin requires {} blocks (max {MAX_BULLETIN_BLOCKS})",
                blocks.len()
            ));
        }
        let short_title: String = title.trim().chars().take(MAX_BULLETIN_TITLE_BYTES).collect();
        let mut id_seed = Vec::with_capacity(orig.len() + short_title.len() + 8);
        id_seed.extend_from_slice(orig.trim().to_ascii_uppercase().as_bytes());
        id_seed.extend_from_slice(short_title.as_bytes());
        id_seed.extend_from_slice(&sha8);
        let bid = crc16_ccitt(&id_seed).max(1);

        Ok(Self {
            bid,
            orig: orig.trim().to_ascii_uppercase(),
            dst: dst.trim().to_ascii_uppercase(),
            title: short_title,
            total_bytes: raw_payload.len() as u32,
            total_blocks: blocks.len() as u16,
            block_size: bsz as u16,
            comp,
            sha8,
            blocks,
            pending_fill_blocks: BTreeSet::new(),
            pending_want_header: false,
            updated_at: now,
        })
    }

    pub fn pack_header(&self) -> Result<Vec<u8>, CodecError> {
        pack_bulletin_op(&BulletinOp::Header {
            bid: self.bid,
            orig: self.orig.clone(),
            title: self.title.clone(),
            total_bytes: self.total_bytes,
            total_blocks: self.total_blocks,
            block_size: self.block_size,
            comp: self.comp,
            sha8: self.sha8,
        })
    }

    pub fn pack_block(&self, idx: u16) -> Option<Result<Vec<u8>, CodecError>> {
        let data = self.blocks.get(idx as usize)?;
        Some(pack_bulletin_op(&BulletinOp::Block {
            bid: self.bid,
            orig: self.orig.clone(),
            idx,
            total_blocks: self.total_blocks,
            data: data.clone(),
        }))
    }
}

/// Inbound multicast bulletin being reassembled from out-of-order blocks.
#[derive(Debug, Clone)]
pub struct RxBulletin {
    pub bid: u16,
    pub orig: String,
    pub dst: String,
    pub title: String,
    pub has_header: bool,
    pub total_bytes: u32,
    pub total_blocks: u16,
    pub block_size: u16,
    pub comp: u8,
    pub sha8: [u8; 8],
    pub blocks: BTreeMap<u16, Vec<u8>>,
    pub completed: bool,
    pub updated_at: MonoTime,
}

impl RxBulletin {
    pub fn missing_blocks(&self) -> Vec<u16> {
        (0..self.total_blocks)
            .filter(|i| !self.blocks.contains_key(i))
            .collect()
    }

    #[allow(clippy::type_complexity)]
    fn try_assemble(&self) -> Option<Result<(Vec<u8>, String, bool), String>> {
        if !self.has_header || self.total_blocks == 0 {
            return None;
        }
        if self.blocks.len() < self.total_blocks as usize {
            return None;
        }
        let mut wire = Vec::new();
        for idx in 0..self.total_blocks {
            let chunk = self.blocks.get(&idx)?;
            wire.extend_from_slice(chunk);
        }
        let raw = match decompress_payload_bounded(&wire, self.comp, MAX_BULLETIN_BYTES) {
            Ok(b) => b,
            Err(e) => return Some(Err(format!("decompression failed: {e}"))),
        };
        if raw.len() != self.total_bytes as usize {
            return Some(Err(format!(
                "size mismatch: header declared {}, got {}",
                self.total_bytes,
                raw.len()
            )));
        }
        let digest = Sha256::digest(&raw);
        let sha_ok = digest[..8] == self.sha8;
        let sha_hex = format!("{:x}", digest);
        Some(Ok((raw, sha_hex, sha_ok)))
    }
}

/// High-level event emitted to daemon API clients on bulletin TX/RX/fill activity.
#[derive(Debug, Clone)]
pub struct BulletinEvent {
    pub phase: String,
    pub bid: u16,
    pub orig: String,
    pub dst: String,
    pub title: String,
    pub total_blocks: u16,
    pub received_blocks: u16,
    pub missing_blocks: Vec<u16>,
    pub want_header: bool,
    pub total_bytes: u32,
    pub sha256_hex: Option<String>,
    pub sha_ok: Option<bool>,
    pub data_b64: Option<String>,
    pub requester: Option<String>,
    pub snr_db: Option<f32>,
    pub error: Option<String>,
}

/// `(originator callsign, bid)`: a bid is only a CRC-16, so two stations can share one.
type BulletinKey = (String, u16);

fn bulletin_key(orig: &str, bid: u16) -> BulletinKey {
    (orig.trim().to_ascii_uppercase(), bid)
}

/// Bounded manager for active inbound & outbound multicast bulletins.
///
/// Both maps are keyed by `(originator, bid)`, never by `bid` alone: a station may hold its own
/// outbound bulletin and a completed copy of someone else's bulletin with the same 16-bit bid.
#[derive(Debug, Default)]
pub struct BulletinManager {
    tx_bulletins: BTreeMap<BulletinKey, TxBulletin>,
    rx_bulletins: BTreeMap<BulletinKey, RxBulletin>,
}

impl BulletinManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_tx(&mut self, b: TxBulletin) {
        let key = bulletin_key(&b.orig, b.bid);
        if self.tx_bulletins.len() >= MAX_ACTIVE_TX_BULLETINS && !self.tx_bulletins.contains_key(&key) {
            if let Some(oldest) = self
                .tx_bulletins
                .iter()
                .min_by_key(|(_, v)| v.updated_at)
                .map(|(k, _)| k.clone())
            {
                self.tx_bulletins.remove(&oldest);
            }
        }
        self.tx_bulletins.insert(key, b);
    }

    pub fn get_tx(&self, orig: &str, bid: u16) -> Option<&TxBulletin> {
        self.tx_bulletins.get(&bulletin_key(orig, bid))
    }

    pub fn get_rx(&self, orig: &str, bid: u16) -> Option<&RxBulletin> {
        self.rx_bulletins.get(&bulletin_key(orig, bid))
    }

    /// Resolve which locally held bulletin `bid` refers to. With an originator the match is exact;
    /// without one it succeeds only when exactly one held bulletin has that bid.
    fn resolve_tx_key(&self, orig: Option<&str>, bid: u16) -> Result<BulletinKey, String> {
        if let Some(o) = orig.map(str::trim).filter(|o| !o.is_empty()) {
            let key = bulletin_key(o, bid);
            return if self.tx_bulletins.contains_key(&key) {
                Ok(key)
            } else {
                Err(format!(
                    "no local bulletin bid={bid} from {} available to fill",
                    key.0
                ))
            };
        }
        let matches: Vec<&BulletinKey> = self.tx_bulletins.keys().filter(|k| k.1 == bid).collect();
        match matches.as_slice() {
            [] => Err(format!("no local bulletin with bid={bid} available to fill")),
            [one] => Ok((*one).clone()),
            many => Err(format!(
                "bid={bid} is held from several originators ({}); specify which one",
                many.iter().map(|k| k.0.as_str()).collect::<Vec<_>>().join(", ")
            )),
        }
    }

    /// Build a compact `op="req"` payload for an incomplete inbound bulletin.
    pub fn build_fill_request(&self, orig: &str, bid: u16) -> Result<Vec<u8>, String> {
        let key = bulletin_key(orig, bid);
        let rx = self
            .rx_bulletins
            .get(&key)
            .ok_or_else(|| format!("no inbound bulletin bid={bid} from {}", key.0))?;
        if rx.completed {
            return Err(format!("bulletin bid={bid} is already complete"));
        }
        let missing = rx.missing_blocks();
        let want_header = !rx.has_header;
        if missing.is_empty() && !want_header {
            return Err(format!("bulletin bid={bid} has no missing blocks"));
        }
        pack_bulletin_op(&BulletinOp::FillReq {
            bid,
            orig: rx.orig.clone(),
            want_header,
            missing,
        })
        .map_err(|e| e.to_string())
    }

    /// Collect encoded CBOR frames for requested missing blocks of a TX (or completed) bulletin.
    ///
    /// `orig` selects whose bulletin `bid` is; `None` works only if one held bulletin has that bid.
    /// If `explicit_blocks` is empty and `!include_header`, drains the accumulated incoming fill
    /// requests recorded on that bulletin.
    pub fn collect_fills(
        &mut self,
        orig: Option<&str>,
        bid: u16,
        explicit_blocks: &[u16],
        include_header: bool,
    ) -> Result<(String, Vec<Vec<u8>>), String> {
        let key = self.resolve_tx_key(orig, bid)?;
        let tx = self
            .tx_bulletins
            .get_mut(&key)
            .ok_or_else(|| format!("no local bulletin with bid={bid} available to fill"))?;
        let mut want_hdr = include_header;
        let mut indices: BTreeSet<u16> = BTreeSet::new();
        if explicit_blocks.is_empty() && !include_header {
            want_hdr = tx.pending_want_header;
            indices = std::mem::take(&mut tx.pending_fill_blocks);
            tx.pending_want_header = false;
        } else {
            for &i in explicit_blocks {
                if i < tx.total_blocks {
                    indices.insert(i);
                }
            }
        }
        if !want_hdr && indices.is_empty() {
            return Err(format!("no missing blocks requested for bulletin bid={bid}"));
        }
        let mut frames = Vec::new();
        if want_hdr {
            frames.push(tx.pack_header().map_err(|e| e.to_string())?);
        }
        for idx in indices {
            if let Some(res) = tx.pack_block(idx) {
                frames.push(res.map_err(|e| e.to_string())?);
            }
        }
        Ok((tx.dst.clone(), frames))
    }

    /// Ingest an inbound `BulletinOp` from `(src, dst)` and return any progress/completion/fill_req event.
    ///
    /// Header and block frames are filed under the bulletin's author (`orig` on the wire), which
    /// differs from `src` when another station rebroadcasts fills; `src` is used only when the
    /// frame carries no valid `orig`.
    pub fn on_rx_op(
        &mut self,
        src: &str,
        dst: &str,
        op: BulletinOp,
        snr_db: Option<f32>,
        now: MonoTime,
    ) -> Option<BulletinEvent> {
        let src_up = src.trim().to_ascii_uppercase();
        let dst_up = dst.trim().to_ascii_uppercase();
        let author = |orig: &str| {
            let o = orig.trim().to_ascii_uppercase();
            if o.is_empty() {
                src_up.clone()
            } else {
                o
            }
        };

        match op {
            BulletinOp::FillReq {
                bid,
                orig,
                want_header,
                missing,
            } => {
                let target = self.resolve_tx_key(Some(&orig).filter(|o| !o.is_empty()).map(String::as_str), bid).ok();
                if let Some(tx) = target.and_then(|k| self.tx_bulletins.get_mut(&k)) {
                    if want_header {
                        tx.pending_want_header = true;
                    }
                    for &idx in &missing {
                        if idx < tx.total_blocks {
                            tx.pending_fill_blocks.insert(idx);
                        }
                    }
                    tx.updated_at = now;
                    return Some(BulletinEvent {
                        phase: "fill_req".into(),
                        bid,
                        orig: tx.orig.clone(),
                        dst: dst_up,
                        title: tx.title.clone(),
                        total_blocks: tx.total_blocks,
                        received_blocks: tx.total_blocks,
                        missing_blocks: tx.pending_fill_blocks.iter().copied().collect(),
                        want_header: tx.pending_want_header,
                        total_bytes: tx.total_bytes,
                        sha256_hex: None,
                        sha_ok: None,
                        data_b64: None,
                        requester: Some(src_up),
                        snr_db,
                        error: None,
                    });
                }
                // Still surface overheard fill requests for UI visibility
                Some(BulletinEvent {
                    phase: "fill_req".into(),
                    bid,
                    orig,
                    dst: dst_up,
                    title: String::new(),
                    total_blocks: 0,
                    received_blocks: 0,
                    missing_blocks: missing,
                    want_header,
                    total_bytes: 0,
                    sha256_hex: None,
                    sha_ok: None,
                    data_b64: None,
                    requester: Some(src_up),
                    snr_db,
                    error: None,
                })
            }
            BulletinOp::Header {
                bid,
                orig,
                title,
                total_bytes,
                total_blocks,
                block_size,
                comp,
                sha8,
            } => {
                let author = author(&orig);
                self.evict_rx_if_full(&author, bid);
                let key = (author.clone(), bid);
                let rx = self.rx_bulletins.entry(key).or_insert_with(|| RxBulletin {
                    bid,
                    orig: author.clone(),
                    dst: dst_up.clone(),
                    title: title.clone(),
                    has_header: false,
                    total_bytes,
                    total_blocks,
                    block_size,
                    comp,
                    sha8,
                    blocks: BTreeMap::new(),
                    completed: false,
                    updated_at: now,
                });
                if rx.completed {
                    return None;
                }
                rx.title = title;
                rx.has_header = true;
                rx.total_bytes = total_bytes;
                rx.total_blocks = total_blocks;
                rx.block_size = block_size;
                rx.comp = comp;
                rx.sha8 = sha8;
                rx.updated_at = now;
                // Drop any stray block index >= total_blocks
                rx.blocks.retain(|&i, _| i < total_blocks);
                self.finalize_or_progress(author, bid, snr_db, now)
            }
            BulletinOp::Block {
                bid,
                orig,
                idx,
                total_blocks,
                data,
            } => {
                let author = author(&orig);
                self.evict_rx_if_full(&author, bid);
                let key = (author.clone(), bid);
                let rx = self.rx_bulletins.entry(key).or_insert_with(|| RxBulletin {
                    bid,
                    orig: author.clone(),
                    dst: dst_up.clone(),
                    title: String::new(),
                    has_header: false,
                    total_bytes: 0,
                    total_blocks,
                    block_size: 0,
                    comp: COMP_NONE,
                    sha8: [0u8; 8],
                    blocks: BTreeMap::new(),
                    completed: false,
                    updated_at: now,
                });
                if rx.completed {
                    return None;
                }
                if rx.total_blocks == 0 {
                    rx.total_blocks = total_blocks;
                }
                if idx < rx.total_blocks {
                    rx.blocks.insert(idx, data);
                    rx.updated_at = now;
                }
                self.finalize_or_progress(author, bid, snr_db, now)
            }
        }
    }

    fn evict_rx_if_full(&mut self, author: &str, bid: u16) {
        if self.rx_bulletins.len() < MAX_ACTIVE_RX_BULLETINS
            || self.rx_bulletins.contains_key(&(author.to_owned(), bid))
        {
            return;
        }
        if let Some((oldest_k, _)) = self
            .rx_bulletins
            .iter()
            .min_by_key(|(_, v)| v.updated_at)
            .map(|(k, v)| (k.clone(), v.updated_at))
        {
            self.rx_bulletins.remove(&oldest_k);
        }
    }

    fn finalize_or_progress(
        &mut self,
        author: String,
        bid: u16,
        snr_db: Option<f32>,
        now: MonoTime,
    ) -> Option<BulletinEvent> {
        let key = (author, bid);
        let assembled = self.rx_bulletins.get(&key)?.try_assemble();
        let rx = self.rx_bulletins.get_mut(&key)?;
        // A failed assembly (bad decompression, size or SHA mismatch) must stay retryable: discard
        // the received blocks, keep the header, and leave `completed == false` so fill requests and
        // rebroadcasts can deliver a clean set.
        let fail = |rx: &mut RxBulletin, sha256_hex: Option<String>, err: String| {
            rx.blocks.clear();
            rx.completed = false;
            rx.updated_at = now;
            BulletinEvent {
                phase: "error".into(),
                bid: rx.bid,
                orig: rx.orig.clone(),
                dst: rx.dst.clone(),
                title: rx.title.clone(),
                total_blocks: rx.total_blocks,
                received_blocks: 0,
                missing_blocks: rx.missing_blocks(),
                want_header: !rx.has_header,
                total_bytes: rx.total_bytes,
                sha256_hex,
                sha_ok: Some(false),
                data_b64: None,
                requester: None,
                snr_db,
                error: Some(format!("{err}; received blocks discarded, request fills to retry")),
            }
        };
        match assembled {
            Some(Ok((raw, sha_hex, true))) => {
                rx.completed = true;
                // Cache completed bulletin in tx_bulletins so this station can also serve attended fills!
                let blocks: Vec<Vec<u8>> = (0..rx.total_blocks)
                    .filter_map(|i| rx.blocks.get(&i).cloned())
                    .collect();
                let completed_tx = TxBulletin {
                    bid: rx.bid,
                    orig: rx.orig.clone(),
                    dst: rx.dst.clone(),
                    title: rx.title.clone(),
                    total_bytes: rx.total_bytes,
                    total_blocks: rx.total_blocks,
                    block_size: rx.block_size,
                    comp: rx.comp,
                    sha8: rx.sha8,
                    blocks,
                    pending_fill_blocks: BTreeSet::new(),
                    pending_want_header: false,
                    updated_at: now,
                };
                let ev = BulletinEvent {
                    phase: "complete".into(),
                    bid: rx.bid,
                    orig: rx.orig.clone(),
                    dst: rx.dst.clone(),
                    title: rx.title.clone(),
                    total_blocks: rx.total_blocks,
                    received_blocks: rx.total_blocks,
                    missing_blocks: Vec::new(),
                    want_header: false,
                    total_bytes: rx.total_bytes,
                    sha256_hex: Some(sha_hex),
                    sha_ok: Some(true),
                    data_b64: Some(B64.encode(&raw)),
                    requester: None,
                    snr_db,
                    error: None,
                };
                self.register_tx(completed_tx);
                Some(ev)
            }
            Some(Ok((_, sha_hex, false))) => Some(fail(
                rx,
                Some(sha_hex),
                "SHA-256 verification failed on assembled bulletin".into(),
            )),
            Some(Err(err)) => Some(fail(rx, None, err)),
            None => Some(BulletinEvent {
                phase: "progress".into(),
                bid: rx.bid,
                orig: rx.orig.clone(),
                dst: rx.dst.clone(),
                title: rx.title.clone(),
                total_blocks: rx.total_blocks,
                received_blocks: rx.blocks.len() as u16,
                missing_blocks: rx.missing_blocks(),
                want_header: !rx.has_header,
                total_bytes: rx.total_bytes,
                sha256_hex: None,
                sha_ok: None,
                data_b64: None,
                requester: None,
                snr_db,
                error: None,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulletin_multicast_with_dropped_block_fill_request_and_reassembly() {
        let t0 = MonoTime::from_secs_f64(100.0);
        let mut payload = String::from("ARES PNW WEATHER ADVISORY:\n");
        for i in 0..45u32 {
            let h = i.wrapping_mul(2654435761);
            payload.push_str(&format!(
                "STA-{i:02} GRID=CN{:02} WIND={:02}KT BARO={:.1}MB CODE={:08X}\n",
                10 + (h % 89),
                15 + (h / 7 % 55),
                985.0 + ((h % 400) as f64) * 0.1,
                h ^ 0xA5A5_1357
            ));
        }
        let payload = payload.into_bytes();
        let tx_b = TxBulletin::prepare(
            "NT7S",
            "#PNWNET",
            "PNW_WX.TXT",
            &payload,
            128,
            true,
            t0,
        )
        .unwrap();
        assert!(tx_b.total_blocks >= 3, "got {} blocks", tx_b.total_blocks);
        let bid = tx_b.bid;

        let mut sender_mgr = BulletinManager::new();
        sender_mgr.register_tx(tx_b.clone());

        let mut rx_mgr = BulletinManager::new();

        // Deliver header and all blocks EXCEPT block 1 (simulating QSB fade!)
        let hdr_raw = tx_b.pack_header().unwrap();
        let hdr_op = unpack_bulletin_op(&hdr_raw).unwrap();
        let ev0 = rx_mgr
            .on_rx_op("NT7S", "#PNWNET", hdr_op, Some(12.0), t0)
            .unwrap();
        assert_eq!(ev0.phase, "progress");

        for idx in 0..tx_b.total_blocks {
            if idx == 1 {
                continue;
            }
            let blk_raw = tx_b.pack_block(idx).unwrap().unwrap();
            let blk_op = unpack_bulletin_op(&blk_raw).unwrap();
            let ev = rx_mgr
                .on_rx_op("NT7S", "#PNWNET", blk_op, Some(11.0), t0)
                .unwrap();
            assert_eq!(ev.phase, "progress");
            assert!(ev.missing_blocks.contains(&1));
        }

        // Receiver builds compact FLAMP-style fill request for ONLY block [1]
        let req_raw = rx_mgr.build_fill_request("NT7S", bid).unwrap();
        let req_op = unpack_bulletin_op(&req_raw).unwrap();
        match &req_op {
            BulletinOp::FillReq {
                bid: b,
                missing,
                want_header,
                ..
            } => {
                assert_eq!(*b, bid);
                assert_eq!(missing, &vec![1]);
                assert!(!want_header);
            }
            other => panic!("expected FillReq, got {other:?}"),
        }

        // Sender ingests FillReq and generates ONLY block 1
        let fill_ev = sender_mgr
            .on_rx_op("W7AW", "#PNWNET", req_op, Some(9.5), t0)
            .unwrap();
        assert_eq!(fill_ev.phase, "fill_req");
        assert_eq!(fill_ev.missing_blocks, vec![1]);

        let (fill_dst, fill_frames) = sender_mgr.collect_fills(None, bid, &[], false).unwrap();
        assert_eq!(fill_dst, "#PNWNET");
        assert_eq!(fill_frames.len(), 1);

        // Receiver ingests block 1 -> completes bit-exact with SHA-256 PASS!
        let blk1_op = unpack_bulletin_op(&fill_frames[0]).unwrap();
        let done = rx_mgr
            .on_rx_op("NT7S", "#PNWNET", blk1_op, Some(10.0), t0)
            .unwrap();
        assert_eq!(done.phase, "complete");
        assert_eq!(done.sha_ok, Some(true));
        let decoded = B64.decode(done.data_b64.as_ref().unwrap()).unwrap();
        assert_eq!(decoded, payload);
    }

    #[test]
    fn bulletin_rejects_oversized_and_out_of_order_before_header_works() {
        let t0 = MonoTime::from_secs_f64(100.0);
        let big = vec![b'A'; MAX_BULLETIN_BYTES + 1];
        assert!(TxBulletin::prepare("NT7S", "QST", "BIG", &big, 256, false, t0).is_err());

        // Block arrives BEFORE header -> still assembles once header arrives!
        let payload = b"Short emergency bulletin text for out-of-order test.".to_vec();
        let tx_b = TxBulletin::prepare("NT7S", "QST", "EMCOMM", &payload, 128, false, t0).unwrap();
        let mut rx_mgr = BulletinManager::new();
        let blk0 = unpack_bulletin_op(&tx_b.pack_block(0).unwrap().unwrap()).unwrap();
        let ev1 = rx_mgr.on_rx_op("NT7S", "QST", blk0, None, t0).unwrap();
        assert_eq!(ev1.phase, "progress");
        assert!(ev1.want_header);

        let hdr = unpack_bulletin_op(&tx_b.pack_header().unwrap()).unwrap();
        let ev2 = rx_mgr.on_rx_op("NT7S", "QST", hdr, None, t0).unwrap();
        assert_eq!(ev2.phase, "complete");
        assert_eq!(ev2.sha_ok, Some(true));
    }

    fn multi_block_payload() -> Vec<u8> {
        let mut p = String::new();
        for i in 0..60u32 {
            let h = i.wrapping_mul(2654435761);
            p.push_str(&format!("LINE-{i:03} CODE={h:08X} {:08X}\n", h ^ 0x5A5A_1234));
        }
        p.into_bytes()
    }

    fn deliver(mgr: &mut BulletinManager, src: &str, frame: &[u8], t: MonoTime) -> Option<BulletinEvent> {
        mgr.on_rx_op(src, "#PNWNET", unpack_bulletin_op(frame).unwrap(), None, t)
    }

    #[test]
    fn fill_rebroadcast_by_third_station_completes_authors_bulletin() {
        let t0 = MonoTime::from_secs_f64(100.0);
        let payload = multi_block_payload();
        let tx_b = TxBulletin::prepare("NT7S", "#PNWNET", "NET.TXT", &payload, 128, false, t0).unwrap();
        assert!(tx_b.total_blocks >= 3);
        let bid = tx_b.bid;

        // W7AW hears everything and caches a completed copy.
        let mut helper = BulletinManager::new();
        deliver(&mut helper, "NT7S", &tx_b.pack_header().unwrap(), t0);
        let mut last = None;
        for i in 0..tx_b.total_blocks {
            last = deliver(&mut helper, "NT7S", &tx_b.pack_block(i).unwrap().unwrap(), t0);
        }
        assert_eq!(last.unwrap().phase, "complete");
        assert!(helper.get_tx("NT7S", bid).is_some());

        // K7ABC misses block 1.
        let mut rx = BulletinManager::new();
        deliver(&mut rx, "NT7S", &tx_b.pack_header().unwrap(), t0);
        for i in (0..tx_b.total_blocks).filter(|&i| i != 1) {
            deliver(&mut rx, "NT7S", &tx_b.pack_block(i).unwrap().unwrap(), t0);
        }

        // W7AW (not the author) rebroadcasts block 1; the frame's src is W7AW.
        let (_, frames) = helper.collect_fills(Some("NT7S"), bid, &[1], false).unwrap();
        assert_eq!(frames.len(), 1);
        let done = deliver(&mut rx, "W7AW", &frames[0], t0).unwrap();
        assert_eq!(done.phase, "complete", "helper fill must complete NT7S's bulletin");
        assert_eq!(done.orig, "NT7S");
        assert!(rx.get_rx("W7AW", bid).is_none(), "no stray entry under the helper's callsign");
    }

    #[test]
    fn same_bid_from_two_originators_is_kept_apart() {
        let t0 = MonoTime::from_secs_f64(100.0);
        let mut own = TxBulletin::prepare("NT7S", "#PNWNET", "MINE", b"own bulletin body", 128, false, t0).unwrap();
        let mut other = TxBulletin::prepare("W7AW", "#EMCOMM", "THEIRS", b"someone else's body", 128, false, t0).unwrap();
        own.bid = 4242;
        other.bid = 4242;
        let mut mgr = BulletinManager::new();
        mgr.register_tx(own);
        mgr.register_tx(other);
        assert_eq!(mgr.get_tx("NT7S", 4242).unwrap().title, "MINE");
        assert_eq!(mgr.get_tx("W7AW", 4242).unwrap().title, "THEIRS");

        // Without an originator the bid is ambiguous rather than silently picking one.
        let err = mgr.collect_fills(None, 4242, &[0], false).unwrap_err();
        assert!(err.contains("NT7S") && err.contains("W7AW"), "{err}");

        // A fill request for W7AW's bulletin lands only on W7AW's copy.
        let req = pack_bulletin_op(&BulletinOp::FillReq {
            bid: 4242,
            orig: "W7AW".into(),
            want_header: true,
            missing: vec![0],
        })
        .unwrap();
        let ev = deliver(&mut mgr, "K7ABC", &req, t0).unwrap();
        assert_eq!(ev.orig, "W7AW");
        assert!(mgr.get_tx("NT7S", 4242).unwrap().pending_fill_blocks.is_empty());
        let (dst, frames) = mgr.collect_fills(Some("W7AW"), 4242, &[], false).unwrap();
        assert_eq!(dst, "#EMCOMM");
        match unpack_bulletin_op(&frames[0]).unwrap() {
            BulletinOp::Header { title, orig, .. } => {
                assert_eq!(title, "THEIRS");
                assert_eq!(orig, "W7AW");
            }
            other => panic!("expected header, got {other:?}"),
        }
    }

    #[test]
    fn failed_assembly_discards_blocks_and_stays_retryable() {
        let t0 = MonoTime::from_secs_f64(100.0);
        let payload = multi_block_payload();
        let tx_b = TxBulletin::prepare("NT7S", "#PNWNET", "NET.TXT", &payload, 128, false, t0).unwrap();
        let bid = tx_b.bid;
        let mut rx = BulletinManager::new();
        deliver(&mut rx, "NT7S", &tx_b.pack_header().unwrap(), t0);
        let n = tx_b.total_blocks;
        for i in 0..n - 1 {
            deliver(&mut rx, "NT7S", &tx_b.pack_block(i).unwrap().unwrap(), t0);
        }
        // Last block arrives with wrong content (same length) -> SHA mismatch.
        let mut bad = tx_b.blocks[(n - 1) as usize].clone();
        bad[0] ^= 0xFF;
        let bad_frame = pack_bulletin_op(&BulletinOp::Block {
            bid,
            orig: "NT7S".into(),
            idx: n - 1,
            total_blocks: n,
            data: bad,
        })
        .unwrap();
        let err = deliver(&mut rx, "NT7S", &bad_frame, t0).unwrap();
        assert_eq!(err.phase, "error");
        assert_eq!(err.sha_ok, Some(false));
        assert!(!rx.get_rx("NT7S", bid).unwrap().completed);
        assert_eq!(rx.get_rx("NT7S", bid).unwrap().blocks.len(), 0);
        assert!(rx.build_fill_request("NT7S", bid).is_ok(), "a fill request must still be possible");

        // A clean rebroadcast now completes it.
        let mut last = None;
        for i in 0..n {
            last = deliver(&mut rx, "NT7S", &tx_b.pack_block(i).unwrap().unwrap(), t0);
        }
        let done = last.unwrap();
        assert_eq!(done.phase, "complete");
        assert_eq!(done.sha_ok, Some(true));
    }
}
