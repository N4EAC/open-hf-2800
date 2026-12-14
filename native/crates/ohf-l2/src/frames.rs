//! Layer 2 Wire v2 (`0x32`) frame packing, unpacking, and partial `DATA_BURST` salvage.
//!
//! Direct bit-exact port of `modem/open_hf_l2/frames.py`.

use ciborium::Value as CborValue;
use ohf_phy::framing::{crc16_ccitt, crc32_ieee};
use thiserror::Error;

use crate::callsign::{pack_callsign_8b, unpack_callsign_8b, CallsignAddress, CallsignError};
use crate::cbor::{
    cbor_as_bool, cbor_as_f64, cbor_as_i64, cbor_as_str, cbor_dumps, cbor_kv, cbor_loads,
    cbor_map_get, CodecError, COMP_NONE,
};

pub const L2_MAGIC_VER: u8 = 0x32;
pub const L2_HDR_BYTES: usize = 24;
pub const DGRAM_HDR_BYTES: usize = 22;
pub const SACK_BIN_BYTES: usize = 8;
pub const SUBFRAME_HDR_BYTES: usize = 6;
pub const MAX_BURST_SUBFRAMES: usize = 16;

pub const FLAG_COMP_MASK: u8 = 0x03;
pub const FLAG_FIN: u8 = 0x04;
pub const FLAG_ACK_REQ: u8 = 0x04;
pub const FLAG_EOT_ID: u8 = 0x08;
pub const FLAG_URGENT: u8 = 0x10;
pub const FLAG_RV_SHIFT: u8 = 5;
pub const FLAG_RV_MASK: u8 = 0x03;
pub const FLAG_NARROW: u8 = 0x80;
pub const FLAG_TX_EPOCH: u8 = 0x80;

#[derive(Debug, Error)]
pub enum FrameError {
    #[error(transparent)]
    Callsign(#[from] CallsignError),
    #[error(transparent)]
    Codec(#[from] CodecError),
    #[error("L2 frame too short ({0} bytes)")]
    TooShort(usize),
    #[error("unsupported L2 version: 0x{0:02x}")]
    UnsupportedVersion(u8),
    #[error("unknown L2 frame type: 0x{0:02x}")]
    UnknownFrameType(u8),
    #[error("DATA_BURST must carry 1..={MAX_BURST_SUBFRAMES} subframes, got {0}")]
    InvalidSubframeCount(usize),
    #[error("corrupt DATA_BURST directory or subframe CRC")]
    CorruptDataBurst,
    #[error("DATA frame missing 4-byte stream offset")]
    MissingStreamOffset,
    #[error("control frame CBOR body must be a map")]
    NonMapControlBody,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameType {
    Connect = 0x01,
    ConnAck = 0x02,
    Data = 0x03,
    Sack = 0x04,
    StreamResume = 0x05,
    Dgram = 0x06,
    IdFrame = 0x07,
    Disconnect = 0x08,
    ConnBusy = 0x09,
    DataBurst = 0x0A,
    QsyReq = 0x0B,
    QsyAck = 0x0C,
}

impl FrameType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x01 => Some(Self::Connect),
            0x02 => Some(Self::ConnAck),
            0x03 => Some(Self::Data),
            0x04 => Some(Self::Sack),
            0x05 => Some(Self::StreamResume),
            0x06 => Some(Self::Dgram),
            0x07 => Some(Self::IdFrame),
            0x08 => Some(Self::Disconnect),
            0x09 => Some(Self::ConnBusy),
            0x0A => Some(Self::DataBurst),
            0x0B => Some(Self::QsyReq),
            0x0C => Some(Self::QsyAck),
            _ => None,
        }
    }
}

/// One independently CRC-32-checked stream chunk inside a `FrameType::DataBurst`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubFrame {
    pub stream_id: u8,
    pub flags: u8,
    pub stream_offset: u32,
    pub payload: Vec<u8>,
}

