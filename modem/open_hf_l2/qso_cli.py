"""Async FT8-style Rapid QSO / POTA / SOTA / Contest Operator Client (`ohf-qso`).

Features:
  - Zero UTC time slots: transmit and answer callers immediately as soon as RX finishes
  - Live "Calling You" queue populated automatically from both StreamID.RAW_CQ (0) and StreamID.QSO (10)
  - One-keystroke canned responses (`c` CQ, `1..9` answer caller, `t` TU + ADIF log, `n` TU+Next)
  - Connectionless Chase HARQ repeat (`r` re-sends last seq with `rv=3` -> +3 dB soft-combine!)
  - Instant queued-TX abort (`x` -> DGRAM_CANCEL)
  - Full UTF-8 / emoji support with live byte-count vs. 1-codeword budget display
  - Automatic ADIF 3.1.4 logging with POTA/SOTA `MY_SIG`/`MY_SIG_INFO` tags
"""

from __future__ import annotations

import argparse
import base64
from dataclasses import dataclass, field
from datetime import datetime, timezone
from pathlib import Path
import threading
import time
from typing import Any

from open_hf_bench.framing import BeaconCaps

from .api_server import L2ApiClient
from .frames import StreamID
from .rig_io import parse_freq_input_hz
from .qso import (
    QsoMessage,
    append_adif_log,
    format_adif_record,
    format_qso_human,
    gear_1cw_user_bytes,
    pack_qso_cbor,
    unpack_qso_cbor,
)


@dataclass
class CallerEntry:
    """One station currently in the live 'Calling You' queue."""

    callsign: str
    snr_db: float
    carrier_hz: float
    gear: str
    stream_id: int
    last_text: str
    qso_msg: QsoMessage | None = None
    last_seen_mono: float = field(default_factory=time.monotonic)
    rf_freq_hz: float | None = None


@dataclass
class LastTxRecord:
    """Last transmitted QSO datagram (kept for instant rv=3 Chase HARQ repeat)."""

    dst: str
    payload: bytes
    stream_id: int
    seq: int
    gear: str
    carrier_hz: float
    summary: str


# Rapid-QSO default gear: rugged N1 (QPSK R1/2), matching ohf-gui / ohf-tui narrow CQ and Auto-CQ
# (`ohf_app::rapid_qso_gear`), so weak hunters hear every frontend's CQ the same way.
DEFAULT_QSO_GEAR = "N1"


