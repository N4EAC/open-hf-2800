"""Compact 8-byte amateur callsign+SSID addressing & 47 CFR § 97.119 Station ID enforcement.

L2 Wire v2 packing scheme (64 bits = 8 bytes, matching the L1 v2 BurstHeader):
  - 11 characters in base-38 alphabet (' ', '0'-'9', 'A'-'Z', '/') -> 38^11 < 2^58 (fits in 58 bits!)
  - 4-bit SSID (0..15)
  - 2 reserved/flag bits (bit 0 = broadcast/CQ/anycast flag)
  Total: 58 + 4 + 2 = 64 bits = exactly 8 bytes per station address.
  Supports full portable/visiting callsigns up to 11 chars (e.g. 'KH6/W1ABC', 'HB9/NT7S/P', 'VP2E/W1AB/P-15').
"""

from __future__ import annotations

from dataclasses import dataclass
import time


_ALPHABET = " 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/"
_BASE = len(_ALPHABET)  # 38
CALLSIGN_MAX_CHARS = 11
assert _BASE ** 8 < (1 << 42)
assert _BASE ** CALLSIGN_MAX_CHARS < (1 << 58)
_CHAR_TO_VAL = {ch: i for i, ch in enumerate(_ALPHABET)}

# Well-known connectionless broadcast / anycast destinations (carried with broadcast=True in address)
ANYCAST_DESTINATIONS: frozenset[str] = frozenset({"CQ", "APRS", "IGATE", "BEACON", "ALL", "QST"})


@dataclass(frozen=True)
class CallsignAddress:
    """Compact amateur callsign + SSID address (up to 11 base-38 chars + SSID 0..15)."""

    callsign: str
    ssid: int = 0
    broadcast: bool = False

    def __post_init__(self) -> None:
        c = self.callsign.strip().upper()
        if not c or len(c) > CALLSIGN_MAX_CHARS:
            raise ValueError(f"Callsign must be 1..{CALLSIGN_MAX_CHARS} chars in [0-9A-Z/], got {self.callsign!r}")
        for ch in c:
            if ch not in _CHAR_TO_VAL or ch == " ":
                raise ValueError(f"Unsupported callsign character {ch!r} in {self.callsign!r}")
        if not (0 <= self.ssid <= 15):
            raise ValueError(f"SSID must be 0..15, got {self.ssid}")
        object.__setattr__(self, "callsign", c)

    @classmethod
    def parse(cls, text: str) -> "CallsignAddress":
        """Parse 'NT7S', 'NT7S-7', 'VP2E/W1AB/P-15', 'CQ', 'APRS', 'IGATE', or '#TALKGROUP'."""
        s = text.strip().upper()
        if s.startswith("#"):
            grp = s[1:].strip()
            return cls(grp, ssid=0, broadcast=True)
        if s in ANYCAST_DESTINATIONS or (s.endswith("-0") and s[:-2] in ANYCAST_DESTINATIONS):
            base = s[:-2] if s.endswith("-0") else s
            return cls(base, ssid=0, broadcast=True)
        if "-" in s:
            base, ssid_s = s.rsplit("-", 1)
            return cls(base, ssid=int(ssid_s))
        return cls(s, ssid=0)

    def format(self) -> str:
        if self.broadcast and self.callsign in ANYCAST_DESTINATIONS and self.ssid == 0:
            return self.callsign
        if self.broadcast and self.ssid == 0:
            return f"#{self.callsign}"
        return f"{self.callsign}-{self.ssid}" if self.ssid else self.callsign


def pack_callsign_8b(addr: CallsignAddress | str) -> bytes:
    """Pack CallsignAddress (up to 11 chars + SSID 0..15 + broadcast flag) into exact 8 bytes (big-endian)."""
    a = addr if isinstance(addr, CallsignAddress) else CallsignAddress.parse(addr)
    padded = a.callsign.ljust(CALLSIGN_MAX_CHARS, " ")
    val = 0
    for ch in padded:
        val = val * _BASE + _CHAR_TO_VAL[ch]
    flags = 0x01 if a.broadcast else 0x00
    word = (val << 6) | ((a.ssid & 0x0F) << 2) | (flags & 0x03)
    return word.to_bytes(8, "big")


def unpack_callsign_8b(raw: bytes) -> CallsignAddress:
    """Unpack 8-byte big-endian L2 v2 callsign+SSID address."""
    if len(raw) != 8:
        raise ValueError(f"Expected 8 bytes, got {len(raw)}")
    word = int.from_bytes(raw, "big")
    flags = word & 0x03
    ssid = (word >> 2) & 0x0F
    val = word >> 6
    chars = []
    for _ in range(CALLSIGN_MAX_CHARS):
        val, rem = divmod(val, _BASE)
        chars.append(_ALPHABET[rem])
    call = "".join(reversed(chars)).strip()
    if not call:
        call = "CQ"
    return CallsignAddress(callsign=call, ssid=ssid, broadcast=bool(flags & 0x01))