impl SubFrame {
    pub fn comp_alg(&self) -> u8 {
        self.flags & FLAG_COMP_MASK
    }
    pub fn is_fin(&self) -> bool {
        (self.flags & FLAG_FIN) != 0
    }
    pub fn is_urgent(&self) -> bool {
        (self.flags & FLAG_URGENT) != 0
    }
    pub fn tx_epoch(&self) -> u8 {
        u8::from((self.flags & FLAG_TX_EPOCH) != 0)
    }
}

/// Decoded Layer 2 protocol frame (L2 Wire v2 `0x32`).
#[derive(Debug, Clone, PartialEq)]
pub struct L2Frame {
    pub ftype: FrameType,
    pub src: CallsignAddress,
    pub dst: CallsignAddress,
    pub seq: u16,
    pub stream_id: u8,
    pub flags: u8,
    pub session_id: u16,
    pub stream_offset: u32,
    pub payload: Vec<u8>,
    pub subframes: Vec<SubFrame>,
    /// Ordered CBOR map entries for control frames (`CONNECT`, `CONN_ACK`, `CONN_BUSY`, `SACK`, etc.).
    pub meta: Vec<(CborValue, CborValue)>,
}

impl L2Frame {
    pub fn new(ftype: FrameType, src: CallsignAddress, dst: CallsignAddress) -> Self {
        Self {
            ftype,
            src,
            dst,
            seq: 0,
            stream_id: 0,
            flags: 0,
            session_id: 0,
            stream_offset: 0,
            payload: Vec::new(),
            subframes: Vec::new(),
            meta: Vec::new(),
        }
    }

    pub fn comp_alg(&self) -> u8 {
        self.flags & FLAG_COMP_MASK
    }
    pub fn is_fin(&self) -> bool {
        (self.flags & FLAG_FIN) != 0
    }
    pub fn is_ack_req(&self) -> bool {
        self.ftype == FrameType::Dgram && (self.flags & FLAG_ACK_REQ) != 0
    }
    pub fn is_urgent(&self) -> bool {
        (self.flags & FLAG_URGENT) != 0
    }
    pub fn is_narrow(&self) -> bool {
        (self.flags & FLAG_NARROW) != 0
    }
    pub fn tx_epoch(&self) -> u8 {
        u8::from((self.flags & FLAG_TX_EPOCH) != 0)
    }
    pub fn rv(&self) -> u8 {
        (self.flags >> FLAG_RV_SHIFT) & FLAG_RV_MASK
    }

    pub fn meta_get(&self, key: &str) -> Option<&CborValue> {
        cbor_map_get(&self.meta, key)
    }
}

/// Helper builder for L2 `flags` byte matching Python `make_flags(...)`.
#[derive(Debug, Clone, Copy, Default)]
pub struct FrameFlags {
    pub comp_alg: u8,
    pub fin: bool,
    pub eot_id: bool,
    pub urgent: bool,
    pub rv: u8,
    pub ack_req: bool,
    pub narrow: bool,
    pub tx_epoch: u8,
}

impl FrameFlags {
    pub fn to_u8(self) -> u8 {
        let mut f = self.comp_alg & FLAG_COMP_MASK;
        if self.fin || self.ack_req {
            f |= FLAG_FIN;
        }
        if self.eot_id {
            f |= FLAG_EOT_ID;
        }
        if self.urgent {
            f |= FLAG_URGENT;
        }
        f |= (self.rv & FLAG_RV_MASK) << FLAG_RV_SHIFT;
        if self.narrow || (self.tx_epoch & 1) != 0 {
            f |= FLAG_NARROW;
        }
        f
    }
}

#[allow(clippy::too_many_arguments)]
pub fn make_flags(
    comp_alg: u8,
    fin: bool,
    eot_id: bool,
    urgent: bool,
    rv: u8,
    ack_req: bool,
    narrow: bool,
    tx_epoch: u8,
) -> u8 {
    FrameFlags {
        comp_alg,
        fin,
        eot_id,
        urgent,
        rv,
        ack_req,
        narrow,
        tx_epoch,
    }
    .to_u8()
}

