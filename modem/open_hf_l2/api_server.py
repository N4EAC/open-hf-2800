"""Layer 2 Link API TCP/IPC Server and Client for open-hf-2800 (JSON-lines over local TCP).

Exposes the three core Layer 2 primitives from docs/06-upper-layers-and-networking.md:
  1. Multiplexed Reliable Streams (`STREAM_OPEN`, `STREAM_DATA`, `STREAM_RESUME`)
  2. Best-Effort FEC-Only Datagrams (`DGRAM_TX`, `DGRAM_RX`)
  3. Live Link Telemetry & Backpressure (`LINK_STATUS`, `STATE`)
"""

from __future__ import annotations

import base64
import json
import math
from pathlib import Path
import queue
import socket
import threading
import time
from typing import Any, Callable

from open_hf_bench.framing import GEAR_ID_TO_IDX
from .callsign import CallsignAddress
from .rig_io import DEFAULT_NARROW_SLOTS_HZ, busy_levels, format_busy_levels, parse_freq_input_hz
from .file_transfer import AutoFileReceiver, FILE_STREAM_ID
from .link_engine import OpenHFLinkEngine
from .phy_bridge import HARQPhyModem
from .regulatory import evaluate_tx_policy
from .telemetry_stream import OhftTelemetryServer, TAG_BEACON, TAG_CRC_OK, TAG_NARROW, TAG_TO_US


#: Longest accepted API command line. Clients send a whole file as one base64 STREAM_DATA line, so this covers a
#: 16 MiB file (~22.4 MB as base64 + JSON). Shared with Rust `MAX_API_LINE_BYTES` in api_srv.rs.
MAX_API_LINE_BYTES = 32 * 1024 * 1024


def _req_bool(req: dict[str, Any], key: str, default: bool | None) -> bool | None:
    """Strict boolean request field (same rule as Rust `parse_opt_bool` in api_srv.rs).

    Missing/null -> `default`; true/false or 0/1 accepted; anything else raises, so e.g. `"enabled": "false"`
    is an error instead of `bool("false") == True` turning the busy override on.
    """
    v = req.get(key)
    if v is None:
        return default
    if isinstance(v, bool):
        return v
    if isinstance(v, int) and v in (0, 1):
        return bool(v)
    raise ValueError(f"'{key}' must be a boolean (true/false), got {json.dumps(v)}")


_U8_MAX = 0xFF
_U16_MAX = 0xFFFF
_U64_MAX = 0xFFFF_FFFF_FFFF_FFFF


def _req_uint(req: dict[str, Any], key: str, default: int | None, max_value: int = _U64_MAX) -> int | None:
    """Strict unsigned integer request field (same rule as Rust `parse_opt_u64`/`_u16`/`_u8` in api_srv.rs).

    Missing/null -> `default`; a JSON integer in `0..=max_value` is accepted; anything else (strings, booleans,
    floats such as `1.0`, negative or out-of-range numbers) raises instead of being coerced with `int()`.
    """
    v = req.get(key)
    if v is None:
        return default
    if isinstance(v, bool) or not isinstance(v, int):
        raise ValueError(f"'{key}' must be a non-negative integer, got {json.dumps(v)}")
    if v < 0 or v > _U64_MAX:
        raise ValueError(f"'{key}' must be a non-negative integer, got {v}")
    if v > max_value:
        raise ValueError(f"'{key}' out of range (0..={max_value}), got {v}")
    return v


def _req_float(req: dict[str, Any], key: str, default: float | None) -> float | None:
    """Strict finite number request field (same rule as Rust `parse_opt_f64` in api_srv.rs).

    Missing/null -> `default`; any finite JSON number is accepted; strings, booleans and NaN/Infinity raise.
    """
    v = req.get(key)
    if v is None:
        return default
    if isinstance(v, bool) or not isinstance(v, (int, float)):
        raise ValueError(f"'{key}' must be a number, got {json.dumps(v)}")
    f = float(v)
    if not math.isfinite(f):
        raise ValueError(f"'{key}' must be a finite number, got {v}")
    return f


def _req_opt_str(req: dict[str, Any], key: str) -> str | None:
    """Optional string request field: missing/null -> None; any other non-string raises (Rust parity)."""
    v = req.get(key)
    if v is None or isinstance(v, str):
        return v
    raise ValueError(f"'{key}' must be a string, got {json.dumps(v)}")