class QsoSessionState:
    """Thread-safe state machine backing `ohf-qso` (also directly unit-testable without stdin)."""

    def __init__(
        self,
        my_call: str,
        profile: str = "casual",
        my_ref: str = "",
        my_exch: str = "599",
        my_grid: str = "",
        pwr_dbm: int = 37,
        gear: str = DEFAULT_QSO_GEAR,
        carrier_hz: float = 1500.0,
        structured: bool = False,
        adif_path: Path | str | None = None,
        backoff_ms: float = 0.0,
    ) -> None:
        self.my_call = my_call.strip().upper()
        self.profile = profile.strip().lower()
        self.my_ref = my_ref.strip().upper()
        self.my_exch = my_exch.strip()
        self.my_grid = my_grid.strip()
        self.pwr_dbm = int(pwr_dbm)
        self.gear = gear.strip().upper()
        self.carrier_hz = float(carrier_hz)
        self.structured = bool(structured)
        self.adif_path = Path(adif_path) if adif_path else Path("./ohf_qso_log.adi")
        self.backoff_ms = float(backoff_ms)

        self.lock = threading.Lock()
        self.callers: list[CallerEntry] = []
        self.heard_slots: dict[str, tuple[float, int, float]] = {}  # callsign -> (carrier_hz, stream_id, snr_db)
        self.active_caller: CallerEntry | None = None
        self.last_tx: LastTxRecord | None = None
        self.logged_calls: list[str] = []
        self.dial_freq_hz: float | None = None

    def beacon_caps(self) -> int:
        caps = int(BeaconCaps.NONE)
        if self.pwr_dbm <= 40:
            caps |= int(BeaconCaps.QRP)
        if self.profile == "pota":
            caps |= int(BeaconCaps.POTA)
        elif self.profile == "sota":
            caps |= int(BeaconCaps.SOTA)
        if not self.gear.startswith("N") and self.gear != "G0":
            caps |= int(BeaconCaps.WIDE)
        return caps

    def ingest_dgram_event(self, ev: dict[str, Any]) -> tuple[str, bool]:
        """Process an incoming DGRAM_RX event; returns (display_line, added_to_caller_queue)."""
        src = str(ev.get("src", "?")).upper()
        dst = str(ev.get("dst", "CQ")).upper()
        sid = int(ev.get("stream_id", 0))
        snr = float(ev.get("snr_db", 0.0))
        carrier = float(ev.get("carrier_hz", 1500.0))
        gear = str(ev.get("gear", "?"))
        addressed = bool(ev.get("addressed_to_us", False))
        rf_hz = ev.get("rf_freq_hz")
        raw = base64.b64decode(ev.get("data_b64", "")) if ev.get("data_b64") else b""

        qso_msg: QsoMessage | None = None
        if sid == int(StreamID.QSO):
            try:
                qso_msg = unpack_qso_cbor(raw)
                text = format_qso_human(qso_msg, dst=dst)
            except Exception:
                text = raw.decode("utf-8", errors="replace")
        else:
            text = raw.decode("utf-8", errors="replace")

        with self.lock:
            self.heard_slots[src] = (carrier, sid, snr)

        queued = False
        if addressed and sid in (int(StreamID.RAW_CQ), int(StreamID.QSO)):
            with self.lock:
                if self.active_caller is not None and self.active_caller.callsign == src:
                    self.active_caller.snr_db = snr
                    self.active_caller.carrier_hz = carrier
                    self.active_caller.last_text = text
                    self.active_caller.qso_msg = qso_msg
                    self.active_caller.last_seen_mono = time.monotonic()
                    if rf_hz is not None:
                        self.active_caller.rf_freq_hz = float(rf_hz)
                else:
                    existing = [c for c in self.callers if c.callsign == src]
                    if existing:
                        c = existing[0]
                        c.snr_db = snr
                        c.carrier_hz = carrier
                        c.gear = gear
                        c.stream_id = sid
                        c.last_text = text
                        c.qso_msg = qso_msg
                        c.last_seen_mono = time.monotonic()
                        if rf_hz is not None:
                            c.rf_freq_hz = float(rf_hz)
                    else:
                        self.callers.append(
                            CallerEntry(
                                callsign=src,
                                snr_db=snr,
                                carrier_hz=carrier,
                                gear=gear,
                                stream_id=sid,
                                last_text=text,
                                qso_msg=qso_msg,
                                rf_freq_hz=float(rf_hz) if rf_hz is not None else None,
                            )
                        )
                    queued = True

        tag = ">>> CALLING YOU" if addressed else f"RX {src}->{dst}"
        comb = " [HARQ]" if ev.get("harq_combined") else ""
        line = f"[{tag}] {src} ({gear} @{carrier:.0f}Hz {snr:+.1f}dB{comb}): {text}"
        return line, queued

    def build_cq_payload(self, custom_text: str = "") -> tuple[int, bytes, str]:
        if self.structured and not custom_text:
            msg = QsoMessage(
                stage="CQ",
                ref=self.my_ref,
                exchange=self.my_grid[:4] if (not self.my_ref and self.my_grid) else "",
                note="POTA" if self.profile == "pota" else ("SOTA" if self.profile == "sota" else ""),
            )
            raw = pack_qso_cbor(msg)
            return int(StreamID.QSO), raw, format_qso_human(msg, dst="CQ")
        if custom_text:
            txt = custom_text.strip()
        elif self.profile == "pota":
            txt = f"CQ POTA {self.my_ref}".strip()
        elif self.profile == "sota":
            txt = f"CQ SOTA {self.my_ref}".strip()
        elif self.profile == "contest":
            txt = f"CQ TEST {self.my_call}".strip()
        else:
            txt = f"CQ DE {self.my_call} {self.my_grid}".strip()
        return int(StreamID.RAW_CQ), txt.encode("utf-8"), txt

    def build_reply_payload(self, caller: CallerEntry, custom_exch: str = "") -> tuple[int, bytes, str]:
        exch = (custom_exch or self.my_exch).strip()
        use_struct = self.structured or (caller.stream_id == int(StreamID.QSO))
        if use_struct:
            msg = QsoMessage(
                stage="EXCH",
                exchange=exch,
                ref=self.my_ref,
                snr_db=int(round(caller.snr_db)),
            )
            raw = pack_qso_cbor(msg)
            return int(StreamID.QSO), raw, format_qso_human(msg, dst=caller.callsign)
        parts = [exch]
        if self.my_ref:
            parts.append(self.my_ref)
        txt = " ".join(p for p in parts if p)
        return int(StreamID.RAW_CQ), txt.encode("utf-8"), txt

    def build_tu_payload(self, caller: CallerEntry, note: str = "73") -> tuple[int, bytes, str]:
        use_struct = self.structured or (caller.stream_id == int(StreamID.QSO))
        if use_struct:
            msg = QsoMessage(stage="TU", note=note)
            raw = pack_qso_cbor(msg)
            return int(StreamID.QSO), raw, format_qso_human(msg, dst=caller.callsign)
        txt = f"TU {note}".strip()
        return int(StreamID.RAW_CQ), txt.encode("utf-8"), txt

    def build_tu_next_payload(self, prev_caller: CallerEntry, next_caller: CallerEntry) -> tuple[int, bytes, str]:
        use_struct = self.structured or (next_caller.stream_id == int(StreamID.QSO))
        if use_struct:
            msg = QsoMessage(
                stage="TUNEXT",
                tu_call=prev_caller.callsign,
                exchange=self.my_exch,
                ref=self.my_ref,
                snr_db=int(round(next_caller.snr_db)),
            )
            raw = pack_qso_cbor(msg)
            return int(StreamID.QSO), raw, format_qso_human(msg, dst=next_caller.callsign)
        txt = f"TU {prev_caller.callsign} {self.my_exch}".strip()
        return int(StreamID.RAW_CQ), txt.encode("utf-8"), txt

    def log_qso_adif(self, caller: CallerEntry, comment: str = "") -> Path:
        my_sig = "POTA" if self.profile == "pota" else ("SOTA" if self.profile == "sota" else "")
        their_sig = ""
        their_sig_info = ""
        rst_rcvd = "599"
        if caller.qso_msg is not None:
            if caller.qso_msg.exchange:
                rst_rcvd = caller.qso_msg.exchange.split()[0][:10]
            if caller.qso_msg.ref:
                their_sig = my_sig or "POTA"
                their_sig_info = caller.qso_msg.ref
        submode = "OHF500" if (self.gear.startswith("N") or self.gear == "G0") else "OHF2800"
        freq_hz = caller.rf_freq_hz or (
            (self.dial_freq_hz + caller.carrier_hz) if self.dial_freq_hz else None
        )
        rec = format_adif_record(
            call=caller.callsign,
            rst_sent=self.my_exch.split()[0] if self.my_exch else "599",
            rst_rcvd=rst_rcvd,
            freq_hz=freq_hz,
            submode=submode,
            my_call=self.my_call,
            my_grid=self.my_grid,
            my_sig=my_sig,
            my_sig_info=self.my_ref,
            sig=their_sig,
            sig_info=their_sig_info,
            comment=comment or f"SNR {caller.snr_db:+.1f}dB | {caller.last_text}",
            when_utc=datetime.now(timezone.utc),
        )
        path = append_adif_log(self.adif_path, rec)
        with self.lock:
            self.logged_calls.append(caller.callsign)
        return path