pub fn make_flags_default() -> u8 {
    COMP_NONE
}

/// Serialize `L2Frame` to compact L2 Wire v2 (`0x32`) bytes.
pub fn pack_l2_frame(frame: &L2Frame) -> Result<Vec<u8>, FrameError> {
    let mut flags_out = frame.flags;
    let mut sack_body: Option<[u8; SACK_BIN_BYTES]> = None;

    if frame.ftype == FrameType::Sack && !frame.meta.is_empty() {
        let ack_seq = cbor_map_get(&frame.meta, "ack_seq")
            .and_then(cbor_as_i64)
            .unwrap_or(0) as u16;
        let ok = cbor_map_get(&frame.meta, "ok")
            .and_then(cbor_as_bool)
            .unwrap_or(false);
        let sub_count = cbor_map_get(&frame.meta, "sub_count")
            .and_then(cbor_as_i64)
            .unwrap_or(0)
            .clamp(0, MAX_BURST_SUBFRAMES as i64) as u8;
        let default_bm: u16 = if ok && sub_count > 0 {
            if sub_count == 16 {
                0xFFFF
            } else {
                (1u16 << sub_count) - 1
            }
        } else if ok {
            1
        } else {
            0
        };
        let ack_bitmap = cbor_map_get(&frame.meta, "ack_bitmap")
            .and_then(cbor_as_i64)
            .map(|v| v as u16)
            .unwrap_or(default_bm);
        let next_rv = (cbor_map_get(&frame.meta, "next_rv")
            .and_then(cbor_as_i64)
            .unwrap_or(0) as u8)
            & 0x03;
        let rec_g_s = cbor_map_get(&frame.meta, "rec_gear")
            .and_then(cbor_as_str)
            .unwrap_or("G2")
            .to_ascii_uppercase();
        let rec_g_b = rec_g_s.as_bytes();
        let rec_g_i: u8 = if rec_g_b.len() == 2 && rec_g_b[0] == b'N' && rec_g_b[1].is_ascii_digit() {
            flags_out |= FLAG_NARROW;
            (rec_g_b[1] - b'0') & 0x07
        } else if rec_g_b.len() == 2 && rec_g_b[0] == b'G' && rec_g_b[1].is_ascii_digit() {
            (rec_g_b[1] - b'0') & 0x07
        } else {
            2
        };

        let snr_opt = cbor_map_get(&frame.meta, "snr").and_then(cbor_as_f64);
        let evm_opt = cbor_map_get(&frame.meta, "evm").and_then(cbor_as_f64);
        let has_snr = u8::from(snr_opt.is_some());
        let has_evm = u8::from(evm_opt.is_some());
        let bits = u8::from(ok)
            | (next_rv << 1)
            | ((rec_g_i & 0x07) << 3)
            | (has_snr << 6)
            | (has_evm << 7);
        let snr_i = snr_opt
            .map(|v| (v * 2.0).round_ties_even().clamp(-128.0, 127.0) as i8)
            .unwrap_or(0);
        let evm_i = evm_opt
            .map(|v| (v * 2.0).round_ties_even().clamp(-128.0, 127.0) as i8)
            .unwrap_or(0);

        let mut sb = [0u8; SACK_BIN_BYTES];
        sb[0..2].copy_from_slice(&ack_seq.to_be_bytes());
        sb[2..4].copy_from_slice(&ack_bitmap.to_be_bytes());
        sb[4] = bits;
        sb[5] = sub_count;
        sb[6] = snr_i as u8;
        sb[7] = evm_i as u8;
        sack_body = Some(sb);
    }

    let src_b = pack_callsign_8b(&frame.src);
    let dst_b = pack_callsign_8b(&frame.dst);

    if frame.ftype == FrameType::Dgram {
        let mut out = Vec::with_capacity(DGRAM_HDR_BYTES + frame.payload.len());
        out.push(L2_MAGIC_VER);
        out.push(frame.ftype as u8);
        out.push(flags_out);
        out.push(frame.stream_id);
        out.extend_from_slice(&frame.seq.to_be_bytes());
        out.extend_from_slice(&src_b);
        out.extend_from_slice(&dst_b);
        out.extend_from_slice(&frame.payload);
        return Ok(out);
    }

    let mut hdr = [0u8; L2_HDR_BYTES];
    hdr[0] = L2_MAGIC_VER;
    hdr[1] = frame.ftype as u8;
    hdr[2] = flags_out;
    hdr[3] = frame.stream_id;
    hdr[4..6].copy_from_slice(&frame.seq.to_be_bytes());
    hdr[6..8].copy_from_slice(&frame.session_id.to_be_bytes());
    hdr[8..16].copy_from_slice(&src_b);
    hdr[16..24].copy_from_slice(&dst_b);

    match frame.ftype {
        FrameType::Data => {
            let mut out = Vec::with_capacity(L2_HDR_BYTES + 4 + frame.payload.len());
            out.extend_from_slice(&hdr);
            out.extend_from_slice(&frame.stream_offset.to_be_bytes());
            out.extend_from_slice(&frame.payload);
            Ok(out)
        }
        FrameType::DataBurst => {
            let subs = &frame.subframes;
            if subs.is_empty() || subs.len() > MAX_BURST_SUBFRAMES {
                return Err(FrameError::InvalidSubframeCount(subs.len()));
            }
            let mut dir_prefix = Vec::with_capacity(1 + 2 * subs.len());
            dir_prefix.push(subs.len() as u8);
            for sf in subs {
                dir_prefix.extend_from_slice(&(sf.payload.len() as u16).to_be_bytes());
            }
            let mut crc_in = Vec::with_capacity(L2_HDR_BYTES + dir_prefix.len());
            crc_in.extend_from_slice(&hdr);
            crc_in.extend_from_slice(&dir_prefix);
            let dir_crc = crc16_ccitt(&crc_in);

            let mut out = crc_in;
            out.extend_from_slice(&dir_crc.to_be_bytes());
            for sf in subs {
                let mut sf_body = Vec::with_capacity(SUBFRAME_HDR_BYTES + sf.payload.len());
                sf_body.push(sf.stream_id);
                sf_body.push(sf.flags);
                sf_body.extend_from_slice(&sf.stream_offset.to_be_bytes());
                sf_body.extend_from_slice(&sf.payload);
                let sf_crc = crc32_ieee(&sf_body);
                out.extend_from_slice(&sf_body);
                out.extend_from_slice(&sf_crc.to_be_bytes());
            }
            Ok(out)
        }
        _ => {
            if let Some(sb) = sack_body {
                let mut out = Vec::with_capacity(L2_HDR_BYTES + SACK_BIN_BYTES);
                out.extend_from_slice(&hdr);
                out.extend_from_slice(&sb);
                return Ok(out);
            }
            let mut out = Vec::from(hdr);
            if !frame.meta.is_empty() {
                let body = cbor_dumps(&CborValue::Map(frame.meta.clone()))?;
                out.extend_from_slice(&body);
            }
            Ok(out)
        }
    }
}

