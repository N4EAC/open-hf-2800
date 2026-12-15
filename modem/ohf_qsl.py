#!/usr/bin/env python3
"""open-hf-2800 ASCII QSL Card Generator & Live Modem Hook (`ohf-qsl`).

Connects to a running `ohf-daemon` / `ohf-modemd` over its local JSON-lines
Layer 2 IPC API (default `127.0.0.1:7350`, or the ephemeral `LOCAL :<port>`
shown in `ohf-gui`), snapshots live QSO & RF telemetry (`STATUS` + `GET_HEARD`),
renders a pure 7-bit ASCII QSL card (78 columns wide), and optionally transmits
it straight over HF via Stream #2 (resumable SHA-256 file transfer).

Zero external dependencies (Python 3.10+ stdlib only) — works standalone or
inside the `open-hf-2800` repository.

Examples:
  # Preview live card from currently connected QSO (or most recently heard peer):
  python3 modem/ohf_qsl.py

  # Save filled card to ./qsl_cards/ (e.g. to send from ohf-gui or ohf-chat):
  python3 modem/ohf_qsl.py --save --rig "IC-7300" --pwr "45 W" --ant "Dipole"

  # Generate AND transmit the QSL card right over HF on Stream #2:
  python3 modem/ohf_qsl.py --send --rig "IC-7300" --pwr "45 W"

  # Connect to ohf-gui's supervised local daemon (check LOCAL :<port> in top bar):
  python3 modem/ohf_qsl.py --port 43210 --send

  # Generate a blank fillable template offline (no daemon required):
  python3 modem/ohf_qsl.py --blank --out qsl_cards/QSL_NT7S_template.txt

  # Generate a manual filled card offline:
  python3 modem/ohf_qsl.py --offline --peer W7AW --peer-grid CN87uq \\
      --freq-mhz 14.1165 --gear G4 --snr 18.4 --evm -28.6
"""

from __future__ import annotations

import argparse
import base64
from dataclasses import dataclass
from datetime import datetime, timezone
import hashlib
import json
from pathlib import Path
import queue
import socket
import struct
import sys
import threading
import time
from typing import Any


CARD_WIDTH = 78
INNER_WIDTH = CARD_WIDTH - 2  # 76 chars between left/right '|'
LEFT_PANEL_W = 43
RIGHT_PANEL_W = 32  # 1 + 43 + 1 + 32 + 1 = 78

FILE_STREAM_ID = 2  # StreamID.FILE in open-hf-2800 L2

# Official open-hf-2800 L1 v2 gear catalog (matches modem/open_hf_l2/acm.py & uw_sc_fde.py)
GEAR_INFO: dict[str, tuple[int, str, bool]] = {
    # gear_id: (net_bps, modulation_label, is_narrow)
    "G0": (80, "pi/2-BPSK R1/3", True),
    "G1": (600, "pi/2-BPSK R1/3", False),
    "G2": (1800, "QPSK R1/2", False),
    "G3": (3600, "8-PSK R2/3", False),
    "G4": (5400, "16-APSK R3/4", False),
    "G5": (7500, "32-APSK R3/4", False),
    "G6": (9000, "64-APSK R5/6", False),
    "G7": (10500, "128-APSK R5/6", False),
    "N1": (240, "QPSK R1/2", True),
    "N2": (480, "8-PSK R2/3", True),
    "N3": (720, "16-APSK R3/4", True),
}

_HF_BANDS_HZ: tuple[tuple[str, float, float], ...] = (
    ("160m", 1_800_000.0, 2_000_000.0),
    ("80m", 3_500_000.0, 4_000_000.0),
    ("60m", 5_330_000.0, 5_410_000.0),
    ("40m", 7_000_000.0, 7_300_000.0),
    ("30m", 10_100_000.0, 10_150_000.0),
    ("20m", 14_000_000.0, 14_350_000.0),
    ("17m", 18_068_000.0, 18_168_000.0),
    ("15m", 21_000_000.0, 21_450_000.0),
    ("12m", 24_890_000.0, 24_990_000.0),
    ("10m", 28_000_000.0, 29_700_000.0),
    ("6m", 50_000_000.0, 54_000_000.0),
)

# Signature 16-APSK concentric ring constellation (4 inner 'o' + 12 outer '*')
_CONSTELLATION_PANEL: tuple[str, ...] = (
    "         *          16-APSK     ",
    "     *   |   *      UW-SC-FDE   ",
    "   *  o  |  o  *    QC-LDPC     ",
    "  *------+------*   IR-HARQ     ",
    "   *  o  |  o  *    < 2.8 kHz   ",
    "     *   |   *      OPEN SOURCE ",
    "         *          MIT LICENSE ",
)

# Custom crisp 5-line ASCII block art for NT7S (24 chars wide)
_NT7S_ART: tuple[str, ...] = (
    r" _   _ _____ _____ ____ ",
    r"| \ | |_   _|___  / ___|",
    r"|  \| | | |    / /\___ \ ",
    r"| |\  | | |   / /  ___) |",
    r"|_| \_| |_|  /_/  |____/ ",
)

# Compact 5-line block font (5 cols per glyph) so any callsign works cleanly
_BLOCK_FONT: dict[str, tuple[str, str, str, str, str]] = {
    "A": (" ### ", "#   #", "#####", "#   #", "#   #"),
    "B": ("#### ", "#   #", "#### ", "#   #", "#### "),
    "C": (" ####", "#    ", "#    ", "#    ", " ####"),
    "D": ("#### ", "#   #", "#   #", "#   #", "#### "),
    "E": ("#####", "#    ", "#### ", "#    ", "#####"),
    "F": ("#####", "#    ", "#### ", "#    ", "#    "),
    "G": (" ####", "#    ", "#  ##", "#   #", " ####"),
    "H": ("#   #", "#   #", "#####", "#   #", "#   #"),
    "I": (" ### ", "  #  ", "  #  ", "  #  ", " ### "),
    "J": ("  ###", "   # ", "   # ", "#  # ", " ##  "),
    "K": ("#   #", "#  # ", "###  ", "#  # ", "#   #"),
    "L": ("#    ", "#    ", "#    ", "#    ", "#####"),
    "M": ("#   #", "## ##", "# # #", "#   #", "#   #"),
    "N": ("#   #", "##  #", "# # #", "#  ##", "#   #"),
    "O": (" ### ", "#   #", "#   #", "#   #", " ### "),
    "P": ("#### ", "#   #", "#### ", "#    ", "#    "),
    "Q": (" ### ", "#   #", "# # #", "#  # ", " ## #"),
    "R": ("#### ", "#   #", "#### ", "#  # ", "#   #"),
    "S": (" ####", "#    ", " ### ", "    #", "#### "),
    "T": ("#####", "  #  ", "  #  ", "  #  ", "  #  "),
    "U": ("#   #", "#   #", "#   #", "#   #", " ### "),
    "V": ("#   #", "#   #", "#   #", " # # ", "  #  "),
    "W": ("#   #", "#   #", "# # #", "## ##", "#   #"),
    "X": ("#   #", " # # ", "  #  ", " # # ", "#   #"),
    "Y": ("#   #", " # # ", "  #  ", "  #  ", "  #  "),
    "Z": ("#####", "   # ", "  #  ", " #   ", "#####"),
    "0": (" ### ", "#  ##", "# # #", "##  #", " ### "),
    "1": ("  #  ", " ##  ", "  #  ", "  #  ", " ### "),
    "2": ("#### ", "    #", " ### ", "#    ", "#####"),
    "3": ("#### ", "    #", " ### ", "    #", "#### "),
    "4": ("#   #", "#   #", "#####", "    #", "    #"),
    "5": ("#####", "#    ", "#### ", "    #", "#### "),
    "6": (" ### ", "#    ", "#### ", "#   #", " ### "),
    "7": ("#####", "   # ", "  #  ", " #   ", " #   "),
    "8": (" ### ", "#   #", " ### ", "#   #", " ### "),
    "9": (" ### ", "#   #", " ####", "    #", " ### "),
    "-": ("     ", "     ", " ### ", "     ", "     "),
    "/": ("    #", "   # ", "  #  ", " #   ", "#    "),
}