def build_qso_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="open-hf-2800 Async Rapid QSO / POTA / SOTA / Contest Client")
    p.add_argument("--host", default="127.0.0.1")
    p.add_argument("--port", type=int, default=7350)
    p.add_argument("--profile", choices=["pota", "sota", "contest", "casual"], default="casual")
    p.add_argument("--my-ref", default="", help="Park or summit ref (e.g. US-1234 or W7O/WV-001)")
    p.add_argument("--my-exch", default="599 OR", help="Default canned report/exchange (e.g. '599 OR' or '599 001')")
    p.add_argument("--my-grid", default="", help="4- or 6-char Maidenhead grid (e.g. CN85kc)")
    p.add_argument("--pwr-dbm", type=int, default=37, help="TX power in dBm for beacons (37=5W, 40=10W, 50=100W)")
    p.add_argument(
        "--gear",
        default=DEFAULT_QSO_GEAR,
        help=f"Default QSO gear (500 Hz N1/N2/N3 or Wide G2/G3/G4, default {DEFAULT_QSO_GEAR})",
    )
    p.add_argument(
        "--carrier-hz",
        type=float,
        default=None,
        help="TX audio center Hz (default: auto-pick active daemon slot, or 1500 Hz in single-slot mode)",
    )
    p.add_argument("--mode", choices=["raw", "structured"], default="raw", help="raw=Stream 0 UTF-8, structured=Stream 10 CBOR")
    p.add_argument("--adif", default="./ohf_qso_log.adi", help="ADIF log output path")
    p.add_argument("--backoff-ms", type=float, default=0.0, help="Optional pileup contention jitter (ms)")
    return p