/// Result of attempting partial `DATA_BURST` salvage when outer PHY CRC-32 failed.
#[derive(Debug, Clone)]
pub struct PartialBurstResult {
    pub header_frame: L2Frame,
    pub ack_bitmap: u16,
    pub sub_count: usize,
    pub valid_subframes: Vec<(usize, SubFrame)>,
}

/// Parse a `DATA_BURST` even when outer PHY CRC-32 failed, returning all subframes whose own CRC-32 passed.
pub fn unpack_partial_data_burst(raw: &[u8]) -> Option<PartialBurstResult> {
    if raw.len() < L2_HDR_BYTES + 3 {
        return None;
    }
    let ver = raw[0];
    let ft_i = raw[1];
    if ver != L2_MAGIC_VER || ft_i != FrameType::DataBurst as u8 {
        return None;
    }
    let flags = raw[2];
    let sid = raw[3];
    let seq = u16::from_be_bytes([raw[4], raw[5]]);
    let sess_id = u16::from_be_bytes([raw[6], raw[7]]);
    let sub_count = raw[L2_HDR_BYTES] as usize;
    if sub_count == 0 || sub_count > MAX_BURST_SUBFRAMES {
        return None;
    }
    let dir_end = L2_HDR_BYTES + 1 + 2 * sub_count;
    if raw.len() < dir_end + 2 {
        return None;
    }
    let rx_dir_crc = u16::from_be_bytes([raw[dir_end], raw[dir_end + 1]]);
    if rx_dir_crc != crc16_ccitt(&raw[..dir_end]) {
        return None;
    }
    let src = unpack_callsign_8b(&raw[8..16]).ok()?;
    let dst = unpack_callsign_8b(&raw[16..24]).ok()?;

    let mut sub_lens = Vec::with_capacity(sub_count);
    for i in 0..sub_count {
        let off = L2_HDR_BYTES + 1 + 2 * i;
        sub_lens.push(u16::from_be_bytes([raw[off], raw[off + 1]]) as usize);
    }

    let mut pos = dir_end + 2;
    let mut valid_subframes = Vec::new();
    let mut ack_bitmap: u16 = 0;
    for (i, slen) in sub_lens.into_iter().enumerate() {
        let body_len = SUBFRAME_HDR_BYTES + slen;
        let end_pos = pos + body_len + 4;
        if end_pos > raw.len() {
            break;
        }
        let sf_body = &raw[pos..pos + body_len];
        let rx_crc = u32::from_be_bytes([
            raw[pos + body_len],
            raw[pos + body_len + 1],
            raw[pos + body_len + 2],
            raw[pos + body_len + 3],
        ]);
        if rx_crc == crc32_ieee(sf_body) {
            let sf_sid = sf_body[0];
            let sf_flags = sf_body[1];
            let sf_off = u32::from_be_bytes([sf_body[2], sf_body[3], sf_body[4], sf_body[5]]);
            valid_subframes.push((
                i,
                SubFrame {
                    stream_id: sf_sid,
                    flags: sf_flags,
                    stream_offset: sf_off,
                    payload: sf_body[SUBFRAME_HDR_BYTES..].to_vec(),
                },
            ));
            ack_bitmap |= 1u16 << i;
        }
        pos = end_pos;
    }

    let header_frame = L2Frame {
        ftype: FrameType::DataBurst,
        src,
        dst,
        seq,
        stream_id: sid,
        flags,
        session_id: sess_id,
        stream_offset: 0,
        payload: Vec::new(),
        subframes: valid_subframes.iter().map(|(_, sf)| sf.clone()).collect(),
        meta: Vec::new(),
    };
    Some(PartialBurstResult {
        header_frame,
        ack_bitmap,
        sub_count,
        valid_subframes,
    })
}