def freq_hz_to_band(freq_hz: float | None) -> str:
    """Map RF frequency in Hz to standard amateur band string (e.g. '20m')."""
    if freq_hz is None or freq_hz <= 0.0:
        return ""
    for band, lo, hi in _HF_BANDS_HZ:
        if lo <= freq_hz <= hi:
            return band
    return ""


# ---------------------------------------------------------------------------
# Minimal RFC 8949 CBOR + Stream #2 File Packing (byte-identical to open_hf_l2)
# ---------------------------------------------------------------------------

def _cbor_head(major: int, val: int) -> bytes:
    mt = major << 5
    if val < 24:
        return bytes([mt | val])
    if val < 0x100:
        return struct.pack(">BB", mt | 24, val)
    if val < 0x10000:
        return struct.pack(">BH", mt | 25, val)
    if val < 0x100000000:
        return struct.pack(">BI", mt | 26, val)
    return struct.pack(">BQ", mt | 27, val)


def _cbor_encode(obj: Any, out: bytearray) -> None:
    if isinstance(obj, int) and not isinstance(obj, bool):
        if obj >= 0:
            out.extend(_cbor_head(0, obj))
        else:
            out.extend(_cbor_head(1, -1 - obj))
    elif isinstance(obj, str):
        b = obj.encode("utf-8")
        out.extend(_cbor_head(3, len(b)))
        out.extend(b)
    elif isinstance(obj, dict):
        out.extend(_cbor_head(5, len(obj)))
        for k, v in obj.items():
            _cbor_encode(k, out)
            _cbor_encode(v, out)
    else:
        raise TypeError(f"Unsupported CBOR type: {type(obj)!r}")


# Same limit as open_hf_l2.file_transfer.MAX_FILE_SIZE_BYTES (this module is zero-dependency, so it is restated).
_MAX_FILE_SIZE_BYTES = 16 * 1024 * 1024


def pack_file_stream_payload_bytes(filename: str, raw: bytes) -> tuple[bytes, str]:
    """Pack file into [4B big-endian meta_len][CBOR {name, size, sha256}][raw bytes]."""
    if len(raw) > _MAX_FILE_SIZE_BYTES:
        raise ValueError(f"QSL card is {len(raw):,} bytes, over the 16 MiB file transfer limit")
    digest = hashlib.sha256(raw).hexdigest()
    meta_buf = bytearray()
    _cbor_encode({"name": filename, "size": len(raw), "sha256": digest}, meta_buf)
    meta = bytes(meta_buf)
    return struct.pack(">I", len(meta)) + meta + raw, digest


# ---------------------------------------------------------------------------
# Zero-Dependency L2 JSON-Lines TCP Client (compatible with ohf-daemon & ohf-modemd)
# ---------------------------------------------------------------------------

class OhfApiClient:
    """Minimal JSON-lines TCP client for the open-hf-2800 L2 Control API (:7350)."""

    def __init__(self, host: str = "127.0.0.1", port: int = 7350, timeout: float = 3.0) -> None:
        self._sock = socket.create_connection((host, int(port)), timeout=timeout)
        self._sock.settimeout(0.25)
        self.events: queue.Queue[dict[str, Any]] = queue.Queue()
        self._resp_q: queue.Queue[dict[str, Any]] = queue.Queue()
        self._closed = False
        self._rx_thread = threading.Thread(target=self._rx_loop, name="ohf-qsl-rx", daemon=True)
        self._rx_thread.start()

    def _rx_loop(self) -> None:
        buf = bytearray()
        while not self._closed:
            try:
                chunk = self._sock.recv(4096)
            except socket.timeout:
                continue
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
            while b"\n" in buf:
                idx = buf.index(b"\n")
                line = bytes(buf[:idx]).strip()
                del buf[: idx + 1]
                if not line:
                    continue
                try:
                    obj = json.loads(line.decode("utf-8"))
                except Exception:
                    continue
                if "ok" in obj:
                    self._resp_q.put(obj)
                else:
                    self.events.put(obj)

    def send_cmd(self, payload: dict[str, Any], timeout: float = 3.0) -> dict[str, Any]:
        raw = (json.dumps(payload, separators=(",", ":")) + "\n").encode("utf-8")
        self._sock.sendall(raw)
        return self._resp_q.get(timeout=timeout)

    def get_status(self) -> dict[str, Any]:
        return self.send_cmd({"cmd": "STATUS"})

    def get_heard(self, max_age_sec: float | None = None) -> list[dict[str, Any]]:
        req: dict[str, Any] = {"cmd": "GET_HEARD"}
        if max_age_sec is not None:
            req["max_age_sec"] = float(max_age_sec)
        resp = self.send_cmd(req)
        return list(resp.get("heard") or [])

    def connect_peer(self, peer: str, gear: str | None = None) -> dict[str, Any]:
        req: dict[str, Any] = {"cmd": "CONNECT", "peer": peer}
        if gear:
            req["gear"] = gear
        return self.send_cmd(req)

    def open_stream(
        self,
        stream_id: int,
        name: str = "",
        compressible: bool = True,
        urgent: bool = False,
        resume_offset: int = 0,
    ) -> dict[str, Any]:
        return self.send_cmd(
            {
                "cmd": "STREAM_OPEN",
                "stream_id": int(stream_id),
                "name": name,
                "compressible": bool(compressible),
                "urgent": bool(urgent),
                "resume_offset": int(resume_offset),
            }
        )

    def send_stream_data(self, stream_id: int, data: bytes, fin: bool = False) -> dict[str, Any]:
        return self.send_cmd(
            {
                "cmd": "STREAM_DATA",
                "stream_id": int(stream_id),
                "data_b64": base64.b64encode(data).decode("ascii"),
                "fin": bool(fin),
            }
        )

    def next_event(self, timeout: float = 0.25) -> dict[str, Any] | None:
        try:
            return self.events.get(timeout=timeout)
        except queue.Empty:
            return None

    def close(self) -> None:
        self._closed = True
        try:
            self._sock.close()
        except OSError:
            pass


