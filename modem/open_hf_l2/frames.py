"""Layer 2 Wire v2 (`0x32`) frame definitions for open-hf-2800.

All Layer 2 frames ride inside the L1 v2 BurstHeader + QC-LDPC/IR-HARQ PHY payload.
Every frame except DGRAM carries a 24-byte fixed header:
  - ver (1B = 0x32), ftype (1B), flags (1B), stream_id (1B), seq (2B), session_id (2B),
    src (8B: 11-char base-38 + 4b SSID), dst (8B: 11-char base-38 + 4b SSID).
DGRAM is connectionless, so its header leaves out session_id (22 bytes).

Frame types:
  - CONNECT / CONN_ACK / CONN_BUSY / DISCONNECT: 1-RTT session setup, explicit busy reject (#3), graceful close
  - DATA: Single reliable stream chunk (32-bit offset + optional zstd/zlib; used for URGENT chat & single chunks)
  - DATA_BURST: Multi-subframe aggregated bulk burst (1..16 independently CRC-32-checked subframes + CRC-16 directory, #11)
  - SACK: Compact 32-byte binary ACK/NACK (1 single G2/N1 codeword!) carrying 16-bit selective ACK bitmap + HARQ RV + SNR/EVM/rec_gear
  - STREAM_RESUME: Explicit byte-offset resume handshake for interrupted transfers
  - DGRAM: Best-effort FEC-only datagram (CQ, APRS/telemetry, QSO, zero ARQ)
  - ID_FRAME: Explicit 47 CFR § 97.119 cleartext ASCII station ID
"""

from __future__ import annotations

from dataclasses import dataclass, field
from enum import IntEnum
import struct
from typing import Any
import zlib

from .callsign import CallsignAddress, pack_callsign_8b, unpack_callsign_8b
from .cbor_codec import COMP_NONE, cbor_dumps, cbor_loads


L2_MAGIC_VER = 0x32  # Version 3, Subversion 2 (Wave 4: session_id, CONN_BUSY, DATA_BURST, 8B 11-char addresses)
# Fixed 24-byte L2 header:
#   ver (B) | ftype (B) | flags (B) | stream_id (B) | seq (H) | session_id (H) | src (8s) | dst (8s)
_L2_HDR_FMT = ">BBBBHH8s8s"
L2_HDR_BYTES = struct.calcsize(_L2_HDR_FMT)
assert L2_HDR_BYTES == 24
# DGRAM header: the same fields without session_id
_DGRAM_HDR_FMT = ">BBBBH8s8s"
DGRAM_HDR_BYTES = struct.calcsize(_DGRAM_HDR_FMT)
assert DGRAM_HDR_BYTES == 22

# Compact 8-byte binary SACK body (total SACK = 32 B -> exact 1 single G2 or N1 codeword!):
#   ack_seq (H, 2B) | ack_bitmap (H, 2B: bit i = subframe i decoded OK) |
#   sack_bits (B, 1B: bit0=ok, bits1..2=next_rv, bits3..5=rec_gear 0..7, bit6=has_snr, bit7=has_evm) |
#   sub_count (B, 1B: 0=single-frame SACK, 1..16=DATA_BURST subframe count) |
#   snr_half_db (b, 1B signed int8 in 0.5 dB steps: -64.0..+63.5 dB) |
#   evm_half_db (b, 1B signed int8 in 0.5 dB steps: -64.0..+63.5 dB)
_SACK_BIN_FMT = ">HHBBbb"
_SACK_BIN_BYTES = struct.calcsize(_SACK_BIN_FMT)
assert _SACK_BIN_BYTES == 8
assert L2_HDR_BYTES + _SACK_BIN_BYTES == 32

# Per-subframe fixed header inside DATA_BURST: stream_id (1B) | sub_flags (1B) | stream_offset (4B)
_SUBFRAME_HDR_FMT = ">BBI"
_SUBFRAME_HDR_BYTES = struct.calcsize(_SUBFRAME_HDR_FMT)
assert _SUBFRAME_HDR_BYTES == 6
MAX_BURST_SUBFRAMES = 16


def _crc16_ccitt(data: bytes) -> int:
    crc = 0xFFFF
    for b in data:
        crc ^= b << 8
        for _ in range(8):
            crc = (((crc << 1) ^ 0x1021) & 0xFFFF) if (crc & 0x8000) else ((crc << 1) & 0xFFFF)
    return crc