def cli_qso(argv: list[str] | None = None) -> int:
    args = build_qso_parser().parse_args(argv)
    cli = L2ApiClient(args.host, args.port)
    st_snap = cli.get_status()
    my_call = str(st_snap.get("callsign", "NT7S"))
    active_slots: list[float] = [float(x) for x in (st_snap.get("narrow_slots_hz") or [])]
    cli.set_monitor(True)

    gear_up = args.gear.strip().upper()
    is_narrow_gear = gear_up.startswith("N") or gear_up == "G0"
    if args.carrier_hz is not None:
        init_carrier = float(args.carrier_hz)
    elif is_narrow_gear and active_slots:
        # Auto-pick the active 500 Hz slot closest to 1500 Hz (e.g. 1150 or 1700 Hz, right in the flat passband!)
        init_carrier = min(active_slots, key=lambda f: abs(f - 1500.0))
    else:
        init_carrier = 1500.0

    sess = QsoSessionState(
        my_call=my_call,
        profile=args.profile,
        my_ref=args.my_ref,
        my_exch=args.my_exch,
        my_grid=args.my_grid,
        pwr_dbm=args.pwr_dbm,
        gear=gear_up,
        carrier_hz=init_carrier,
        structured=(args.mode == "structured"),
        adif_path=args.adif,
        backoff_ms=args.backoff_ms,
    )
    if st_snap.get("dial_freq_hz"):
        sess.dial_freq_hz = float(st_snap["dial_freq_hz"])

    def _print_queue() -> None:
        with sess.lock:
            act = sess.active_caller
            q = list(sess.callers)
        act_s = f"{act.callsign} ({act.snr_db:+.1f}dB @{act.carrier_hz:.0f}Hz)" if act else "none"
        print(f"\r[QSO] Active={act_s} | Gear={sess.gear} (1-CW={gear_1cw_user_bytes(sess.gear)}B) | Slot={sess.carrier_hz:.0f}Hz | Logged={len(sess.logged_calls)}")
        if not q:
            print("  (Calling You queue is empty)")
        else:
            now = time.monotonic()
            for idx, c in enumerate(q, 1):
                age = max(0.0, now - c.last_seen_mono)
                print(f"  [{idx}] {c.callsign:<10s} {c.snr_db:+5.1f}dB @{c.carrier_hz:4.0f}Hz ({age:4.0f}s) | {c.last_text}")

    def _send_and_record(dst: str, sid: int, payload: bytes, summary: str, carrier_hz: float | None = None, rv: int = 0, seq: int | None = None) -> None:
        c_hz = float(carrier_hz if carrier_hz is not None else sess.carrier_hz)
        lim = gear_1cw_user_bytes(sess.gear)
        cw_note = f"{len(payload)}/{lim}B 1-CW" if len(payload) <= lim else f"{len(payload)}B (>1CW/{lim}B)"
        resp = cli.send_dgram(
            dst=dst,
            data=payload,
            gear=sess.gear,
            stream_id=sid,
            seq=seq,
            rv=rv,
            carrier_hz=c_hz,
            backoff_ms=sess.backoff_ms,
        )
        used_seq = int(resp.get("seq", seq or 0))
        sess.last_tx = LastTxRecord(
            dst=dst,
            payload=payload,
            stream_id=sid,
            seq=used_seq,
            gear=sess.gear,
            carrier_hz=c_hz,
            summary=summary,
        )
        rv_s = f" RV{rv}(Chase +3dB)" if rv > 0 else ""
        print(f"[TX -> {dst}] ({sess.gear} @{c_hz:.0f}Hz s{sid} seq={used_seq}{rv_s} {cw_note}) {summary}", flush=True)

    stop = threading.Event()

    def _prompt() -> str:
        return f"qso [{sess.gear} @{sess.carrier_hz:.0f}Hz]> "

    def _rx_printer() -> None:
        while not stop.is_set():
            ev = cli.next_event(timeout=0.25)
            if ev is None:
                continue
            et = ev.get("event")
            if et == "DGRAM_RX":
                line, queued = sess.ingest_dgram_event(ev)
                print(f"\r{line}", flush=True)
                if queued:
                    _print_queue()
                print(_prompt(), end="", flush=True)
            elif et == "BEACON_RX":
                print(
                    f"\r[BEACON] {ev.get('src')} ({ev.get('gear')} @{ev.get('carrier_hz')}Hz) "
                    f"grid={ev.get('tx_grid') or '-'} pwr={ev.get('tx_pwr_dbm')}dBm "
                    f"SNR={ev.get('snr_db')}dB tau={ev.get('delay_spread_ms')}ms coh={ev.get('coherence')}\n{_prompt()}",
                    end="",
                    flush=True,
                )
            elif et == "DGRAM_ACK":
                print(
                    f"\r[DGRAM ACK] {ev.get('src')} ack_seq={ev.get('ack_seq')} SNR={ev.get('snr_db')}dB rec={ev.get('rec_gear')}\n{_prompt()}",
                    end="",
                    flush=True,
                )
            elif et == "LINK_STATUS":
                if ev.get("dial_freq_hz"):
                    sess.dial_freq_hz = float(ev["dial_freq_hz"])

    t = threading.Thread(target=_rx_printer, daemon=True)
    t.start()

    mode_lbl = "Stream 10 (Structured CBOR)" if sess.structured else "Stream 0 (Raw UTF-8)"
    slots_s = "/".join(f"{f:.0f}" for f in active_slots) + "Hz" if active_slots else "1500Hz (single-slot)"
    print(
        f"[ohf-qso] {my_call} | Profile={sess.profile.upper()} Ref={sess.my_ref or '-'} Exch='{sess.my_exch}' | "
        f"Gear={sess.gear} (1-CW={gear_1cw_user_bytes(sess.gear)}B) @{sess.carrier_hz:.0f}Hz | RX Slots={slots_s} | {mode_lbl}"
    )
    print(
        "Keys: c=CQ | w <CALL>=Answer CQ | 1..9=Answer caller | t=TU+Log ADIF | n=TU+Next | "
        "r=Chase rv=3 repeat | x=Abort TX | b=Beacon | q=Queue/Heard | g <GEAR> | s 1..4|<HZ> | "
        "f|qsy <FREQ|BAND> | m=Raw/Struct | o=Override busy | >text | /quit"
    )
    # Start from the daemon's state, and on exit only undo an override that was switched on here
    override_at_start = bool(st_snap.get("ignore_busy", False))
    override_busy = override_at_start
    try:
        while True:
            try:
                line = input(_prompt())
            except EOFError:
                break
            s = line.strip()
            if not s:
                continue
            low = s.lower()
            if low in ("/quit", "quit", "/exit"):
                break
            if low == "c" or low.startswith("cq "):
                custom = s[3:].strip() if low.startswith("cq ") else ""
                sid, raw, txt = sess.build_cq_payload(custom)
                _send_and_record("CQ", sid, raw, txt)
            elif s.isdigit() and 1 <= int(s) <= 9:
                idx = int(s) - 1
                with sess.lock:
                    if idx >= len(sess.callers):
                        print(f"[QSO] No caller #{s} in queue.")
                        continue
                    caller = sess.callers.pop(idx)
                    sess.active_caller = caller
                sid, raw, txt = sess.build_reply_payload(caller)
                _send_and_record(caller.callsign, sid, raw, txt, carrier_hz=caller.carrier_hz)
            elif low.startswith("w "):
                parts = s.split(maxsplit=2)
                call = parts[1].upper()
                ex = parts[2] if len(parts) > 2 else ""
                with sess.lock:
                    heard_info = sess.heard_slots.get(call)
                if heard_info is not None:
                    reply_hz, reply_sid, reply_snr = heard_info
                else:
                    reply_hz = sess.carrier_hz
                    reply_sid = int(StreamID.QSO if sess.structured else StreamID.RAW_CQ)
                    reply_snr = 0.0
                caller = CallerEntry(
                    callsign=call,
                    snr_db=reply_snr,
                    carrier_hz=reply_hz,
                    gear=sess.gear,
                    stream_id=reply_sid,
                    last_text="",
                )
                with sess.lock:
                    sess.active_caller = caller
                sid, raw, txt = sess.build_reply_payload(caller, custom_exch=ex)
                _send_and_record(call, sid, raw, txt, carrier_hz=reply_hz)
            elif low == "t" or low.startswith("t "):
                note = s[2:].strip() if low.startswith("t ") else "73"
                with sess.lock:
                    caller = sess.active_caller
                    sess.active_caller = None
                if caller is None:
                    print("[QSO] No active station to TU.")
                    continue
                sid, raw, txt = sess.build_tu_payload(caller, note=note)
                _send_and_record(caller.callsign, sid, raw, txt, carrier_hz=caller.carrier_hz)
                adif_p = sess.log_qso_adif(caller)
                print(f"[ADIF] Logged {caller.callsign} -> {adif_p}")
            elif low == "n" or low.startswith("n "):
                pick_idx = int(s.split()[1]) - 1 if (low.startswith("n ") and s.split()[1].isdigit()) else 0
                with sess.lock:
                    prev = sess.active_caller
                    if pick_idx >= len(sess.callers):
                        print("[QSO] No next caller waiting in queue.")
                        continue
                    nxt = sess.callers.pop(pick_idx)
                    sess.active_caller = nxt
                if prev is not None:
                    sid, raw, txt = sess.build_tu_next_payload(prev, nxt)
                    adif_p = sess.log_qso_adif(prev)
                    print(f"[ADIF] Logged {prev.callsign} -> {adif_p}")
                else:
                    sid, raw, txt = sess.build_reply_payload(nxt)
                _send_and_record(nxt.callsign, sid, raw, txt, carrier_hz=nxt.carrier_hz)
            elif low == "r":
                if sess.last_tx is None:
                    print("[QSO] Nothing to repeat yet.")
                    continue
                lt = sess.last_tx
                _send_and_record(lt.dst, lt.stream_id, lt.payload, lt.summary, carrier_hz=lt.carrier_hz, rv=3, seq=lt.seq)
            elif low == "x":
                res = cli.cancel_dgrams()
                print(f"[QSO] Cancelled {res.get('cancelled', 0)} queued TX datagram(s).")
            elif low == "b":
                narrow = sess.gear.startswith("N") or sess.gear == "G0"
                res = cli.send_beacon(
                    grid=sess.my_grid,
                    pwr_dbm=sess.pwr_dbm,
                    caps=sess.beacon_caps(),
                    narrow=narrow,
                    carrier_hz=sess.carrier_hz,
                )
                print(f"[BEACON TX] seq={res.get('beacon_seq')} grid={sess.my_grid or '-'} pwr={sess.pwr_dbm}dBm narrow={narrow}")
            elif low == "q":
                _print_queue()
                heard = cli.get_heard(max_age_sec=900.0).get("heard", [])
                if heard:
                    print("  Recent Heard:")
                    for h in heard[:8]:
                        print(
                            f"    {h['callsign']:<10s} {h['snr_db']:+5.1f}dB ({h['gear']} @{h['carrier_hz']:4.0f}Hz "
                            f"rec={h['rec_narrow_gear']}/{h['rec_wide_gear']} tau={h['delay_spread_ms']:.2f}ms "
                            f"grid={h['grid'] or '-'} {h['age_sec']:.0f}s)"
                        )
            elif low.startswith("g "):
                sess.gear = s.split()[1].upper()
                print(f"[QSO] TX Gear={sess.gear} (1-CW user budget = {gear_1cw_user_bytes(sess.gear)} B)")
            elif low.startswith("s "):
                arg_s = s.split()[1]
                hz = float(arg_s)
                # Shorthand: `s 1`..`s 4` selects active RX slot #1..#4 when multi-slot RX is enabled!
                if active_slots and arg_s.isdigit() and 1 <= int(arg_s) <= len(active_slots):
                    hz = active_slots[int(arg_s) - 1]
                elif hz < 450.0 or hz > 2550.0:
                    valid_s = ", ".join(f"{f:.0f}" for f in active_slots) if active_slots else "600, 1150, 1500, 1700, 2250"
                    print(f"[QSO] Slot {hz:.0f} Hz is outside safe 450..2550 Hz SSB passband! Use {valid_s}" + (f" (or s 1..{len(active_slots)})." if active_slots else "."))
                    continue
                sess.carrier_hz = hz
                print(f"[QSO] TX Carrier Slot = {sess.carrier_hz:.0f} Hz")
            elif low == "m":
                sess.structured = not sess.structured
                print(f"[QSO] Mode = {'Stream 10 (Structured CBOR)' if sess.structured else 'Stream 0 (Raw UTF-8)'}")
            elif low == "o":
                res = cli.set_ignore_busy(not override_busy)
                override_busy = bool(res.get("ignore_busy", False))
                if not res.get("ok"):
                    print(f"[QSO] {res.get('error', 'Busy override refused')}")
                else:
                    print(f"[QSO] Busy override {'ON - listen before transmitting! (o = off)' if override_busy else 'OFF'}")
            elif low.startswith("f ") or low.startswith("qsy ") or low.startswith("/qsy "):
                parts = s.split(maxsplit=1)
                arg = parts[1].strip() if len(parts) > 1 else ""
                try:
                    hz = parse_freq_input_hz(arg)
                except ValueError as exc:
                    print(f"[QSY] {exc}")
                    continue
                res = cli.qsy(hz)
                if res.get("ok"):
                    actual = float(res.get("freq_hz") or hz)
                    sess.dial_freq_hz = actual
                    src = "via CAT" if res.get("source") == "cat" else "(manual — no CAT)"
                    print(f"[QSY] Tuned to {actual / 1e6:.4f} MHz {src}")
                else:
                    print(f"[QSY] Failed: {res.get('error', 'unknown error')}")
            elif s.startswith(">"):
                txt = s[1:].strip()
                dst = sess.active_caller.callsign if sess.active_caller else "CQ"
                c_hz = sess.active_caller.carrier_hz if sess.active_caller else sess.carrier_hz
                _send_and_record(dst, int(StreamID.RAW_CQ), txt.encode("utf-8"), txt, carrier_hz=c_hz)
            else:
                print("Unknown command. Try: c, 1..9, t, n, r, x, b, q, g <GEAR>, s <HZ>, m, o, f|qsy <FREQ|BAND>, >text, /quit")
    except KeyboardInterrupt:
        pass
    finally:
        if override_busy and not override_at_start:
            try:
                cli.set_ignore_busy(False)
            except Exception:
                pass
        stop.set()
        cli.close()
    return 0