# ---------------------------------------------------------------------------
# QSL Card Data Model & ASCII Renderer (strict 78-column pure 7-bit ASCII)
# ---------------------------------------------------------------------------

@dataclass
class QslCardData:
    my_call: str = "NT7S"
    my_op: str = "JASON"
    my_qth: str = "AMITY, OR"
    my_grid: str = "CN85kc"
    my_url: str = "nt7s.com"

    peer_call: str = ""
    peer_grid: str = ""
    card_id: str = ""

    date_utc: str = ""
    time_utc: str = ""
    band: str = ""
    rf_freq_hz: float | None = None
    dial_freq_hz: float | None = None
    carrier_hz: float | None = None

    gear: str = ""
    tx_bps: int | None = None
    narrow_only: bool = False

    rx_snr_db: float | None = None
    rx_evm_db: float | None = None
    rx_cfo_hz: float | None = None
    delay_spread_ms: float | None = None
    doppler_coherence: float | None = None

    tx_check_state: str = ""
    tx_check_evm_db: float | None = None
    tx_check_gear: str = ""
    tx_check_peer: str = ""

    frames_tx: int | None = None
    frames_rx: int | None = None
    harq_repairs_tx: int | None = None
    harq_repairs_rx: int | None = None
    session_id: int | None = None

    rig: str = ""
    power: str = ""
    antenna: str = ""
    remarks: str = "Thanks for beta testing open-hf-2800! 73 de Jason, NT7S"

    pse_qsl: bool = True
    tnx_qsl: bool = False
    source_note: str = "captured live from ohf-daemon"
    blank_mode: bool = False


def _ascii_clean(text: str) -> str:
    """Ensure pure printable 7-bit ASCII so box alignment never breaks."""
    return "".join(ch if 32 <= ord(ch) <= 126 else "?" for ch in str(text))


def _fit(text: str, width: int) -> str:
    s = _ascii_clean(text)
    if len(s) > width:
        if width >= 3:
            return s[: width - 2] + ".."
        return s[:width]
    return s.ljust(width)


def _box_line(content: str) -> str:
    return "|" + _fit(content, INNER_WIDTH) + "|"


def _split_line(left: str, right: str) -> str:
    return "|" + _fit(left, LEFT_PANEL_W) + "|" + _fit(right, RIGHT_PANEL_W) + "|"


def _snr_bar(snr_db: float | None, width: int = 20) -> str:
    """Render a 20-segment ASCII signal bar spanning -10 dB to +30 dB."""
    if snr_db is None:
        return "[" + "." * width + "]"
    frac = max(0.0, min(1.0, (float(snr_db) + 10.0) / 40.0))
    filled = int(round(frac * width))
    return "[" + "#" * filled + "." * (width - filled) + "]"