class FrameType(IntEnum):
    CONNECT = 0x01
    CONN_ACK = 0x02
    DATA = 0x03
    SACK = 0x04
    STREAM_RESUME = 0x05
    DGRAM = 0x06
    ID_FRAME = 0x07
    DISCONNECT = 0x08
    CONN_BUSY = 0x09
    DATA_BURST = 0x0A
    QSY_REQ = 0x0B   # Rust ohf-modemd only (coordinated CAT QSY proposal)
    QSY_ACK = 0x0C   # Rust ohf-modemd only (coordinated CAT QSY accept/confirm/reject)


class StreamID(IntEnum):
    """Canonical 1-byte Well-Known Layer 2 Application Port Registry (0..255).

    0..127   : Standard open-hf-2800 profiles / station personae
    128..254 : User-defined / experimental application sandbox
    255      : Extended service escape (reserved for future sub-protocol dispatch)
    """

    RAW_CQ = 0        # Raw unformatted CQ / general broadcast DGRAM
    CHAT = 1          # Interactive 1-to-1 DM (URGENT DATA) or Group/IRC talkgroup (DGRAM)
    FILE = 2          # Resumable chunked file transfer (CBOR header + SHA-256)
    BBS = 3           # Remote BBS / file-request RPC (LIST, GET, MAILBOX)
    IMAGE = 4         # Adaptive progressive images (data file transfer; wide Digital SSTV only in phone/image segments per §97.3(c)(2)-(3))
    WINLINK = 5       # Pat / Winlink B2F TNC bridge (WinlinkTncShim)
    VOICE = 6         # Reserved: Digital Voice (Codec2/FreeDV — phone emission, blocked on HF data segments per §97.305(c))
    TELEMETRY = 7     # Compact CBOR heartbeats, sensor telemetry, Maidenhead grid & SNR beacons
    IP_GATEWAY = 8    # Profile 2 Split-TCP PEP + ROHC/SCHC IP gateway (ohf-ipd)
    DTN = 9           # Profile 3 Cleartext Amateur DTN (BPv7 store-and-forward)
    QSO = 10          # Structured rapid QSO / POTA / SOTA / Contest exchanges (compact CBOR over DGRAM)
    APRS = 11         # Verbatim APRS TNC2 info payloads (zero CBOR tax for HF iGates & KISS bridges)
    KISS = 12         # Raw binary AX.25 / packet frames bridged by KISS-over-TCP (:8100)
    # 13/14 are registered for wire compatibility only: bulletins and relays are implemented in
    # ohf-modemd (Rust) and deliberately not in this reference (see GEMINI.md, v0.5.2 roundtable).
    BULLETIN = 13     # FLAMP-style multicast bulletins (CBOR hdr/blk/req) — Rust-only
    RELAY = 14        # Attended 1-hop #TALKGROUP skip-zone relay envelope — Rust-only
    EXTENDED = 255    # Reserved escape for future extended service multiplexing


# L2 flags bitfield:
#   bits 0..1: compression algorithm (0=none, 1=zstd, 2=zlib)
#   bit  2:    FIN (on DATA / SubFrame) / ACK_REQ (on connectionless DGRAM frames -> 1-shot SACK!)
#   bit  3:    EOT / explicit §97.119 ID flag
#   bit  4:    URGENT / high-priority interactive stream (e.g., chat)
#   bits 5..6: HARQ redundancy version (RV 0..3)
#   bit  7:    NARROW (on SACK/CONNECT/CONN_ACK/CONN_BUSY) / TX_EPOCH (on DATA/SubFrame: 1-bit alternating transfer toggle)
FLAG_COMP_MASK = 0x03
FLAG_FIN = 0x04
FLAG_ACK_REQ = 0x04
FLAG_EOT_ID = 0x08
FLAG_URGENT = 0x10
FLAG_RV_SHIFT = 5
FLAG_RV_MASK = 0x03
FLAG_NARROW = 0x80
FLAG_TX_EPOCH = 0x80


@dataclass
class SubFrame:
    """One independently CRC-32-checked stream chunk inside a FrameType.DATA_BURST."""

    stream_id: int
    flags: int
    stream_offset: int
    payload: bytes

    @property
    def comp_alg(self) -> int:
        return self.flags & FLAG_COMP_MASK

    @property
    def is_fin(self) -> bool:
        return bool(self.flags & FLAG_FIN)

    @property
    def is_urgent(self) -> bool:
        return bool(self.flags & FLAG_URGENT)

    @property
    def tx_epoch(self) -> int:
        return 1 if (self.flags & FLAG_TX_EPOCH) else 0