class L2ApiServer:
    """Multi-client local TCP JSON-lines server exposing OpenHFLinkEngine (with optional auto-receive inbox)."""

    def __init__(
        self,
        engine: OpenHFLinkEngine,
        host: str = "127.0.0.1",
        port: int = 7350,
        rx_dir: Path | str | None = None,
        telemetry_server: OhftTelemetryServer | None = None,
        on_shutdown: Callable[[], None] | None = None,
    ) -> None:
        self.engine = engine
        self.host = host
        self.port = int(port)
        self.telemetry_server = telemetry_server
        self._on_shutdown = on_shutdown
        self._srv: socket.socket | None = None
        self._clients: list[socket.socket] = []
        self._clients_lock = threading.Lock()
        self._cal_owner_conn: socket.socket | None = None
        self._running = False
        self._accept_thread: threading.Thread | None = None
        self._status_thread: threading.Thread | None = None
        self._last_status_broadcast_mono: float = 0.0
        self._last_status_key: tuple[Any, ...] | None = None
        self._last_busy: bool | None = None
        self._last_busy_snapshot = time.monotonic()
        self._file_rx_lock = threading.Lock()
        self._file_rx_pending_events: list[dict[str, Any]] = []
        self.file_receiver: AutoFileReceiver | None = (
            AutoFileReceiver(Path(rx_dir), on_event=self._queue_file_rx_event) if rx_dir else None
        )

        # Chain engine callbacks (preserving any existing callbacks, e.g. WinlinkTncShim!)
        self._prev_on_stream_data = engine.on_stream_data
        self._prev_on_dgram_rx_meta = engine.on_dgram_rx_meta
        self._prev_on_dgram_ack = engine.on_dgram_ack
        self._prev_on_beacon_rx = engine.on_beacon_rx
        self._prev_on_spot_rx = engine.on_spot_rx
        self._prev_on_state_change = engine.on_state_change
        self._prev_on_status_update = engine.on_status_update
        self._prev_on_resume_req = engine.on_stream_resume_req
        self._prev_on_stream_abort = engine.on_stream_abort

        engine.on_stream_data = self._on_stream_data
        engine.on_dgram_rx_meta = self._on_dgram_rx_meta
        engine.on_dgram_ack = self._on_dgram_ack
        engine.on_beacon_rx = self._on_beacon_rx
        engine.on_spot_rx = self._on_spot_rx
        engine.on_state_change = self._on_state_change
        engine.on_status_update = self._on_status_update
        engine.on_stream_resume_req = self._on_resume_req
        engine.on_stream_abort = self._on_stream_abort

    @property
    def bound_port(self) -> int:
        if self._srv is None:
            return self.port
        return int(self._srv.getsockname()[1])

    def start(self) -> None:
        if self._running:
            return
        self._srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._srv.bind((self.host, self.port))
        self._srv.listen(8)
        self._srv.settimeout(0.25)
        self._running = True
        self._accept_thread = threading.Thread(target=self._accept_loop, name="ohf-api-accept", daemon=True)
        self._accept_thread.start()
        self._status_thread = threading.Thread(target=self._status_poll_loop, name="ohf-api-status", daemon=True)
        self._status_thread.start()

    @staticmethod
    def _pending_status_key(pending: list[dict[str, Any]]) -> tuple[Any, ...]:
        """Change key for the Pending TX list: state, expiry countdown and whole seconds waited per item."""
        return tuple(
            (
                i["kind"],
                i["seq"],
                i["state"],
                None if i.get("expires_in_sec") is None else int(i["expires_in_sec"]),
                int(i.get("held_sec") or 0.0) if i.get("state") == "waiting" else 0,
            )
            for i in pending
        )

    def _log_busy_snapshot(self, busy: bool, levels: dict[str, Any], reason: str) -> None:
        logger = getattr(self.engine, "logger", None)
        if logger is None:
            return
        try:
            logger.log_event(
                "busy_snapshot",
                reason=reason,
                channel_busy=bool(busy),
                ignore_busy=bool(self.engine.ignore_busy),
                **levels,
            )
        except Exception:
            pass

    def stop(self) -> None:
        self._running = False
        if self._srv is not None:
            try:
                self._srv.close()
            except OSError:
                pass
        with self._clients_lock:
            for c in list(self._clients):
                try:
                    c.close()
                except OSError:
                    pass
            self._clients.clear()
        if self._accept_thread is not None:
            self._accept_thread.join(timeout=1.5)
        if self._status_thread is not None:
            self._status_thread.join(timeout=1.5)

    def _broadcast(self, msg: dict[str, Any]) -> None:
        raw = (json.dumps(msg, separators=(",", ":")) + "\n").encode("utf-8")
        dead: list[socket.socket] = []
        with self._clients_lock:
            for c in self._clients:
                try:
                    c.sendall(raw)
                except OSError:
                    dead.append(c)
            for c in dead:
                if c in self._clients:
                    self._clients.remove(c)
                try:
                    c.close()
                except OSError:
                    pass

    def _queue_file_rx_event(self, ev: dict[str, Any]) -> None:
        """Buffer FILE_RX events while `_file_rx_lock` is held so TCP broadcast runs lock-free."""
        self._file_rx_pending_events.append(ev)

    def _drain_file_rx_events_locked(self) -> list[dict[str, Any]]:
        events = list(self._file_rx_pending_events)
        self._file_rx_pending_events.clear()
        return events

    def _on_stream_data(self, stream_id: int, offset: int, data: bytes, fin: bool) -> None:
        self._broadcast(
            {
                "event": "STREAM_DATA",
                "stream_id": stream_id,
                "offset": offset,
                "data_b64": base64.b64encode(data).decode("ascii"),
                "fin": fin,
            }
        )
        if stream_id == FILE_STREAM_ID and self.file_receiver is not None:
            peer_s = self.engine.peer_addr.format() if self.engine.peer_addr is not None else None
            with self._file_rx_lock:
                self.file_receiver.feed_chunk(offset, data, fin, snr_db=self.engine.last_rx_snr_db, peer=peer_s)
                events = self._drain_file_rx_events_locked()
            for ev in events:
                self._broadcast(ev)
        if self._prev_on_stream_data is not None:
            self._prev_on_stream_data(stream_id, offset, data, fin)

    def _on_dgram_rx_meta(self, meta: dict[str, Any]) -> None:
        payload = meta.get("payload", b"")
        ev = {k: v for k, v in meta.items() if k != "payload"}
        ev["event"] = "DGRAM_RX"
        ev["data_b64"] = base64.b64encode(payload).decode("ascii")
        self._broadcast(ev)
        if self._prev_on_dgram_rx_meta is not None:
            self._prev_on_dgram_rx_meta(meta)

    def _on_dgram_ack(self, ack: dict[str, Any]) -> None:
        self._broadcast({"event": "DGRAM_ACK", **ack})
        if self._prev_on_dgram_ack is not None:
            self._prev_on_dgram_ack(ack)

    def _on_beacon_rx(self, bcn: dict[str, Any]) -> None:
        self._broadcast({"event": "BEACON_RX", **bcn})
        if self._prev_on_beacon_rx is not None:
            self._prev_on_beacon_rx(bcn)

    def _on_spot_rx(self, spot: dict[str, Any]) -> None:
        self._broadcast({"event": "SPOT_RX", **spot})
        if self._prev_on_spot_rx is not None:
            self._prev_on_spot_rx(spot)

    def _on_state_change(self, state: str, peer: str | None) -> None:
        self._broadcast({"event": "STATE", "state": state, "peer": peer})
        # If auto-receive inbox has a partial file on disk from THIS SAME peer when reconnecting, request STREAM_RESUME!
        if state == "CONNECTED" and self.file_receiver is not None:
            resume_off = 0
            with self._file_rx_lock:
                if self.file_receiver.can_resume_from(peer):
                    resume_off = self.file_receiver.partial_bytes
            if resume_off > 0:
                self.engine.request_stream_resume(FILE_STREAM_ID, resume_off)
        if self._prev_on_state_change is not None:
            self._prev_on_state_change(state, peer)

    @staticmethod
    def _status_change_key(status: dict[str, Any]) -> tuple[Any, ...]:
        tx_chk = status.get("tx_check") or {}
        return (
            status.get("dial_freq_hz"),
            status.get("channel_busy"),
            status.get("ignore_busy"),
            status.get("monitor_dgrams"),
            status.get("state"),
            status.get("peer"),
            status.get("tx_gear"),
            status.get("tx_bps"),
            status.get("frames_tx"),
            status.get("frames_rx"),
            status.get("pending_dgrams"),
            status.get("pending_beacons"),
            status.get("tx_queue_bytes"),
            status.get("heard_count"),
            status.get("regulatory_blocks"),
            status.get("narrow_only"),
            status.get("narrow_locked"),
            status.get("beacon_enabled"),
            tx_chk.get("state"),
            tx_chk.get("reports"),
            # fix2-fix6: CAT health, TX queue and BUSY-hold state. Whole seconds waited are included so the
            # GUI's "TX waiting: channel busy for N s" keeps counting with no auto-expire (fix5 default).
            status.get("cat_live"),
            status.get("cat_rig_model"),
            status.get("tx_waiting_busy"),
            None if status.get("tx_waiting_sec") is None else int(status["tx_waiting_sec"]),
            L2ApiServer._pending_status_key(status.get("tx_pending") or []),
            status.get("tx_hold"),
            status.get("calibrating_tx"),
            status.get("tx_gain"),
            status.get("cw_id_enabled"),
            status.get("cw_id_tx_count"),
            status.get("rx_audio_drops"),
            status.get("rx_scans_shed"),
            bool(status.get("rx_scans_shed_recent")),
            (int(status.get("rx_queue_depth") or 0) >= 8),
            tuple((h.get("seq"), h.get("state"), h.get("utc")) for h in (status.get("tx_history") or [])[-3:]),
            # Coaching counters: a new decoded burst / peer report pushes a fresh status at once.
            status.get("rx_channel_seq"),
            status.get("peer_report_seq"),
            tuple(status.get("narrow_slots_hz") or ()),
        )

    def _broadcast_status(self, status: dict[str, Any] | None = None) -> None:
        st = self.engine.get_status() if status is None else status
        self._last_status_key = self._status_change_key(st)
        self._last_status_broadcast_mono = time.monotonic()
        self._broadcast({"event": "LINK_STATUS", **st})

    def _watch_busy(self, now: float) -> None:
        """Trace and log BUSY changes (with detector levels and learned baselines), plus a 30 s snapshot."""
        try:
            backend = self.engine.backend
            busy = bool(backend.is_channel_busy())
        except Exception:
            return
        if self._last_busy is not None and busy != self._last_busy:
            levels = busy_levels(backend)
            self.engine._trace(f"[BUSY] Channel {'BUSY' if busy else 'clear'}{format_busy_levels(levels)}")
            self._log_busy_snapshot(busy, levels, "busy_change")
        self._last_busy = busy
        if now - self._last_busy_snapshot >= 30.0:
            self._last_busy_snapshot = now
            levels = busy_levels(backend)
            det = getattr(getattr(backend, "_detector", None), "busy_detector", None)
            take = getattr(det, "take_period_stats", None)
            if callable(take):
                # fix11: unbiased share of time BUSY, flips and hot hops per branch over the last ~30 s
                # (busy_change snapshots alone over-sample the busy side).
                levels["period"] = take()
            self._log_busy_snapshot(busy, levels, "periodic")

    def _status_poll_loop(self) -> None:
        """Periodically refresh CAT dial frequency and dynamic status for connected GUI/CLI clients."""
        last_poll = 0.0
        last_busy_poll = 0.0
        while self._running:
            time.sleep(0.25)
            if not self._running:
                break
            now = time.monotonic()
            if (now - last_busy_poll) >= 0.5:
                last_busy_poll = now
                self._watch_busy(now)
            if (now - last_poll) < 1.0:
                continue
            with self._clients_lock:
                has_clients = bool(self._clients)
            if not has_clients:
                continue
            last_poll = now
            try:
                st = self.engine.get_status()
                key = self._status_change_key(st)
                if key != self._last_status_key or (now - self._last_status_broadcast_mono) >= 2.0:
                    self._broadcast_status(st)
            except Exception:
                pass

    def _on_status_update(self, status: dict[str, Any]) -> None:
        self._broadcast_status(status)
        if self._prev_on_status_update is not None:
            self._prev_on_status_update(status)

    def _on_resume_req(self, stream_id: int, rx_offset: int) -> None:
        self._broadcast({"event": "STREAM_RESUME_REQ", "stream_id": stream_id, "rx_offset": rx_offset})
        if self._prev_on_resume_req is not None:
            self._prev_on_resume_req(stream_id, rx_offset)

    def _on_stream_abort(self, stream_id: int, side: str, by: str) -> None:
        if stream_id == FILE_STREAM_ID and side == "rx" and self.file_receiver is not None:
            reason = "Aborted by peer" if by == "peer" else "Aborted by operator"
            peer = self.engine.peer_addr.format() if self.engine.peer_addr is not None else None
            with self._file_rx_lock:
                self.file_receiver.abort(reason=reason, peer=peer)
                events = self._drain_file_rx_events_locked()
            for ev in events:
                self._broadcast(ev)
        self._broadcast({"event": "STREAM_ABORT", "stream_id": stream_id, "side": side, "by": by})
        if self._prev_on_stream_abort is not None:
            self._prev_on_stream_abort(stream_id, side, by)

    def _accept_loop(self) -> None:
        assert self._srv is not None
        while self._running:
            try:
                conn, _ = self._srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            conn.settimeout(0.5)
            with self._clients_lock:
                self._clients.append(conn)
            # Push initial status snapshot on connect
            try:
                snap = {"event": "LINK_STATUS", **self.engine.get_status()}
                conn.sendall((json.dumps(snap, separators=(",", ":")) + "\n").encode("utf-8"))
            except OSError:
                pass
            threading.Thread(target=self._client_loop, args=(conn,), daemon=True).start()

    def _client_loop(self, conn: socket.socket) -> None:
        buf = bytearray()
        # Bytes of `buf` already searched for b"\n": only new data is scanned, so a long STREAM_DATA line (a whole
        # file as base64) costs O(n), not a full rescan per recv. Same as Rust `client_loop`.
        scanned = 0
        try:
            while self._running:
                try:
                    chunk = conn.recv(65536)
                except socket.timeout:
                    continue
                if not chunk:
                    break
                buf.extend(chunk)
                while (idx := buf.find(b"\n", scanned)) >= 0:
                    line = bytes(buf[:idx]).strip()
                    del buf[: idx + 1]
                    scanned = 0
                    if not line:
                        continue
                    resp = self._handle_cmd(line, conn=conn)
                    conn.sendall((json.dumps(resp, separators=(",", ":")) + "\n").encode("utf-8"))
                scanned = len(buf)
                if len(buf) > MAX_API_LINE_BYTES:
                    # No newline within the cap: refuse rather than buffer without bound, then hang up
                    # (the stream cannot be resynchronised mid-line).
                    err = {"ok": False, "error": f"Command line exceeds {MAX_API_LINE_BYTES}-byte limit; closing connection"}
                    conn.sendall((json.dumps(err, separators=(",", ":")) + "\n").encode("utf-8"))
                    break
        except OSError:
            pass
        finally:
            stop_cal = False
            with self._clients_lock:
                if conn in self._clients:
                    self._clients.remove(conn)
                if self._cal_owner_conn is conn or not self._clients:
                    if self._cal_owner_conn is conn:
                        self._cal_owner_conn = None
                    stop_cal = True
            if stop_cal and self.engine.is_calibrating_tx():
                try:
                    self.engine.stop_calibrate_tx()
                except Exception:
                    pass
            try:
                conn.close()
            except OSError:
                pass

    def _handle_cmd(self, line: bytes, conn: socket.socket | None = None) -> dict[str, Any]:
        try:
            req = json.loads(line.decode("utf-8"))
            cmd = str(req.get("cmd", "")).upper()
            if cmd == "STATUS":
                return {"ok": True, "event": "LINK_STATUS", **self.engine.get_status()}
            if cmd == "CONNECT":
                c_hz = _req_float(req, "carrier_hz", None)
                self.engine.connect(str(req["peer"]), initial_gear=req.get("gear"), carrier_hz=c_hz)
                return {"ok": True, "cmd": cmd}
            if cmd == "DISCONNECT":
                self.engine.disconnect()
                return {"ok": True, "cmd": cmd}
            if cmd == "ABORT":
                self.engine.abort()
                self._broadcast_status()
                return {"ok": True, "cmd": cmd}
            if cmd == "SET_CW_ID":
                enabled = self.engine.set_cw_id_enabled(_req_bool(req, "enabled", True))
                self._broadcast_status()
                return {"ok": True, "cmd": cmd, "cw_id_enabled": enabled}
            if cmd == "STREAM_OPEN":
                self.engine.open_stream(
                    stream_id=_req_uint(req, "stream_id", 1, _U8_MAX),
                    name=str(req.get("name", "")),
                    compressible=_req_bool(req, "compressible", True),
                    urgent=_req_bool(req, "urgent", False),
                    resume_offset=_req_uint(req, "resume_offset", 0),
                )
                return {"ok": True, "cmd": cmd}
            if cmd == "STREAM_DATA":
                raw = base64.b64decode(req["data_b64"])
                q_len = self.engine.send_stream_data(
                    stream_id=_req_uint(req, "stream_id", 1, _U8_MAX),
                    data=raw,
                    fin=_req_bool(req, "fin", False),
                    urgent=_req_bool(req, "urgent", None),
                    compressible=_req_bool(req, "compressible", None),
                )
                return {"ok": True, "cmd": cmd, "tx_buf_bytes": q_len}
            if cmd == "STREAM_RESUME":
                self.engine.request_stream_resume(
                    _req_uint(req, "stream_id", 1, _U8_MAX), _req_uint(req, "rx_offset", 0)
                )
                return {"ok": True, "cmd": cmd}
            if cmd == "STREAM_ABORT":
                stream_id = _req_uint(req, "stream_id", FILE_STREAM_ID, _U8_MAX)
                raw_side = req.get("side")
                if raw_side is None:
                    side = "tx"
                elif isinstance(raw_side, str):
                    side = raw_side.strip().lower()
                else:
                    raise ValueError(f"'side' must be a string, got {raw_side!r}")
                aborted = self.engine.abort_stream(stream_id, side)
                self._broadcast_status()
                return {"ok": True, "cmd": cmd, "stream_id": stream_id, "side": side, "aborted": aborted}
            if cmd == "DGRAM_TX":
                raw = base64.b64decode(req["data_b64"])
                seq = self.engine.send_datagram(
                    dst_callsign=str(req.get("dst", "CQ")),
                    payload=raw,
                    gear_id=req.get("gear"),
                    stream_id=_req_uint(req, "stream_id", 0, _U8_MAX),
                    seq=_req_uint(req, "seq", None, _U16_MAX),
                    rv=_req_uint(req, "rv", 0, _U8_MAX),
                    ack_req=_req_bool(req, "ack_req", False),
                    carrier_hz=_req_float(req, "carrier_hz", None),
                    backoff_ms=_req_float(req, "backoff_ms", 0.0),
                )
                return {"ok": True, "cmd": cmd, "seq": seq}
            if cmd == "DGRAM_CANCEL":
                n_cancelled = self.engine.cancel_pending_dgrams()
                return {"ok": True, "cmd": cmd, "cancelled": n_cancelled}
            if cmd == "SET_MONITOR":
                enabled = _req_bool(req, "enabled", True)
                self.engine.set_monitor_dgrams(enabled)
                self._broadcast_status()
                return {"ok": True, "cmd": cmd, "monitor_dgrams": enabled}
            if cmd == "SET_NARROW_SLOTS":
                enabled_opt = _req_bool(req, "enabled", None)
                slots_raw = req.get("slots_hz")
                slots_opt: list[float] | None = None
                if slots_raw is not None:
                    if not isinstance(slots_raw, list):
                        raise ValueError(f"'slots_hz' must be an array of numbers, got {type(slots_raw).__name__}")
                    if len(slots_raw) > 8:
                        raise ValueError("'slots_hz' accepts at most 8 slot frequencies")
                    parsed_slots: list[float] = []
                    for item in slots_raw:
                        if isinstance(item, bool) or not isinstance(item, (int, float)):
                            raise ValueError(f"'slots_hz' elements must be numbers, got {type(item).__name__}")
                        fv = float(item)
                        if not math.isfinite(fv) or fv < 250.0 or fv > 2800.0:
                            raise ValueError(f"'slots_hz' frequency {fv} Hz must be in 250..=2800 Hz")
                        parsed_slots.append(fv)
                    slots_opt = parsed_slots
                if enabled_opt is False and slots_opt:
                    raise ValueError("Cannot set 'enabled': false with non-empty 'slots_hz'")
                if enabled_opt is True and slots_opt is not None and len(slots_opt) == 0:
                    raise ValueError("Cannot set 'enabled': true with empty 'slots_hz'")
                if slots_opt is not None:
                    target_slots = slots_opt
                elif enabled_opt is True:
                    target_slots = [float(f) for f in DEFAULT_NARROW_SLOTS_HZ]
                elif enabled_opt is False:
                    target_slots = []
                else:
                    raise ValueError("SET_NARROW_SLOTS requires 'enabled' or 'slots_hz'")
                ok, applied, err = self.engine.set_narrow_slots_hz(target_slots)
                if ok:
                    self._broadcast_status()
                    return {"ok": True, "cmd": cmd, "enabled": bool(applied), "narrow_slots_hz": applied}
                return {
                    "ok": False,
                    "cmd": cmd,
                    "enabled": bool(applied),
                    "narrow_slots_hz": applied,
                    "error": err or "SET_NARROW_SLOTS failed",
                }
            if cmd == "SET_TX_HOLD":
                hold = self.engine.set_tx_hold(_req_bool(req, "enabled", True))
                # Synchronous, in order, through the one status path (no ad-hoc threads racing it).
                self._broadcast_status()
                return {"ok": True, "cmd": cmd, "tx_hold": hold}
            if cmd == "TX_CANCEL":
                seq = _req_uint(req, "seq", None, _U16_MAX)
                kind = req.get("kind")
                n = self.engine.cancel_pending_tx(
                    seq,
                    kind=str(kind) if kind is not None else None,
                )
                self._broadcast_status()
                return {"ok": True, "cmd": cmd, "cancelled": n}
            if cmd == "SET_BUSY_SETTINGS":
                ok, cur, err = self.engine.set_busy_settings(
                    _req_opt_str(req, "sensitivity"), _req_float(req, "extra_offset_db", None), source="api"
                )
                resp = {"ok": ok, "cmd": cmd, **cur}
                if err:
                    resp["error"] = err
                self._broadcast_status()
                return resp
            if cmd == "SET_TX_EXPIRE":
                applied = self.engine.set_tx_expire(_req_float(req, "tx_expire_sec", None), source="api")
                self._broadcast_status()
                return {"ok": True, "cmd": cmd, "tx_expire_sec": applied}
            if cmd == "SET_IGNORE_BUSY":
                ok = self.engine.set_ignore_busy(_req_bool(req, "enabled", True))
                resp = {"ok": ok, "cmd": cmd, "ignore_busy": self.engine.ignore_busy}
                if not ok:
                    resp["error"] = "Busy override is not available in --unattended mode"
                # Push the new state to every client so GUI checkboxes reflect what the daemon did.
                self._broadcast_status()
                return resp
            if cmd == "GET_HEARD":
                max_age = _req_float(req, "max_age_sec", None)
                return {"ok": True, "cmd": cmd, "heard": self.engine.get_heard(max_age_sec=max_age)}
            if cmd == "BEACON_TX":
                bseq = self.engine.send_beacon_now(
                    grid=req.get("grid"),
                    pwr_dbm=_req_uint(req, "pwr_dbm", None, _U8_MAX),
                    caps=_req_uint(req, "caps", None, _U8_MAX),
                    narrow_mode=_req_bool(req, "narrow", None),
                    carrier_hz=_req_float(req, "carrier_hz", None),
                )
                return {"ok": True, "cmd": cmd, "beacon_seq": bseq}
            if cmd == "BEACON_CONFIG":
                cfg = self.engine.configure_beacon(
                    grid=str(req.get("grid", "")),
                    pwr_dbm=_req_uint(req, "pwr_dbm", 37, _U8_MAX),
                    interval_sec=_req_float(req, "interval_sec", 0.0),
                    caps=_req_uint(req, "caps", 0, _U8_MAX),
                    narrow_mode=_req_bool(req, "narrow", True),
                    carrier_hz=_req_float(req, "carrier_hz", 1500.0),
                )
                self._broadcast_status()
                return {"ok": True, "cmd": cmd, "config": cfg}
            if cmd in ("SET_FREQ", "QSY"):
                # Strict like Rust: a wrong-typed field is an error and never clears the manual dial frequency.
                raw_hz = _req_float(req, "freq_hz", None)
                raw_mhz = _req_float(req, "freq_mhz", None)
                raw_txt = req.get("freq")
                if raw_txt is not None and (isinstance(raw_txt, bool) or not isinstance(raw_txt, (str, int, float))):
                    raise ValueError(f"'freq' must be a frequency string or number, got {json.dumps(raw_txt)}")
                if cmd == "SET_FREQ" and raw_hz is None and raw_mhz is None and raw_txt is None:
                    self.engine.backend.set_manual_freq_hz(None)
                    st = self.engine.get_status()
                    self._broadcast_status(st)
                    return {"ok": True, "cmd": cmd, "freq_hz": st.get("dial_freq_hz"), "source": "cleared"}
                try:
                    if raw_hz is not None:
                        f_hz = float(raw_hz)
                    elif raw_mhz is not None:
                        f_hz = float(raw_mhz) * 1e6
                    elif raw_txt is not None:
                        f_hz = parse_freq_input_hz(str(raw_txt))
                    else:
                        return {"ok": False, "cmd": cmd, "error": "Missing freq_hz, freq_mhz, or freq"}
                except (TypeError, ValueError) as exc:
                    return {"ok": False, "cmd": cmd, "error": str(exc)}
                ok, detail, actual_hz = self.engine.set_dial_freq_hz(f_hz)
                st = self.engine.get_status()
                self._broadcast_status(st)
                if ok:
                    return {"ok": True, "cmd": cmd, "freq_hz": actual_hz, "source": detail}
                return {"ok": False, "cmd": cmd, "error": detail, "freq_hz": actual_hz}
            if cmd == "ID_NOW":
                if _req_bool(req, "cw", False):
                    self.engine.send_cw_id_now(str(req.get("text", "")))
                else:
                    self.engine.send_station_id(str(req.get("text", "")))
                return {"ok": True, "cmd": cmd}
            if cmd == "LIST_AUDIO":
                from .audio_devices import probe_audio_devices

                inputs, outputs, err = probe_audio_devices()
                if err is not None:
                    # Surface the failure so Refresh Devices shows why the lists are empty.
                    return {
                        "ok": False,
                        "cmd": cmd,
                        "error": f"Audio device probe failed: {err}",
                        "inputs": [],
                        "outputs": [],
                    }
                return {"ok": True, "cmd": cmd, "inputs": inputs, "outputs": outputs}
            if cmd == "LIST_SERIAL":
                ports: list[dict[str, Any]] = []
                try:
                    from serial.tools import list_ports

                    for p in list_ports.comports():
                        ports.append(
                            {
                                "port": str(p.device),
                                "description": str(p.description or ""),
                                "vid": p.vid,
                                "pid": p.pid,
                            }
                        )
                except Exception:
                    pass
                return {"ok": True, "cmd": cmd, "ports": ports}
            if cmd == "SET_WATERFALL_FPS":
                fps = _req_uint(req, "fps", 60)
                fps = max(15, min(240, fps))
                if self.telemetry_server is not None:
                    fps = self.telemetry_server.set_fps(fps)
                return {"ok": True, "cmd": cmd, "fps": fps}
            if cmd == "PTT_TEST":
                if self.engine.unattended:
                    return {"ok": False, "cmd": cmd, "error": "PTT_TEST is disabled in --unattended mode"}
                if self.engine.tx_hold:
                    return {"ok": False, "cmd": cmd, "error": "PTT_TEST is blocked while TX Hold is enabled"}
                if self.engine.backend.is_tx_active():
                    return {"ok": False, "cmd": cmd, "error": "Transmitter is already active"}
                dur_ms = max(100, min(1000, _req_uint(req, "duration_ms", 500)))
                ok = self.engine.backend.test_ptt(dur_ms)
                resp_ptt: dict[str, Any] = {"ok": ok, "cmd": cmd, "duration_ms": dur_ms}
                if not ok:
                    resp_ptt["error"] = "PTT driver did not acknowledge key-up (check CAT/CI-V baud, address, or serial port)"
                return resp_ptt
            if cmd == "SET_TX_GAIN":
                gain_f = _req_float(req, "gain", None)
                if gain_f is None:
                    return {"ok": False, "cmd": cmd, "error": "SET_TX_GAIN requires 'gain'"}
                applied = self.engine.set_tx_gain(gain_f)
                self._broadcast_status()
                return {"ok": True, "cmd": cmd, "gain": round(applied, 3)}
            if cmd == "CALIBRATE_TX":
                if self.engine.unattended:
                    return {"ok": False, "cmd": cmd, "error": "CALIBRATE_TX is disabled in --unattended mode"}
                mode = str(req.get("mode", "burst_g4")).lower()
                if mode == "stop":
                    with self._clients_lock:
                        self._cal_owner_conn = None
                    self.engine.stop_calibrate_tx()
                    self._broadcast_status()
                    return {"ok": True, "cmd": cmd, "mode": "stop"}
                dur = _req_float(req, "duration_sec", None)
                gain = _req_float(req, "gain", None)
                ok, info = self.engine.start_calibrate_tx(mode=mode, duration_sec=dur, gain=gain)
                if not ok:
                    return {"ok": False, "cmd": cmd, **info}
                if conn is not None:
                    with self._clients_lock:
                        self._cal_owner_conn = conn
                return {"ok": True, "cmd": cmd, **info}
            if cmd == "SHUTDOWN":
                if self._on_shutdown is not None:
                    threading.Thread(target=self._on_shutdown, daemon=True).start()
                return {"ok": True, "cmd": cmd}
            return {"ok": False, "error": f"Unknown cmd: {cmd}"}
        except Exception as exc:
            return {"ok": False, "error": str(exc)}