/// Deserialize L2 Wire v2 (`0x32`) bytes into `L2Frame`.
pub fn unpack_l2_frame(raw: &[u8]) -> Result<L2Frame, FrameError> {
    if raw.len() >= DGRAM_HDR_BYTES && raw[0] == L2_MAGIC_VER && raw[1] == FrameType::Dgram as u8 {
        let flags = raw[2];
        let sid = raw[3];
        let seq = u16::from_be_bytes([raw[4], raw[5]]);
        let src = unpack_callsign_8b(&raw[6..14])?;
        let dst = unpack_callsign_8b(&raw[14..22])?;
        return Ok(L2Frame {
            ftype: FrameType::Dgram,
            src,
            dst,
            seq,
            stream_id: sid,
            flags,
            session_id: 0,
            stream_offset: 0,
            payload: raw[DGRAM_HDR_BYTES..].to_vec(),
            subframes: Vec::new(),
            meta: Vec::new(),
        });
    }

    if raw.len() < L2_HDR_BYTES {
        return Err(FrameError::TooShort(raw.len()));
    }
    let ver = raw[0];
    if ver != L2_MAGIC_VER {
        return Err(FrameError::UnsupportedVersion(ver));
    }
    let ftype = FrameType::from_u8(raw[1]).ok_or(FrameError::UnknownFrameType(raw[1]))?;
    let flags = raw[2];
    let sid = raw[3];
    let seq = u16::from_be_bytes([raw[4], raw[5]]);
    let sess_id = u16::from_be_bytes([raw[6], raw[7]]);
    let src = unpack_callsign_8b(&raw[8..16])?;
    let dst = unpack_callsign_8b(&raw[16..24])?;
    let rest = &raw[L2_HDR_BYTES..];

    match ftype {
        FrameType::Data => {
            if rest.len() < 4 {
                return Err(FrameError::MissingStreamOffset);
            }
            let offset = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]);
            Ok(L2Frame {
                ftype,
                src,
                dst,
                seq,
                stream_id: sid,
                flags,
                session_id: sess_id,
                stream_offset: offset,
                payload: rest[4..].to_vec(),
                subframes: Vec::new(),
                meta: Vec::new(),
            })
        }
        FrameType::DataBurst => {
            let parsed = unpack_partial_data_burst(raw).ok_or(FrameError::CorruptDataBurst)?;
            if parsed.valid_subframes.len() != parsed.sub_count {
                return Err(FrameError::CorruptDataBurst);
            }
            Ok(parsed.header_frame)
        }
        FrameType::Sack if rest.len() == SACK_BIN_BYTES => {
            let ack_seq = u16::from_be_bytes([rest[0], rest[1]]);
            let ack_bitmap = u16::from_be_bytes([rest[2], rest[3]]);
            let bits = rest[4];
            let sub_count = rest[5];
            let snr_i = rest[6] as i8;
            let evm_i = rest[7] as i8;
            let rec_g_i = (bits >> 3) & 0x07;
            let rec_g_str = if (flags & FLAG_NARROW) != 0 && rec_g_i > 0 {
                format!("N{rec_g_i}")
            } else {
                format!("G{rec_g_i}")
            };
            let mut meta = vec![
                cbor_kv("ack_seq", CborValue::Integer(ack_seq.into())),
                cbor_kv("ack_bitmap", CborValue::Integer(ack_bitmap.into())),
                cbor_kv("sub_count", CborValue::Integer(sub_count.into())),
                cbor_kv("ok", CborValue::Bool((bits & 0x01) != 0)),
                cbor_kv("next_rv", CborValue::Integer(((bits >> 1) & 0x03).into())),
                cbor_kv("rec_gear", CborValue::Text(rec_g_str)),
            ];
            if (bits & 0x40) != 0 {
                let snr_db = ((snr_i as f64) / 2.0 * 10.0).round() / 10.0;
                meta.push(cbor_kv("snr", CborValue::Float(snr_db)));
            }
            if (bits & 0x80) != 0 {
                let evm_db = ((evm_i as f64) / 2.0 * 10.0).round() / 10.0;
                meta.push(cbor_kv("evm", CborValue::Float(evm_db)));
            }
            Ok(L2Frame {
                ftype,
                src,
                dst,
                seq,
                stream_id: sid,
                flags,
                session_id: sess_id,
                stream_offset: 0,
                payload: Vec::new(),
                subframes: Vec::new(),
                meta,
            })
        }
        _ => {
            let meta = if rest.is_empty() {
                Vec::new()
            } else {
                match cbor_loads(rest)? {
                    CborValue::Map(m) => m,
                    _ => return Err(FrameError::NonMapControlBody),
                }
            };
            Ok(L2Frame {
                ftype,
                src,
                dst,
                seq,
                stream_id: sid,
                flags,
                session_id: sess_id,
                stream_offset: 0,
                payload: Vec::new(),
                subframes: Vec::new(),
                meta,
            })
        }
    }
}