@dataclass
class L2Frame:
    """Decoded Layer 2 protocol frame (L2 Wire v2 `0x32`)."""

    ftype: FrameType
    src: CallsignAddress
    dst: CallsignAddress
    seq: int = 0
    stream_id: int = 0
    flags: int = 0
    session_id: int = 0
    # For DATA frames: explicit byte offset in stream + raw/compressed chunk bytes
    stream_offset: int = 0
    payload: bytes = b""
    # For DATA_BURST frames: 1..16 independently checked stream subframes
    subframes: list[SubFrame] = field(default_factory=list)
    # For control frames (CONNECT, CONN_ACK, CONN_BUSY, SACK, STREAM_RESUME, ID_FRAME, DISCONNECT): CBOR dict
    meta: dict[str, Any] = field(default_factory=dict)

    @property
    def comp_alg(self) -> int:
        return self.flags & FLAG_COMP_MASK

    @property
    def is_fin(self) -> bool:
        return bool(self.flags & FLAG_FIN)

    @property
    def is_ack_req(self) -> bool:
        return self.ftype == FrameType.DGRAM and bool(self.flags & FLAG_ACK_REQ)

    @property
    def is_urgent(self) -> bool:
        return bool(self.flags & FLAG_URGENT)

    @property
    def is_narrow(self) -> bool:
        return bool(self.flags & FLAG_NARROW)

    @property
    def tx_epoch(self) -> int:
        return 1 if (self.flags & FLAG_TX_EPOCH) else 0

    @property
    def rv(self) -> int:
        return (self.flags >> FLAG_RV_SHIFT) & FLAG_RV_MASK


def make_flags(
    comp_alg: int = COMP_NONE,
    fin: bool = False,
    eot_id: bool = False,
    urgent: bool = False,
    rv: int = 0,
    ack_req: bool = False,
    narrow: bool = False,
    tx_epoch: int = 0,
) -> int:
    f = comp_alg & FLAG_COMP_MASK
    if fin or ack_req:
        f |= FLAG_FIN
    if eot_id:
        f |= FLAG_EOT_ID
    if urgent:
        f |= FLAG_URGENT
    f |= (rv & FLAG_RV_MASK) << FLAG_RV_SHIFT
    if narrow or (tx_epoch & 1):
        f |= FLAG_NARROW
    return f