class L2ApiClient:
    """Lightweight client for talking to a running L2ApiServer over local TCP."""

    def __init__(self, host: str = "127.0.0.1", port: int = 7350, timeout: float = 3.0) -> None:
        self._sock = socket.create_connection((host, int(port)), timeout=timeout)
        self._sock.settimeout(0.25)
        self.events: queue.Queue[dict[str, Any]] = queue.Queue()
        self._resp_q: queue.Queue[dict[str, Any]] = queue.Queue()
        self._closed = False
        self._rx_thread = threading.Thread(target=self._rx_loop, daemon=True)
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

    def connect_peer(self, peer: str, gear: str | None = None) -> dict[str, Any]:
        req: dict[str, Any] = {"cmd": "CONNECT", "peer": peer}
        if gear:
            req["gear"] = gear
        return self.send_cmd(req)

    def disconnect_peer(self) -> dict[str, Any]:
        return self.send_cmd({"cmd": "DISCONNECT"})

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
                "stream_id": stream_id,
                "name": name,
                "compressible": compressible,
                "urgent": urgent,
                "resume_offset": resume_offset,
            }
        )

    def send_stream_data(self, stream_id: int, data: bytes, fin: bool = False) -> dict[str, Any]:
        return self.send_cmd(
            {
                "cmd": "STREAM_DATA",
                "stream_id": stream_id,
                "data_b64": base64.b64encode(data).decode("ascii"),
                "fin": fin,
            }
        )

    def send_dgram(
        self,
        dst: str,
        data: bytes,
        gear: str | None = None,
        stream_id: int = 0,
        seq: int | None = None,
        rv: int = 0,
        ack_req: bool = False,
        carrier_hz: float | None = None,
        backoff_ms: float = 0.0,
    ) -> dict[str, Any]:
        req: dict[str, Any] = {
            "cmd": "DGRAM_TX",
            "dst": dst,
            "stream_id": int(stream_id),
            "data_b64": base64.b64encode(data).decode("ascii"),
            "rv": int(rv),
            "ack_req": bool(ack_req),
            "backoff_ms": float(backoff_ms),
        }
        if gear:
            req["gear"] = gear
        if seq is not None:
            req["seq"] = int(seq)
        if carrier_hz is not None:
            req["carrier_hz"] = float(carrier_hz)
        return self.send_cmd(req)

    def cancel_dgrams(self) -> dict[str, Any]:
        return self.send_cmd({"cmd": "DGRAM_CANCEL"})

    def abort(self) -> dict[str, Any]:
        return self.send_cmd({"cmd": "ABORT"})

    def set_cw_id(self, enabled: bool = True) -> dict[str, Any]:
        return self.send_cmd({"cmd": "SET_CW_ID", "enabled": bool(enabled)})

    def set_monitor(self, enabled: bool = True) -> dict[str, Any]:
        return self.send_cmd({"cmd": "SET_MONITOR", "enabled": bool(enabled)})

    def set_narrow_slots(
        self, enabled: bool | None = None, slots_hz: list[float] | None = None
    ) -> dict[str, Any]:
        req: dict[str, Any] = {"cmd": "SET_NARROW_SLOTS"}
        if enabled is not None:
            req["enabled"] = bool(enabled)
        if slots_hz is not None:
            req["slots_hz"] = [float(f) for f in slots_hz]
        return self.send_cmd(req)

    def set_ignore_busy(self, enabled: bool = True) -> dict[str, Any]:
        return self.send_cmd({"cmd": "SET_IGNORE_BUSY", "enabled": bool(enabled)})

    def get_heard(self, max_age_sec: float | None = None) -> dict[str, Any]:
        req: dict[str, Any] = {"cmd": "GET_HEARD"}
        if max_age_sec is not None:
            req["max_age_sec"] = float(max_age_sec)
        return self.send_cmd(req)

    def send_beacon(
        self,
        grid: str | None = None,
        pwr_dbm: int | None = None,
        caps: int | None = None,
        narrow: bool = True,
        carrier_hz: float | None = None,
    ) -> dict[str, Any]:
        req: dict[str, Any] = {"cmd": "BEACON_TX", "narrow": bool(narrow)}
        if grid is not None:
            req["grid"] = grid
        if pwr_dbm is not None:
            req["pwr_dbm"] = int(pwr_dbm)
        if caps is not None:
            req["caps"] = int(caps)
        if carrier_hz is not None:
            req["carrier_hz"] = float(carrier_hz)
        return self.send_cmd(req)

    def configure_beacon(
        self,
        grid: str,
        pwr_dbm: int = 37,
        interval_sec: float = 0.0,
        caps: int = 0,
        narrow: bool = True,
        carrier_hz: float = 1500.0,
    ) -> dict[str, Any]:
        return self.send_cmd(
            {
                "cmd": "BEACON_CONFIG",
                "grid": grid,
                "pwr_dbm": int(pwr_dbm),
                "interval_sec": float(interval_sec),
                "caps": int(caps),
                "narrow": bool(narrow),
                "carrier_hz": float(carrier_hz),
            }
        )

    def set_freq(self, freq_hz: float | None) -> dict[str, Any]:
        return self.send_cmd({"cmd": "SET_FREQ", "freq_hz": freq_hz})

    def qsy(self, freq_hz: float) -> dict[str, Any]:
        return self.send_cmd({"cmd": "QSY", "freq_hz": float(freq_hz)})

    def get_status(self) -> dict[str, Any]:
        return self.send_cmd({"cmd": "STATUS"})

    def next_event(self, timeout: float = 0.5) -> dict[str, Any] | None:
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