def pack_callsign_6b(addr: CallsignAddress | str) -> bytes:
    """Legacy 6-byte packer (up to 8 chars + SSID 0..15). Retained for API compatibility."""
    a = addr if isinstance(addr, CallsignAddress) else CallsignAddress.parse(addr)
    if len(a.callsign) > 8:
        raise ValueError(f"Callsign {a.callsign!r} exceeds 8-char legacy 6B limit; use pack_callsign_8b")
    padded = a.callsign.ljust(8, " ")
    val = 0
    for ch in padded:
        val = val * _BASE + _CHAR_TO_VAL[ch]
    flags = 0x01 if a.broadcast else 0x00
    word = (val << 6) | ((a.ssid & 0x0F) << 2) | (flags & 0x03)
    return word.to_bytes(6, "big")


def unpack_callsign_6b(raw: bytes) -> CallsignAddress:
    """Legacy 6-byte unpacker. Retained for API compatibility."""
    if len(raw) != 6:
        raise ValueError(f"Expected 6 bytes, got {len(raw)}")
    word = int.from_bytes(raw, "big")
    flags = word & 0x03
    ssid = (word >> 2) & 0x0F
    val = word >> 6
    chars = []
    for _ in range(8):
        val, rem = divmod(val, _BASE)
        chars.append(_ALPHABET[rem])
    call = "".join(reversed(chars)).strip()
    if not call:
        call = "CQ"
    return CallsignAddress(callsign=call, ssid=ssid, broadcast=bool(flags & 0x01))


class StationIDTracker:
    """Central 47 CFR § 97.119 Station Identification compliance tracker.

    Enforces:
      - Periodic cleartext station identification at least every 600 s (default 540 s safety margin)
        whenever the station has transmitted since its last ID.
      - End-of-transmission (EOT) ID frame when closing a session or going idle after activity.
      - Note: Every Layer 1 BurstHeader already carries the cleartext ASCII callsign in rugged
        pi/2-BPSK R=1/3, AND Layer 2 emits an explicit ID_FRAME (or confirms header ID timestamp)
        so § 97.119 compliance is logged and guaranteed across all upper-layer profiles.
    """

    def __init__(self, callsign: str, max_interval_sec: float = 540.0) -> None:
        self.address = CallsignAddress.parse(callsign)
        if self.address.broadcast or self.address.callsign == "CQ":
            raise ValueError("Local station callsign cannot be CQ")
        self.max_interval_sec = float(max_interval_sec)
        self.last_id_monotonic: float | None = None
        self.last_tx_monotonic: float | None = None
        self.tx_since_last_id: bool = False
        self.id_count: int = 0

    def record_tx(self, now: float | None = None, included_explicit_id: bool = False) -> None:
        t = time.monotonic() if now is None else float(now)
        self.last_tx_monotonic = t
        if included_explicit_id:
            self.last_id_monotonic = t
            self.tx_since_last_id = False
            self.id_count += 1
        else:
            if self.last_id_monotonic is None:
                # Start the 10-minute compliance clock on the very first transmission
                self.last_id_monotonic = t
            self.tx_since_last_id = True

    def record_id_sent(self, now: float | None = None) -> None:
        t = time.monotonic() if now is None else float(now)
        self.last_id_monotonic = t
        self.tx_since_last_id = False
        self.id_count += 1

    def clear_pending_id(self) -> None:
        """Clear pending periodic/EOT station-ID debt without claiming an explicit ID was sent."""
        self.tx_since_last_id = False

    def id_due_periodic(self, now: float | None = None) -> bool:
        """True if station has transmitted and >= max_interval_sec elapsed since last explicit ID."""
        if not self.tx_since_last_id or self.last_id_monotonic is None:
            return False
        t = time.monotonic() if now is None else float(now)
        return (t - self.last_id_monotonic) >= self.max_interval_sec

    def id_due_eot(self) -> bool:
        """True if station has transmitted since last explicit ID and is ending the contact/session."""
        return self.tx_since_last_id

    def seconds_until_id_due(self, now: float | None = None) -> float:
        if not self.tx_since_last_id or self.last_id_monotonic is None:
            return self.max_interval_sec
        t = time.monotonic() if now is None else float(now)
        return max(0.0, self.max_interval_sec - (t - self.last_id_monotonic))