def pack_l2_frame(frame: L2Frame) -> bytes:
    """Serialize L2Frame to compact L2 Wire v2 (`0x32`) bytes."""
    flags_out = frame.flags & 0xFF
    sack_body: bytes | None = None
    if frame.ftype == FrameType.SACK and frame.meta:
        # Compact 8-byte binary SACK (32 B total wire frame -> exact 1 single G2 or N1 codeword!)
        ack_seq = int(frame.meta.get("ack_seq", 0)) & 0xFFFF
        ok = 1 if frame.meta.get("ok", False) else 0
        sub_count = max(0, min(MAX_BURST_SUBFRAMES, int(frame.meta.get("sub_count", 0))))
        default_bm = ((1 << sub_count) - 1) if (ok and sub_count > 0) else (1 if ok else 0)
        ack_bitmap = int(frame.meta.get("ack_bitmap", default_bm)) & 0xFFFF
        next_rv = int(frame.meta.get("next_rv", 0)) & 0x03
        rec_g_s = str(frame.meta.get("rec_gear", "G2")).upper()
        if len(rec_g_s) == 2 and rec_g_s[0] == "N" and rec_g_s[1].isdigit():
            flags_out |= FLAG_NARROW
            rec_g_i = int(rec_g_s[1:]) & 0x07
        elif len(rec_g_s) == 2 and rec_g_s[0] == "G" and rec_g_s[1].isdigit():
            rec_g_i = int(rec_g_s[1:]) & 0x07
        else:
            rec_g_i = 2
        snr_v = frame.meta.get("snr")
        evm_v = frame.meta.get("evm")
        has_snr = 1 if snr_v is not None else 0
        has_evm = 1 if evm_v is not None else 0
        bits = (ok & 0x01) | (next_rv << 1) | ((rec_g_i & 0x07) << 3) | (has_snr << 6) | (has_evm << 7)
        snr_i = max(-128, min(127, int(round(float(snr_v) * 2.0)))) if has_snr else 0
        evm_i = max(-128, min(127, int(round(float(evm_v) * 2.0)))) if has_evm else 0
        sack_body = struct.pack(_SACK_BIN_FMT, ack_seq, ack_bitmap, bits, sub_count, snr_i, evm_i)

    if frame.ftype == FrameType.DGRAM:
        return struct.pack(
            _DGRAM_HDR_FMT,
            L2_MAGIC_VER,
            int(frame.ftype),
            flags_out,
            frame.stream_id & 0xFF,
            frame.seq & 0xFFFF,
            pack_callsign_8b(frame.src),
            pack_callsign_8b(frame.dst),
        ) + frame.payload
    hdr = struct.pack(
        _L2_HDR_FMT,
        L2_MAGIC_VER,
        int(frame.ftype),
        flags_out,
        frame.stream_id & 0xFF,
        frame.seq & 0xFFFF,
        frame.session_id & 0xFFFF,
        pack_callsign_8b(frame.src),
        pack_callsign_8b(frame.dst),
    )
    if frame.ftype == FrameType.DATA:
        return hdr + struct.pack(">I", frame.stream_offset & 0xFFFFFFFF) + frame.payload
    if frame.ftype == FrameType.DATA_BURST:
        subs = frame.subframes
        if not (1 <= len(subs) <= MAX_BURST_SUBFRAMES):
            raise ValueError(f"DATA_BURST must carry 1..{MAX_BURST_SUBFRAMES} subframes, got {len(subs)}")
        dir_prefix = bytes([len(subs)]) + b"".join(struct.pack(">H", len(sf.payload) & 0xFFFF) for sf in subs)
        dir_crc = struct.pack(">H", _crc16_ccitt(hdr + dir_prefix))
        parts = [hdr, dir_prefix, dir_crc]
        for sf in subs:
            sf_body = struct.pack(_SUBFRAME_HDR_FMT, sf.stream_id & 0xFF, sf.flags & 0xFF, sf.stream_offset & 0xFFFFFFFF) + sf.payload
            sf_crc = struct.pack(">I", zlib.crc32(sf_body) & 0xFFFFFFFF)
            parts.append(sf_body)
            parts.append(sf_crc)
        return b"".join(parts)
    if sack_body is not None:
        return hdr + sack_body
    body = cbor_dumps(frame.meta) if frame.meta else b""
    return hdr + body


def unpack_partial_data_burst(raw: bytes) -> tuple[L2Frame | None, int, int, list[tuple[int, SubFrame]]]:
    """Parse a DATA_BURST even when outer PHY CRC-32 failed, returning all subframes whose own CRC-32 passed.

    Returns:
        (header_frame_or_None, ack_bitmap, sub_count, list_of_(sub_index, SubFrame))
    """
    if len(raw) < L2_HDR_BYTES + 3:
        return None, 0, 0, []
    ver, ft_i, flags, sid, seq, sess_id, src_b, dst_b = struct.unpack_from(_L2_HDR_FMT, raw, 0)
    if ver != L2_MAGIC_VER or ft_i != int(FrameType.DATA_BURST):
        return None, 0, 0, []
    sub_count = raw[L2_HDR_BYTES]
    if not (1 <= sub_count <= MAX_BURST_SUBFRAMES):
        return None, 0, 0, []
    dir_end = L2_HDR_BYTES + 1 + 2 * sub_count
    if len(raw) < dir_end + 2:
        return None, 0, 0, []
    rx_dir_crc = struct.unpack_from(">H", raw, dir_end)[0]
    if rx_dir_crc != _crc16_ccitt(raw[:dir_end]):
        return None, 0, 0, []
    try:
        src = unpack_callsign_8b(src_b)
        dst = unpack_callsign_8b(dst_b)
    except Exception:
        return None, 0, 0, []

    sub_lens = [struct.unpack_from(">H", raw, L2_HDR_BYTES + 1 + 2 * i)[0] for i in range(sub_count)]
    pos = dir_end + 2
    valid_subs: list[tuple[int, SubFrame]] = []
    ack_bitmap = 0
    for i, slen in enumerate(sub_lens):
        body_len = _SUBFRAME_HDR_BYTES + slen
        end_pos = pos + body_len + 4
        if end_pos > len(raw):
            break
        sf_body = raw[pos : pos + body_len]
        rx_crc = struct.unpack_from(">I", raw, pos + body_len)[0]
        if rx_crc == (zlib.crc32(sf_body) & 0xFFFFFFFF):
            sf_sid, sf_flags, sf_off = struct.unpack_from(_SUBFRAME_HDR_FMT, sf_body, 0)
            valid_subs.append((i, SubFrame(stream_id=sf_sid, flags=sf_flags, stream_offset=sf_off, payload=sf_body[_SUBFRAME_HDR_BYTES:])))
            ack_bitmap |= 1 << i
        pos = end_pos

    hdr_frame = L2Frame(
        ftype=FrameType.DATA_BURST,
        src=src,
        dst=dst,
        seq=seq,
        stream_id=sid,
        flags=flags,
        session_id=sess_id,
        subframes=[sf for _, sf in valid_subs],
    )
    return hdr_frame, ack_bitmap, sub_count, valid_subs