def _render_callsign_block(callsign: str) -> tuple[str, ...]:
    """Render 5-line ASCII block letters for callsign (custom crisp NT7S or font)."""
    cs = _ascii_clean(callsign).strip().upper()
    if cs == "NT7S":
        return _NT7S_ART
    if cs and all(ch in _BLOCK_FONT for ch in cs):
        width = len(cs) * 6 - 1
        if width <= LEFT_PANEL_W - 4:
            rows: list[str] = []
            for r in range(5):
                rows.append(" ".join(_BLOCK_FONT[ch][r] for ch in cs))
            return tuple(rows)
    # Fallback for very long callsigns (e.g. W7/NT7S-10)
    banner = f"=== {cs or 'N0CALL'} ==="
    pad = " " * max(0, (LEFT_PANEL_W - 4 - len(banner)) // 2)
    return (
        "",
        pad + "+" + "-" * len(banner) + "+",
        pad + "|" + banner + "|",
        pad + "+" + "-" * len(banner) + "+",
        "",
    )


def _build_left_header_panel(d: QslCardData) -> list[str]:
    """Build 7 lines of width LEFT_PANEL_W (43 chars) for station callsign + QTH."""
    art = _render_callsign_block(d.my_call)
    art_w = max(len(r) for r in art)
    info_col_room = LEFT_PANEL_W - 2 - art_w - 2  # left margin 2, gap 2

    if info_col_room >= 12:
        # Side-by-side layout (ideal for 4-char callsigns like NT7S!)
        meta_rows = [
            d.my_qth,
            f"GRID: {d.my_grid}" if d.my_grid else "",
            f"OP:   {d.my_op}" if d.my_op else "",
            d.my_url,
        ]
        lines = [" " * LEFT_PANEL_W]
        for idx in range(5):
            right_txt = meta_rows[idx - 1] if 1 <= idx <= 4 else ""
            row = f"  {art[idx].ljust(art_w)}  {right_txt}"
            lines.append(_fit(row, LEFT_PANEL_W))
        lines.append(" " * LEFT_PANEL_W)
        return lines

    # Stacked layout for longer callsigns (5-6+ chars)
    lines = [" " * LEFT_PANEL_W]
    for r in art:
        lines.append(_fit(f"  {r}", LEFT_PANEL_W))
    sub = " * ".join(p for p in (d.my_qth, d.my_grid, d.my_op) if p)
    lines.append(_fit(f"  {sub}", LEFT_PANEL_W))
    return lines


def _wrap_text(text: str, width: int, max_lines: int = 3) -> list[str]:
    words = _ascii_clean(text).split()
    if not words:
        return [""]
    lines: list[str] = []
    cur = ""
    for w in words:
        if not cur:
            cur = w
        elif len(cur) + 1 + len(w) <= width:
            cur += " " + w
        else:
            lines.append(cur)
            cur = w
            if len(lines) >= max_lines - 1:
                break
    if cur:
        lines.append(cur)
    return lines[:max_lines]


def render_qsl_card(d: QslCardData) -> str:
    """Render a strict 78-column pure 7-bit ASCII QSL card."""
    top_border = "+" + "=" * INNER_WIDTH + "+"
    split_border = "+" + "=" * LEFT_PANEL_W + "+" + "=" * RIGHT_PANEL_W + "+"
    thin_border = "+" + "-" * INNER_WIDTH + "+"

    headline = "* * *   CONFIRMING TWO-WAY OPEN-HF-2800 BETA-TEST HF QSO   * * *"
    left_panel = _build_left_header_panel(d)

    # Field formatting
    if d.blank_mode:
        peer_s = d.peer_call or "____________"
        pgrid_s = d.peer_grid or "______"
        card_s = d.card_id or "BETA-___"
        date_s = d.date_utc or "____-__-__"
        time_s = d.time_utc or "__:__ UTC"
        band_s = d.band or "____"
        freq_s = "__.______ MHz USB-D (Dial __.______ MHz + ____ Hz)"
        mode_s = "OHF2800 / OHF500"
        gear_s = "____ (_____ bps)"
        snr_s = "___._ dB  [....................]"
        evm_s = "____._ dB"
        cfo_s = "___._ Hz"
        mp_s = "_.__ ms"
        coh_s = "_.__"
        txck_s = "____________________________________________________________"
        sess_s = "TX ___ / RX ___ frames | HARQ repairs: TX __ / RX __"
        stn_s = " | ".join(x for x in (d.rig, d.power, d.antenna) if x) or "IC-7300 | ___ W | ______________________"
        src_hdr = "MODEM LINK TELEMETRY (fill in from ohf-gui or ohf-daemon /status)"
    else:
        peer_s = (d.peer_call or "(UNKNOWN)").upper()
        pgrid_s = d.peer_grid or "---"
        card_s = d.card_id or "BETA"
        date_s = d.date_utc or datetime.now(timezone.utc).strftime("%Y-%m-%d")
        time_s = d.time_utc or datetime.now(timezone.utc).strftime("%H:%M UTC")

        rf_hz = d.rf_freq_hz
        if rf_hz is None and d.dial_freq_hz is not None:
            rf_hz = d.dial_freq_hz + (d.carrier_hz or 0.0)
        band_s = d.band or freq_hz_to_band(rf_hz or d.dial_freq_hz) or "---"

        if rf_hz is not None and rf_hz > 0:
            if d.dial_freq_hz is not None and d.carrier_hz is not None and abs(rf_hz - d.dial_freq_hz) > 1.0:
                freq_s = f"{rf_hz / 1e6:.6f} MHz USB-D (Dial {d.dial_freq_hz / 1e6:.6f} + {d.carrier_hz:.0f} Hz)"
            else:
                freq_s = f"{rf_hz / 1e6:.6f} MHz USB-D"
        else:
            freq_s = "(CAT freq unavailable -- pass --freq-mhz)"

        g_up = (d.gear or "").upper()
        g_meta = GEAR_INFO.get(g_up)
        is_narrow = d.narrow_only or (g_meta[2] if g_meta else False)
        mode_s = "OHF500 (500 Hz Narrow)" if is_narrow else "OHF2800 (2.8 kHz Wide)"
        if g_up:
            bps = d.tx_bps if d.tx_bps is not None else (g_meta[0] if g_meta else None)
            mod_lbl = g_meta[1] if g_meta else ""
            if bps is not None and mod_lbl:
                gear_s = f"{g_up} ({bps} bps, {mod_lbl})"
            elif bps is not None:
                gear_s = f"{g_up} ({bps} bps)"
            else:
                gear_s = g_up
        else:
            gear_s = "---"

        snr_val = f"{d.rx_snr_db:+5.1f} dB" if d.rx_snr_db is not None else "  --- dB"
        snr_s = f"{snr_val}  {_snr_bar(d.rx_snr_db)}"
        evm_s = f"{d.rx_evm_db:+5.1f} dB" if d.rx_evm_db is not None else "  --- dB"
        cfo_s = f"{d.rx_cfo_hz:+5.1f} Hz" if d.rx_cfo_hz is not None else " --- Hz"
        mp_s = f"{d.delay_spread_ms:4.2f} ms" if d.delay_spread_ms is not None else " --- ms"
        coh_s = f"{d.doppler_coherence:4.2f}" if d.doppler_coherence is not None else " ---"

        if d.tx_check_evm_db is not None:
            g_part = f" on {d.tx_check_gear}" if d.tx_check_gear else ""
            who = d.tx_check_peer or "Peer"
            verdict = "Clean <2.8 kHz!" if d.tx_check_state == "confirmed" else "Checking"
            txck_s = f"{who} measured {d.tx_check_evm_db:+.1f} dB EVM{g_part} ({verdict})"
        else:
            txck_s = "Pending peer SACK EVM report"

        if d.frames_tx is not None or d.frames_rx is not None:
            ftx = d.frames_tx if d.frames_tx is not None else 0
            frx = d.frames_rx if d.frames_rx is not None else 0
            htx = d.harq_repairs_tx if d.harq_repairs_tx is not None else 0
            hrx = d.harq_repairs_rx if d.harq_repairs_rx is not None else 0
            sid_part = f" | SID #{d.session_id}" if d.session_id else ""
            sess_s = f"TX {ftx} / RX {frx} frames | HARQ repairs: TX {htx} / RX {hrx}{sid_part}"
        else:
            sess_s = "Datagram / heard-list snapshot (no active ARQ session)"

        stn_parts = [p for p in (d.rig, d.power, d.antenna) if p]
        stn_s = "  |  ".join(stn_parts) if stn_parts else "open-hf-2800 HF Digital Station"
        src_hdr = f"MODEM LINK TELEMETRY ({d.source_note})"

    pse_box = "[X]" if d.pse_qsl else "[ ]"
    tnx_box = "[X]" if d.tnx_qsl else "[ ]"

    lines: list[str] = [
        top_border,
        _box_line(headline.center(INNER_WIDTH)),
        split_border,
    ]
    for l_row, r_row in zip(left_panel, _CONSTELLATION_PANEL):
        lines.append(_split_line(l_row, r_row))

    lines.extend(
        [
            split_border,
            _box_line(f"  TO RADIO : {_fit(peer_s, 14)}  PEER GRID : {_fit(pgrid_s, 10)}  CARD : {_fit(card_s, 12)}"),
            _box_line(f"  DATE UTC : {_fit(date_s, 14)}  TIME UTC  : {_fit(time_s, 10)}  BAND : {_fit(band_s, 12)}"),
            _box_line(f"  RF FREQ  : {freq_s}"),
            _box_line(f"  MODE     : {_fit(mode_s, 24)}  GEAR : {gear_s}"),
            thin_border,
            _box_line(f"  {src_hdr}"),
            _box_line(f"  RX SNR   : {_fit(snr_s, 33)}  RX EVM    : {evm_s}"),
            _box_line(f"  RX CFO   : {_fit(cfo_s, 10)}  MULTIPATH : {_fit(mp_s, 9)}  COHERENCE : {coh_s}"),
            _box_line(f"  TX CHECK : {txck_s}"),
            _box_line(f"  SESSION  : {sess_s}"),
            thin_border,
            _box_line(f"  MY STN   : {stn_s}"),
        ]
    )

    remark_lines = _wrap_text(d.remarks, width=INNER_WIDTH - 15, max_lines=3)
    for idx, rline in enumerate(remark_lines):
        prefix = "  REMARKS  : " if idx == 0 else "             "
        lines.append(_box_line(prefix + rline))

    lines.extend(
        [
            thin_border,
            _box_line(f"  PSE QSL {pse_box}   TNX QSL {tnx_box}   |   https://github.com/NT7S/open-hf-2800"),
            _box_line("  Delivered over HF via open-hf-2800 Stream #2 (SHA-256)  *  73 & DX!"),
            top_border,
        ]
    )

    # Strict width & ASCII invariant check
    for i, ln in enumerate(lines, 1):
        assert len(ln) == CARD_WIDTH, f"Line {i} width {len(ln)} != {CARD_WIDTH}: {ln!r}"
    return "\n".join(lines) + "\n"


def build_template_vars(d: QslCardData) -> dict[str, str]:
    """Build the same {{TAG}} dictionary used by ohf-gui's QSL Card Studio."""
    rf_hz = d.rf_freq_hz
    if rf_hz is None and d.dial_freq_hz is not None:
        rf_hz = d.dial_freq_hz + (d.carrier_hz or 0.0)
    band_s = d.band or freq_hz_to_band(rf_hz or d.dial_freq_hz) or "---"
    if rf_hz is not None and rf_hz > 0:
        if d.dial_freq_hz is not None and d.carrier_hz is not None and abs(rf_hz - d.dial_freq_hz) > 1.0:
            rf_line = f"{rf_hz / 1e6:.6f} MHz USB-D (Dial {d.dial_freq_hz / 1e6:.6f} + {d.carrier_hz:.0f} Hz)"
        else:
            rf_line = f"{rf_hz / 1e6:.6f} MHz USB-D"
    else:
        rf_line = "(CAT freq unavailable)"

    g_up = (d.gear or "").upper()
    g_meta = GEAR_INFO.get(g_up)
    is_narrow = d.narrow_only or (g_meta[2] if g_meta else False)
    bps = d.tx_bps if d.tx_bps is not None else (g_meta[0] if g_meta else None)
    mod_lbl = g_meta[1] if g_meta else "---"
    if g_up and bps is not None and g_meta:
        gear_full = f"{g_up} ({bps} bps, {mod_lbl})"
    elif g_up and bps is not None:
        gear_full = f"{g_up} ({bps} bps)"
    else:
        gear_full = g_up or "---"

    snr_val = f"{d.rx_snr_db:+5.1f} dB" if d.rx_snr_db is not None else "  --- dB"
    bar = _snr_bar(d.rx_snr_db)
    if d.tx_check_evm_db is not None:
        g_part = f" on {d.tx_check_gear}" if d.tx_check_gear else ""
        who = d.tx_check_peer or "Peer"
        verdict = "Clean <2.8 kHz!" if d.tx_check_state == "confirmed" else "Checking"
        txck_s = f"{who} measured {d.tx_check_evm_db:+.1f} dB EVM{g_part} ({verdict})"
    else:
        txck_s = "Pending peer SACK EVM report"

    if d.frames_tx is not None or d.frames_rx is not None:
        ftx, frx = d.frames_tx or 0, d.frames_rx or 0
        htx, hrx = d.harq_repairs_tx or 0, d.harq_repairs_rx or 0
        sid_part = f" | SID #{d.session_id}" if d.session_id else ""
        sess_s = f"TX {ftx} / RX {frx} frames | HARQ repairs: TX {htx} / RX {hrx}{sid_part}"
    else:
        ftx = frx = htx = hrx = 0
        sess_s = "Datagram / heard-list snapshot (no active ARQ session)"

    stn_parts = [p for p in (d.rig, d.power, d.antenna) if p]
    stn_s = "  |  ".join(stn_parts) if stn_parts else "open-hf-2800 HF Digital Station"
    date_s = d.date_utc or datetime.now(timezone.utc).strftime("%Y-%m-%d")
    time_s = d.time_utc or datetime.now(timezone.utc).strftime("%H:%M UTC")
    art = _render_callsign_block(d.my_call)
    header = _build_left_header_panel(d)

    out: dict[str, str] = {
        "MY_CALL": (d.my_call or "N0CALL").upper(),
        "MY_OP": d.my_op,
        "MY_QTH": d.my_qth,
        "MY_GRID": d.my_grid,
        "MY_URL": d.my_url,
        "RIG": d.rig,
        "PWR": d.power,
        "ANT": d.antenna,
        "MY_STN": stn_s,
        "PEER_CALL": (d.peer_call or "(NO PEER)").upper(),
        "PEER_GRID": d.peer_grid or "---",
        "CARD_ID": d.card_id or "BETA",
        "DATE_UTC": date_s,
        "TIME_UTC": time_s,
        "DATETIME_UTC": f"{date_s} {time_s.replace(' UTC', 'Z')}",
        "BAND": band_s,
        "FREQ_MHZ": f"{rf_hz / 1e6:.6f}" if rf_hz else "---",
        "DIAL_MHZ": f"{d.dial_freq_hz / 1e6:.6f}" if d.dial_freq_hz else "---",
        "CARRIER_HZ": f"{d.carrier_hz:.0f}" if d.carrier_hz is not None else "---",
        "RF_FREQ_LINE": rf_line,
        "MODE": "OHF500 (500 Hz Narrow)" if is_narrow else "OHF2800 (2.8 kHz Wide)",
        "SUBMODE": "OHF500" if is_narrow else "OHF2800",
        "GEAR": g_up or "---",
        "GEAR_BPS": str(bps) if bps is not None else "---",
        "GEAR_MOD": mod_lbl,
        "GEAR_FULL": gear_full,
        "SNR_DB": snr_val,
        "SNR_BAR": bar,
        "SNR_FULL": f"{snr_val}  {bar}",
        "EVM_DB": f"{d.rx_evm_db:+5.1f} dB" if d.rx_evm_db is not None else "  --- dB",
        "CFO_HZ": f"{d.rx_cfo_hz:+5.1f} Hz" if d.rx_cfo_hz is not None else " --- Hz",
        "MULTIPATH_MS": f"{d.delay_spread_ms:4.2f} ms" if d.delay_spread_ms is not None else " --- ms",
        "COHERENCE": f"{d.doppler_coherence:4.2f}" if d.doppler_coherence is not None else " ---",
        "TX_CHECK": txck_s,
        "FRAMES_TX": str(ftx),
        "FRAMES_RX": str(frx),
        "HARQ_TX": str(htx),
        "HARQ_RX": str(hrx),
        "SESSION_ID": str(d.session_id or 0),
        "SESSION_LINE": sess_s,
        "SOURCE_NOTE": d.source_note,
        "REMARKS": d.remarks,
        "PSE_QSL": "[X]" if d.pse_qsl else "[ ]",
        "TNX_QSL": "[X]" if d.tnx_qsl else "[ ]",
    }
    for i, row in enumerate(art, 1):
        out[f"MY_CALL_ART_{i}"] = row
    for i, row in enumerate(header):
        out[f"MY_HEADER_{i}"] = row[:41]
    return out


def render_custom_template(template_text: str, d: QslCardData) -> str:
    """Substitute {{TAG}} and {{TAG:[<|>|^]width}} placeholders identically to ohf-gui."""
    vars_map = build_template_vars(d)
    out: list[str] = []
    pos = 0
    while True:
        start = template_text.find("{{", pos)
        if start < 0:
            out.append(template_text[pos:])
            break
        out.append(template_text[pos:start])
        end = template_text.find("}}", start + 2)
        if end < 0:
            out.append(template_text[start:])
            break
        token = template_text[start + 2 : end]
        pos = end + 2
        if ":" in token:
            raw_key, spec = token.split(":", 1)
            raw_key, spec = raw_key.strip().upper(), spec.strip()
        else:
            raw_key, spec = token.strip().upper(), None
        if raw_key not in vars_map:
            out.append("{{" + token + "}}")
            continue
        val = vars_map[raw_key]
        if spec:
            align = "<"
            if spec[0] in "<>^":
                align, spec = spec[0], spec[1:]
            if spec.isdigit():
                w = int(spec)
                if len(val) > w:
                    val = (val[: w - 2] + "..") if w >= 3 else val[:w]
                if align == ">":
                    val = val.rjust(w)
                elif align == "^":
                    val = val.center(w)
                else:
                    val = val.ljust(w)
        out.append(val)
    return "".join(out)


# ---------------------------------------------------------------------------
# Populate QslCardData from Live `ohf-daemon` Telemetry
# ---------------------------------------------------------------------------

def populate_from_daemon(
    status: dict[str, Any],
    heard: list[dict[str, Any]],
    peer_override: str = "",
) -> QslCardData:
    """Build QslCardData from a live daemon STATUS + GET_HEARD snapshot."""
    d = QslCardData()
    now_utc = datetime.now(timezone.utc)
    d.date_utc = now_utc.strftime("%Y-%m-%d")
    d.time_utc = now_utc.strftime("%H:%M UTC")

    if status.get("callsign"):
        d.my_call = str(status["callsign"]).strip().upper()
    if status.get("beacon_grid"):
        d.my_grid = str(status["beacon_grid"]).strip()

    connected_peer = str(status.get("peer") or "").strip().upper()
    target_peer = peer_override.strip().upper() or connected_peer

    heard_match: dict[str, Any] | None = None
    if target_peer:
        for h in heard:
            if str(h.get("callsign", "")).strip().upper() == target_peer:
                heard_match = h
                break
    elif heard:
        # Not connected and no --peer given: pick the most recently heard station
        heard_match = heard[0]
        target_peer = str(heard_match.get("callsign", "")).strip().upper()

    d.peer_call = target_peer
    using_connected = bool(connected_peer and target_peer == connected_peer and status.get("state") == "CONNECTED")

    if heard_match is not None:
        if heard_match.get("grid"):
            d.peer_grid = str(heard_match["grid"]).strip()

    if using_connected:
        d.source_note = "live connected session via ohf-daemon"
        d.dial_freq_hz = status.get("dial_freq_hz")
        d.carrier_hz = status.get("session_carrier_hz")
        if d.dial_freq_hz is not None:
            d.rf_freq_hz = float(d.dial_freq_hz) + float(d.carrier_hz or 0.0)
        elif heard_match and heard_match.get("rf_freq_hz"):
            d.rf_freq_hz = float(heard_match["rf_freq_hz"])
        d.gear = str(status.get("tx_gear") or "")
        d.tx_bps = int(status["tx_bps"]) if status.get("tx_bps") is not None else None
        d.narrow_only = bool(status.get("narrow_only", False))
        d.rx_snr_db = status.get("rx_snr_db")
        d.rx_evm_db = status.get("rx_evm_db")
        d.rx_cfo_hz = status.get("rx_cfo_hz")
        d.delay_spread_ms = status.get("delay_spread_ms")
        d.doppler_coherence = status.get("doppler_coherence")
        d.frames_tx = status.get("frames_tx")
        d.frames_rx = status.get("frames_rx")
        d.harq_repairs_tx = status.get("harq_repairs_tx")
        d.harq_repairs_rx = status.get("harq_repairs_rx")
        d.session_id = status.get("session_id")
    elif heard_match is not None:
        d.source_note = "live heard-list telemetry via ohf-daemon"
        d.dial_freq_hz = status.get("dial_freq_hz")
        d.carrier_hz = heard_match.get("carrier_hz")
        d.rf_freq_hz = heard_match.get("rf_freq_hz")
        if d.rf_freq_hz is None and d.dial_freq_hz is not None:
            d.rf_freq_hz = float(d.dial_freq_hz) + float(d.carrier_hz or 0.0)
        d.gear = str(heard_match.get("gear") or status.get("tx_gear") or "")
        d.narrow_only = bool(status.get("narrow_only", False))
        d.rx_snr_db = heard_match.get("snr_db")
        d.rx_evm_db = heard_match.get("evm_db")
        d.rx_cfo_hz = heard_match.get("cfo_hz")
        d.delay_spread_ms = heard_match.get("delay_spread_ms")
        d.doppler_coherence = heard_match.get("doppler_coherence")
    else:
        d.source_note = "live daemon status (no peer heard yet)"
        d.dial_freq_hz = status.get("dial_freq_hz")
        d.carrier_hz = status.get("session_carrier_hz")
        if d.dial_freq_hz is not None:
            d.rf_freq_hz = float(d.dial_freq_hz) + float(d.carrier_hz or 0.0)
        d.gear = str(status.get("tx_gear") or "")
        d.tx_bps = int(status["tx_bps"]) if status.get("tx_bps") is not None else None
        d.narrow_only = bool(status.get("narrow_only", False))

    tc = status.get("tx_check") or {}
    if isinstance(tc, dict) and tc.get("best_evm_db") is not None:
        tc_peer = str(tc.get("best_peer") or "").upper()
        if not target_peer or not tc_peer or tc_peer == target_peer:
            d.tx_check_state = str(tc.get("state") or "")
            d.tx_check_evm_db = float(tc["best_evm_db"])
            d.tx_check_gear = str(tc.get("best_gear") or "")
            d.tx_check_peer = tc_peer

    return d


# ---------------------------------------------------------------------------
# Stream #2 Over-the-Air File Transfer Helper
# ---------------------------------------------------------------------------

def send_card_over_hf(
    cli: OhfApiClient,
    filename: str,
    card_bytes: bytes,
    peer: str = "",
    gear: str | None = None,
    no_compress: bool = False,
) -> int:
    """Send rendered QSL card bytes over open-hf-2800 L2 Stream #2."""
    st = cli.get_status()
    if st.get("state") != "CONNECTED":
        if not peer:
            print("[ohf-qsl] Not connected to a peer; pass --peer <CALL> to connect first.", file=sys.stderr)
            return 1
        print(f"[ohf-qsl] Connecting to {peer}...", flush=True)
        cli.connect_peer(peer, gear=gear)
        deadline = time.monotonic() + 25.0
        while time.monotonic() < deadline:
            ev = cli.next_event(timeout=0.3)
            if ev and ev.get("event") == "STATE" and ev.get("state") == "CONNECTED":
                break
        else:
            print(f"[ohf-qsl] Timed out waiting for CONNECT to {peer}.", file=sys.stderr)
            return 1

    stream_bytes, digest = pack_file_stream_payload_bytes(filename, card_bytes)
    total_stream = len(stream_bytes)

    cli.open_stream(
        FILE_STREAM_ID,
        name=filename,
        compressible=not no_compress,
        urgent=False,
        resume_offset=0,
    )
    t_start = time.monotonic()
    print(
        f"[ohf-qsl] Sending {filename} ({len(card_bytes):,} B card, {total_stream:,} B stream, "
        f"sha256={digest[:12]}...) over Stream #2...",
        flush=True,
    )
    cli.send_stream_data(FILE_STREAM_ID, stream_bytes, fin=True)

    last_acked = 0
    while True:
        ev = cli.next_event(timeout=0.25)
        if ev and ev.get("event") == "STREAM_RESUME_REQ" and ev.get("stream_id") == FILE_STREAM_ID:
            new_off = int(ev["rx_offset"])
            print(f"[ohf-qsl] Peer requested STREAM_RESUME at byte {new_off:,}", flush=True)
            last_acked = new_off
            cli.open_stream(FILE_STREAM_ID, name=filename, compressible=not no_compress, resume_offset=new_off)
            cli.send_stream_data(FILE_STREAM_ID, stream_bytes[new_off:], fin=True)
        elif ev and ev.get("event") == "STATE" and ev.get("state") == "IDLE":
            print("[ohf-qsl] Link disconnected before QSL transfer completed.", file=sys.stderr)
            return 1

        st = cli.get_status()
        acked = int((st.get("stream_tx_acked") or {}).get(str(FILE_STREAM_ID), last_acked))
        queued = int((st.get("stream_tx_queued") or {}).get(str(FILE_STREAM_ID), 0))
        if acked > last_acked:
            last_acked = acked
            pct = min(100.0, 100.0 * acked / float(max(total_stream, 1)))
            snr = st.get("rx_snr_db")
            snr_s = f" | SNR={snr:+.1f} dB" if snr is not None else ""
            print(
                f"[ohf-qsl] {filename}  {acked:,} / {total_stream:,} B ({pct:5.1f}%) | "
                f"Gear={st.get('tx_gear')} ({st.get('tx_bps')} bps){snr_s}",
                flush=True,
            )

        if queued == 0 and st.get("in_flight_seq") is None and acked >= total_stream:
            elapsed = max(time.monotonic() - t_start, 0.05)
            print(
                f"[ohf-qsl] QSL card delivered in {elapsed:.1f}s! "
                f"Gear={st.get('tx_gear')} HARQ repairs={st.get('harq_repairs_tx')}",
                flush=True,
            )
            return 0


# ---------------------------------------------------------------------------
# Serial Counter & Filename Helpers
# ---------------------------------------------------------------------------

def _next_card_serial(counter_file: Path, prefix: str = "BETA", increment: bool = True) -> str:
    n = 1
    if counter_file.exists():
        try:
            n = int(counter_file.read_text(encoding="utf-8").strip()) + 1
        except Exception:
            n = 1
    if increment:
        counter_file.parent.mkdir(parents=True, exist_ok=True)
        counter_file.write_text(f"{n}\n", encoding="utf-8")
    return f"{prefix}-{n:03d}"


def _safe_call_slug(call: str) -> str:
    cleaned = "".join(ch if ch.isalnum() else "-" for ch in call.strip().upper())
    return cleaned.strip("-") or "QSO"


def _default_filename(d: QslCardData) -> str:
    if d.blank_mode:
        return f"QSL_{_safe_call_slug(d.my_call)}_template.txt"
    ts = datetime.now(timezone.utc).strftime("%Y%m%d_%H%MZ")
    return f"QSL_{_safe_call_slug(d.my_call)}_to_{_safe_call_slug(d.peer_call)}_{ts}.txt"


# ---------------------------------------------------------------------------
# CLI Entrypoint
# ---------------------------------------------------------------------------

def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="Generate (and optionally HF-transmit) an ASCII QSL card filled live from open-hf-2800."
    )
    p.add_argument("--host", default="127.0.0.1", help="ohf-daemon L2 API host (default: 127.0.0.1)")
    p.add_argument("--port", type=int, default=7350, help="ohf-daemon L2 API port (default: 7350; check LOCAL :<port> in ohf-gui)")

    mode = p.add_argument_group("Operation Mode")
    mode.add_argument("--template", default="", help="Path to a custom {{TAG}} QSL template (.txt/.qsl) compatible with ohf-gui")
    mode.add_argument("--offline", action="store_true", help="Do not connect to ohf-daemon; fill from CLI flags")
    mode.add_argument("--blank", action="store_true", help="Generate a blank fillable QSL card template (implies --offline)")
    mode.add_argument("--save", action="store_true", help="Save rendered QSL card .txt into --out-dir")
    mode.add_argument("--out", default="", help="Write rendered QSL card to this exact file path")
    mode.add_argument("--out-dir", default="./qsl_cards", help="Directory for --save / --send copies (default: ./qsl_cards)")
    mode.add_argument("--send", action="store_true", help="Transmit the rendered QSL card to the peer over HF Stream #2")
    mode.add_argument("--no-compress", action="store_true", help="Disable L2 compression when using --send")
    mode.add_argument("--quiet", action="store_true", help="Do not print the card to stdout when saving/sending")

    stn = p.add_argument_group("Station Defaults & Overrides")
    stn.add_argument("--my-call", default="", help="Override your callsign (default: from daemon, or NT7S offline)")
    stn.add_argument("--op", default="JASON", help="Operator first name (default: JASON)")
    stn.add_argument("--qth", default="AMITY, OR", help="Station QTH (default: AMITY, OR)")
    stn.add_argument("--my-grid", default="", help="Override your Maidenhead grid (default: daemon beacon_grid or CN85kc)")
    stn.add_argument("--url", default="nt7s.com", help="Station website/blog shown in header (default: nt7s.com)")
    stn.add_argument("--rig", default="", help="Your transceiver (e.g. 'IC-7300')")
    stn.add_argument("--pwr", default="", help="Your TX power (e.g. '45 W')")
    stn.add_argument("--ant", default="", help="Your antenna (e.g. '40/20m Dipole')")
    stn.add_argument("--remarks", default="", help="Custom remarks line on the card")
    stn.add_argument("--card-id", default="", help="Explicit card serial (e.g. 'BETA-001')")
    stn.add_argument(
        "--counter-file",
        default="",
        help="Path to auto-incrementing card serial file (e.g. qsl_cards/.counter -> BETA-001, BETA-002...)",
    )
    stn.add_argument("--tnx-qsl", action="store_true", help="Mark TNX QSL [X] instead of PSE QSL [X]")

    qso = p.add_argument_group("QSO & Telemetry Overrides")
    qso.add_argument("--peer", default="", help="Peer callsign (selects from daemon Heard List or overrides connected peer)")
    qso.add_argument("--peer-grid", default="", help="Peer Maidenhead grid override")
    qso.add_argument("--freq-mhz", type=float, default=None, help="RF center frequency in MHz (e.g. 14.1165)")
    qso.add_argument("--dial-mhz", type=float, default=None, help="Rig dial frequency in MHz (e.g. 14.145)")
    qso.add_argument("--carrier-hz", type=float, default=None, help="Audio carrier offset in Hz (e.g. 1500)")
    qso.add_argument("--band", default="", help="Band override (e.g. 20m)")
    qso.add_argument("--gear", default="", help="Gear override (G0..G7 or N1..N3)")
    qso.add_argument("--snr", type=float, default=None, help="RX SNR override in dB")
    qso.add_argument("--evm", type=float, default=None, help="RX EVM override in dB")
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    offline = bool(args.offline or args.blank)
    if args.send and offline:
        print("[ohf-qsl] Cannot combine --send with --offline/--blank.", file=sys.stderr)
        return 2

    cli: OhfApiClient | None = None
    try:
        if offline:
            d = QslCardData(
                my_call=args.my_call.strip().upper() or "NT7S",
                my_grid=args.my_grid.strip() or "CN85kc",
                source_note="manual offline entry",
                blank_mode=bool(args.blank),
            )
            if not args.blank:
                now_utc = datetime.now(timezone.utc)
                d.date_utc = now_utc.strftime("%Y-%m-%d")
                d.time_utc = now_utc.strftime("%H:%M UTC")
        else:
            try:
                cli = OhfApiClient(args.host, args.port)
            except OSError as exc:
                print(
                    f"[ohf-qsl] Could not connect to ohf-daemon at {args.host}:{args.port} ({exc}).\n"
                    f"          Tip: If running ohf-gui in Local mode, check the 'LOCAL :<port>' pill in the top bar\n"
                    f"               and pass --port <port>. Or pass --offline / --blank to generate without a daemon.",
                    file=sys.stderr,
                )
                return 1
            st = cli.get_status()
            heard = cli.get_heard()
            d = populate_from_daemon(st, heard, peer_override=args.peer)

        # Apply station defaults & explicit CLI overrides
        if args.my_call:
            d.my_call = args.my_call.strip().upper()
        if args.op:
            d.my_op = args.op.strip()
        if args.qth:
            d.my_qth = args.qth.strip()
        if args.my_grid:
            d.my_grid = args.my_grid.strip()
        if args.url:
            d.my_url = args.url.strip()
        if args.rig:
            d.rig = args.rig.strip()
        if args.pwr:
            d.power = args.pwr.strip()
        if args.ant:
            d.antenna = args.ant.strip()
        if args.remarks:
            d.remarks = args.remarks.strip()
        if args.tnx_qsl:
            d.tnx_qsl = True
            d.pse_qsl = False

        if args.peer:
            d.peer_call = args.peer.strip().upper()
        if args.peer_grid:
            d.peer_grid = args.peer_grid.strip()
        if args.dial_mhz is not None:
            d.dial_freq_hz = args.dial_mhz * 1e6
        if args.carrier_hz is not None:
            d.carrier_hz = args.carrier_hz
        if args.freq_mhz is not None:
            d.rf_freq_hz = args.freq_mhz * 1e6
        if args.band:
            d.band = args.band.strip()
        if args.gear:
            d.gear = args.gear.strip().upper()
            g_meta = GEAR_INFO.get(d.gear)
            if g_meta:
                d.tx_bps = g_meta[0]
                d.narrow_only = g_meta[2]
        if args.snr is not None:
            d.rx_snr_db = args.snr
        if args.evm is not None:
            d.rx_evm_db = args.evm

        will_persist = bool(args.save or args.out or args.send)
        if args.card_id:
            d.card_id = args.card_id.strip()
        elif args.counter_file and not d.blank_mode:
            d.card_id = _next_card_serial(Path(args.counter_file), increment=will_persist)

        if args.template:
            tmpl_text = Path(args.template).read_text(encoding="utf-8")
            card_text = render_custom_template(tmpl_text, d)
            card_bytes = card_text.encode("utf-8")
        else:
            card_text = render_qsl_card(d)
            card_bytes = card_text.encode("ascii")

        if not args.quiet:
            print(card_text, end="")

        saved_path: Path | None = None
        if args.out:
            saved_path = Path(args.out)
            saved_path.parent.mkdir(parents=True, exist_ok=True)
            saved_path.write_bytes(card_bytes)
            print(f"[ohf-qsl] Saved {saved_path} ({len(card_bytes):,} B)", file=sys.stderr)
        elif args.save or args.send:
            out_dir = Path(args.out_dir)
            out_dir.mkdir(parents=True, exist_ok=True)
            saved_path = out_dir / _default_filename(d)
            saved_path.write_bytes(card_bytes)
            print(f"[ohf-qsl] Saved {saved_path} ({len(card_bytes):,} B)", file=sys.stderr)

        if args.send:
            assert cli is not None
            fname = saved_path.name if saved_path is not None else _default_filename(d)
            return send_card_over_hf(
                cli,
                filename=fname,
                card_bytes=card_bytes,
                peer=d.peer_call,
                gear=args.gear or None,
                no_compress=args.no_compress,
            )
        return 0
    finally:
        if cli is not None:
            cli.close()


if __name__ == "__main__":
    raise SystemExit(main())