def unpack_l2_frame(raw: bytes) -> L2Frame:
    """Deserialize L2 Wire v2 (`0x32`) bytes into L2Frame."""
    if len(raw) >= DGRAM_HDR_BYTES and raw[0] == L2_MAGIC_VER and raw[1] == int(FrameType.DGRAM):
        _, _, flags, sid, seq, src_b, dst_b = struct.unpack_from(_DGRAM_HDR_FMT, raw, 0)
        return L2Frame(
            ftype=FrameType.DGRAM,
            src=unpack_callsign_8b(src_b),
            dst=unpack_callsign_8b(dst_b),
            seq=seq,
            stream_id=sid,
            flags=flags,
            payload=raw[DGRAM_HDR_BYTES:],
        )
    if len(raw) < L2_HDR_BYTES:
        raise ValueError(f"L2 frame too short ({len(raw)} < {L2_HDR_BYTES})")
    ver, ft_i, flags, sid, seq, sess_id, src_b, dst_b = struct.unpack_from(_L2_HDR_FMT, raw, 0)
    if ver != L2_MAGIC_VER:
        raise ValueError(f"Unsupported L2 version: 0x{ver:02x}")
    ftype = FrameType(ft_i)
    src = unpack_callsign_8b(src_b)
    dst = unpack_callsign_8b(dst_b)
    rest = raw[L2_HDR_BYTES:]

    if ftype == FrameType.DATA:
        if len(rest) < 4:
            raise ValueError("DATA frame missing 4-byte stream offset")
        offset = struct.unpack_from(">I", rest, 0)[0]
        return L2Frame(
            ftype=ftype,
            src=src,
            dst=dst,
            seq=seq,
            stream_id=sid,
            flags=flags,
            session_id=sess_id,
            stream_offset=offset,
            payload=rest[4:],
        )
    if ftype == FrameType.DATA_BURST:
        hdr_f, bm, sc, valid_subs = unpack_partial_data_burst(raw)
        if hdr_f is None or len(valid_subs) != sc:
            raise ValueError("Corrupt DATA_BURST directory or subframe CRC")
        return hdr_f
    if ftype == FrameType.SACK and len(rest) == _SACK_BIN_BYTES:
        ack_seq, ack_bitmap, bits, sub_count, snr_i, evm_i = struct.unpack_from(_SACK_BIN_FMT, rest, 0)
        rec_g_i = (bits >> 3) & 0x07
        if (flags & FLAG_NARROW) and rec_g_i > 0:
            rec_g_str = f"N{rec_g_i}"
        else:
            rec_g_str = f"G{rec_g_i}"
        meta_s: dict[str, Any] = {
            "ack_seq": ack_seq,
            "ack_bitmap": ack_bitmap,
            "sub_count": sub_count,
            "ok": bool(bits & 0x01),
            "next_rv": (bits >> 1) & 0x03,
            "rec_gear": rec_g_str,
        }
        if bits & 0x40:
            meta_s["snr"] = round(snr_i / 2.0, 1)
        if bits & 0x80:
            meta_s["evm"] = round(evm_i / 2.0, 1)
        return L2Frame(
            ftype=ftype,
            src=src,
            dst=dst,
            seq=seq,
            stream_id=sid,
            flags=flags,
            session_id=sess_id,
            meta=meta_s,
        )
    meta = cbor_loads(rest) if rest else {}
    if not isinstance(meta, dict):
        raise ValueError("Control frame CBOR body must be a dict")
    return L2Frame(
        ftype=ftype,
        src=src,
        dst=dst,
        seq=seq,
        stream_id=sid,
        flags=flags,
        session_id=sess_id,
        meta=meta,
    )
