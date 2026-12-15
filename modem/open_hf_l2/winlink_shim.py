"""Profile 1 Pat / Winlink B2F TCP TNC Compatibility Shim for open-hf-2800.

Exposes the VARA-HF-compatible dual-port TCP TNC interface used by Pat (`wl2k-go/transport/vara`),
Winlink Express (P2P), and `linbpq` gateways:
  - Control port (default 8300, CR-terminated ASCII commands):
      MYCALL <CALL> [...], VERSION, PUBLIC ON|OFF, COMPRESSION OFF|TEXT|FILES, CHAT ON|OFF,
      WINLINK SESSION, P2P SESSION, LISTEN ON|OFF|CQ, BW500|BW2300|BW2750,
      CONNECT <SRC> <DST>, DISCONNECT, ABORT, ID, STATUS, CWID
    Async notifications:
      CONNECTED <CALLER> <CALLEE> <BW>, DISCONNECTED, BUFFER <unacked_bytes>,
      PTT ON|OFF, BUSY ON|OFF
  - Data port (default 8301, raw cleartext byte stream):
      Pipes raw Winlink B2F / BBS bytes directly over L2 Reliable Stream #5 (`StreamID.WINLINK`,
      IR-HARQ + ACM + optional zstd), eliminating double-ARQ and header tax.

Note on scope:
  - Ready for 1-to-1 Peer-to-Peer (P2P) email passing via Pat (`pat connect varahf:///...`)
    and private/regional `linbpq` BBS gateways.
  - Official public Winlink CMS directory listing as a named mode requires ARSFI / Winlink Dev Team approval.
"""

from __future__ import annotations

import socket
import threading
import time

from .frames import StreamID
from .link_engine import LinkBusyError, OpenHFLinkEngine


#: Longest accepted VARA control-port command line (shared with Rust `MAX_TNC_CTRL_LINE_BYTES` in winlink.rs).
MAX_TNC_CTRL_LINE_BYTES = 4096

#: Default advertised VARA HF version string (must be >= 4.8.8 for VarAC; matches VARA HF 4.9.3).
DEFAULT_TNC_VARA_VERSION = "4.9.3"

#: Valid VARA HF bandwidth parameters for CQFRAME.
VALID_VARA_BWS = (500, 2300, 2750)


def format_vara_version_reply(raw: str = "") -> str:
    """Format the TNC `VERSION` reply from an optional override, stripping CR/LF/control chars."""
    first_line = (raw or "").splitlines()[0] if (raw or "").splitlines() else ""
    clean = "".join(ch for ch in first_line if ord(ch) >= 32 and ord(ch) != 127).strip()
    if not clean:
        return f"VERSION VARA HF {DEFAULT_TNC_VARA_VERSION} (open-hf-2800)"
    body = clean[8:].strip() if clean.upper().startswith("VERSION ") else clean
    if not body:
        return f"VERSION VARA HF {DEFAULT_TNC_VARA_VERSION} (open-hf-2800)"
    if body.upper().startswith("VARA "):
        return f"VERSION {body}"
    return f"VERSION VARA HF {body} (open-hf-2800)"


def _is_valid_cqframe_call(s: str) -> bool:
    if not (2 <= len(s) <= 15) or not s[0].isascii() or not s[0].isalnum():
        return False
    has_alpha = False
    has_digit = False
    for ch in s:
        if "A" <= ch <= "Z":
            has_alpha = True
        elif "0" <= ch <= "9":
            has_digit = True
        elif ch in ("-", "/"):
            pass
        else:
            return False
    return has_alpha and has_digit


def parse_cqframe_args(parts: list[str], default_bw: int) -> tuple[str, int] | None:
    """Parse `CQFRAME <Source> [<BW>]` tokens (VARA HF bandwidths: 500, 2300, 2750)."""
    if len(parts) < 2 or len(parts) > 3:
        return None
    src = parts[1].strip().upper()
    if not _is_valid_cqframe_call(src):
        return None
    if len(parts) == 3:
        try:
            bw = int(parts[2].strip())
        except ValueError:
            return None
        if bw not in VALID_VARA_BWS:
            return None
    else:
        bw = default_bw if default_bw in VALID_VARA_BWS else 500
    return (src, bw)


def cq_base_call(call: str) -> str:
    """Base callsign for comparing a CQFRAME source with a station (Rust ``cq_base_call``).

    Drops a ``-SSID``/``-B``/``-N`` suffix and any ``/`` prefix or suffix (``VE3/W1AW/P`` -> ``W1AW``),
    keeping the longest part that has a letter and a digit."""
    head = call.strip().split("-")[0]
    parts = [p for p in head.split("/") if any(c.isalpha() for c in p) and any(c.isdigit() for c in p)]
    return (max(parts, key=len) if parts else head).upper()


def parse_cqframe_payload(payload: bytes) -> tuple[str, int] | None:
    """Parse an over-the-air `StreamID.RAW_CQ` datagram carrying `CQFRAME <Source> <BW>`."""
    try:
        text = payload.decode("utf-8").strip()
    except UnicodeDecodeError:
        return None
    parts = text.split()
    if len(parts) != 3 or parts[0].upper() != "CQFRAME":
        return None
    return parse_cqframe_args(parts, 500)

#: Inbound scan-hold PENDING/CANCELPENDING timing constants (shared with Rust winlink.rs).
RX_PENDING_ORPHAN_GRACE_SEC = 1.5
RX_PENDING_MAX_HOLD_SEC = 15.0
WATCH_POLL_INTERVAL_SEC = 0.025


class WinlinkTncShim:
    """Dual-port TCP TNC bridge (Control + Raw B2F Data) riding on OpenHFLinkEngine Stream #5 (WINLINK)."""

    STREAM_ID = int(StreamID.WINLINK)

    def __init__(
        self,
        engine: OpenHFLinkEngine,
        host: str = "127.0.0.1",
        ctrl_port: int = 8300,
        data_port: int = 8301,
        vara_version: str = "",
    ) -> None:
        self.engine = engine
        if "winlink" not in self.engine.capabilities:
            self.engine.capabilities.append("winlink")
        self.host = host
        self.ctrl_port = int(ctrl_port)
        self.data_port = int(data_port)
        self.bw_mode: int = 500 if engine.narrow_only else 2750
        self._vara_version_reply: str = format_vara_version_reply(vara_version)
        self.listen_enabled: bool = True
        self.compression_enabled: bool = True
        self.registered_calls: list[str] = [engine.local_addr.format()]
        self._last_buffer_sent: int | None = None
        self._last_busy: bool = False
        self._last_state: str = engine.state
        self._rx_pending: bool = False
        self._tx_pending: bool = False
        self._rx_pending_since: float | None = None
        self._rx_burst_cleared_at: float | None = None
        self._rx_pending_suppressed_until_clear: bool = False
        self._last_snr_sent: float | None = None
        self._last_bps_sent: int | None = None
        self._pending_ping_seqs: set[int] = set()
        self._winlink_session_active: bool = False

        self._ctrl_srv: socket.socket | None = None
        self._data_srv: socket.socket | None = None
        self._ctrl_clients: list[socket.socket] = []
        self._data_clients: list[socket.socket] = []
        self._lock = threading.Lock()
        # Serializes TNC-initiated engine transitions (LISTEN, CONNECT, client teardown) so a departing
        # control thread cannot overwrite a reconnecting client's LISTEN OFF or abort its new CONNECT.
        self._tnc_action_lock = threading.Lock()
        self._running = False

        self._prev_on_stream_data = engine.on_stream_data
        self._prev_on_state_change = engine.on_state_change
        self._prev_on_status_update = engine.on_status_update
        self._prev_on_ptt_change = engine.on_ptt_change
        self._prev_on_dgram_rx_meta = engine.on_dgram_rx_meta
        self._prev_on_dgram_ack = engine.on_dgram_ack
        self._prev_on_rx_burst_done = engine.on_rx_burst_done

        engine.on_stream_data = self._on_stream_data
        engine.on_state_change = self._on_state_change
        engine.on_status_update = self._on_status_update
        engine.on_ptt_change = self._on_ptt_change
        engine.on_dgram_rx_meta = self._on_dgram_rx_meta
        engine.on_dgram_ack = self._on_dgram_ack
        engine.on_rx_burst_done = self._on_rx_burst_done

    @property
    def bound_ctrl_port(self) -> int:
        return int(self._ctrl_srv.getsockname()[1]) if self._ctrl_srv else self.ctrl_port

    @property
    def bound_data_port(self) -> int:
        return int(self._data_srv.getsockname()[1]) if self._data_srv else self.data_port

    def start(self) -> None:
        if self._running:
            return
        self._ctrl_srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._ctrl_srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._ctrl_srv.bind((self.host, self.ctrl_port))
        self._ctrl_srv.listen(4)
        self._ctrl_srv.settimeout(0.25)

        self._data_srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._data_srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._data_srv.bind((self.host, self.data_port))
        self._data_srv.listen(4)
        self._data_srv.settimeout(0.25)

        self._running = True
        threading.Thread(target=self._accept_ctrl, name="ohf-tnc-ctrl", daemon=True).start()
        threading.Thread(target=self._accept_data, name="ohf-tnc-data", daemon=True).start()
        threading.Thread(target=self._busy_watch_loop, name="ohf-tnc-busy", daemon=True).start()
        threading.Thread(target=self._keepalive_loop, name="ohf-tnc-keepalive", daemon=True).start()

    def stop(self) -> None:
        self._running = False
        for srv in (self._ctrl_srv, self._data_srv):
            if srv is not None:
                try:
                    srv.close()
                except OSError:
                    pass
        with self._lock:
            for c in self._ctrl_clients + self._data_clients:
                try:
                    c.close()
                except OSError:
                    pass
            self._ctrl_clients.clear()
            self._data_clients.clear()

    def _send_ctrl_line(self, line: str) -> None:
        raw = (line + "\r").encode("ascii", errors="replace")
        dead: list[socket.socket] = []
        with self._lock:
            for c in self._ctrl_clients:
                try:
                    c.sendall(raw)
                except OSError:
                    dead.append(c)
            for c in dead:
                if c in self._ctrl_clients:
                    self._ctrl_clients.remove(c)

    def _emit_buffer(self, force: bool = False) -> None:
        unacked = self.engine.stream_tx_unacked_bytes(self.STREAM_ID)
        if force or unacked != self._last_buffer_sent:
            self._last_buffer_sent = unacked
            self._send_ctrl_line(f"BUFFER {unacked}")

    def _poll_rx_pending_locked(self, burst_active: bool, tx_active: bool, now: float) -> str | None:
        """Advance inbound scan-hold PENDING/CANCELPENDING state (mirrors Rust winlink.rs)."""
        if not burst_active:
            self._rx_pending_suppressed_until_clear = False
        if not self._rx_pending:
            if (
                burst_active
                and not tx_active
                and not self._rx_pending_suppressed_until_clear
                and self.listen_enabled
                and self._last_state == "IDLE"
            ):
                self._rx_pending = True
                self._rx_pending_since = now
                self._rx_burst_cleared_at = None
                return "PENDING"
            return None
        if self._last_state != "IDLE":
            self._rx_pending = False
            self._rx_pending_since = None
            self._rx_burst_cleared_at = None
            return None
        if not self.listen_enabled:
            self._rx_pending = False
            self._rx_pending_since = None
            self._rx_burst_cleared_at = None
            return "CANCELPENDING"
        if burst_active:
            self._rx_burst_cleared_at = None
            if self._rx_pending_since is not None and (now - self._rx_pending_since) >= RX_PENDING_MAX_HOLD_SEC:
                self._rx_pending = False
                self._rx_pending_since = None
                self._rx_pending_suppressed_until_clear = True
                return "CANCELPENDING"
            return None
        if self._rx_burst_cleared_at is None:
            self._rx_burst_cleared_at = now
        if (now - self._rx_burst_cleared_at) >= RX_PENDING_ORPHAN_GRACE_SEC:
            self._rx_pending = False
            self._rx_pending_since = None
            self._rx_burst_cleared_at = None
            return "CANCELPENDING"
        return None

    def _busy_watch_loop(self) -> None:
        while self._running:
            time.sleep(WATCH_POLL_INTERVAL_SEC)
            if not self._running:
                break
            now = time.monotonic()
            busy = bool(self.engine.is_tx_held())
            burst = bool(self.engine.is_burst_active())
            tx_on = bool(self.engine.is_tx_active())
            lines: list[str] = []
            with self._lock:
                if busy != self._last_busy:
                    self._last_busy = busy
                    lines.append("BUSY ON" if busy else "BUSY OFF")
                pending_line = self._poll_rx_pending_locked(burst, tx_on, now)
                if pending_line is not None:
                    lines.append(pending_line)
            for line in lines:
                self._send_ctrl_line(line)

    def _keepalive_loop(self) -> None:
        """Emit VARA-style IAMALIVE keepalive every 60 s for Winlink Express / BPQ32 / VarAC."""
        last_sent = time.monotonic()
        while self._running:
            time.sleep(0.5)
            if not self._running:
                break
            now = time.monotonic()
            if (now - last_sent) >= 60.0:
                last_sent = now
                self._send_ctrl_line("IAMALIVE")

    def _on_dgram_ack(self, ack: dict) -> None:
        seq = int(ack.get("ack_seq", -1))
        if seq in self._pending_ping_seqs:
            self._pending_ping_seqs.discard(seq)
            snr = ack.get("snr_db")
            if snr is not None:
                self._send_ctrl_line(f"PONG {float(snr):.1f}")
            else:
                self._send_ctrl_line("PONG 0.0")
        if self._prev_on_dgram_ack is not None:
            self._prev_on_dgram_ack(ack)

    def _on_dgram_rx_meta(self, meta: dict) -> None:
        if int(meta.get("stream_id", -1)) == int(StreamID.RAW_CQ):
            payload = meta.get("payload", b"")
            if isinstance(payload, (bytes, bytearray)):
                parsed = parse_cqframe_payload(bytes(payload))
                if parsed is not None:
                    cq_src, cq_bw = parsed
                    src_hdr = str(meta.get("src", "")).upper()
                    local = self.engine.local_addr.format().upper()
                    # The CQ must name the station that sent it (never a callsign that is not on the air).
                    if src_hdr != local and cq_base_call(cq_src) == cq_base_call(src_hdr):
                        snr_r = round(float(meta.get("snr_db", 0.0)), 1)
                        emit = False
                        with self._lock:
                            if self.listen_enabled and self._last_state == "IDLE":
                                self._last_snr_sent = snr_r
                                emit = True
                        if emit:
                            self._send_ctrl_line(f"SN {snr_r:.1f}")
                            self._send_ctrl_line(f"CQFRAME {cq_src} {cq_bw}")
        if self._prev_on_dgram_rx_meta is not None:
            self._prev_on_dgram_rx_meta(meta)

    def _on_ptt_change(self, on: bool) -> None:
        self._send_ctrl_line("PTT ON" if on else "PTT OFF")
        if self._prev_on_ptt_change is not None:
            self._prev_on_ptt_change(on)

    def _on_rx_burst_done(self) -> None:
        burst_now = bool(self.engine.is_burst_active())
        cancel = False
        with self._lock:
            if self._rx_pending and self._last_state == "IDLE" and not burst_now:
                self._rx_pending = False
                self._rx_pending_since = None
                self._rx_burst_cleared_at = None
                cancel = True
        if cancel:
            self._send_ctrl_line("CANCELPENDING")
        if self._prev_on_rx_burst_done is not None:
            self._prev_on_rx_burst_done()

    def _on_state_change(self, state: str, peer: str | None) -> None:
        lines: list[str] = []
        emit_buf = False
        with self._lock:
            self._last_state = state
            if state == "CONNECTING":
                was_rx_pending = self._rx_pending
                self._rx_pending = False
                self._tx_pending = True
                self._rx_pending_since = None
                self._rx_burst_cleared_at = None
                if not was_rx_pending:
                    lines.append("PENDING")
            elif state == "CONNECTED" and peer:
                self._rx_pending = False
                self._tx_pending = False
                self._rx_pending_since = None
                self._rx_burst_cleared_at = None
                local = (
                    self.engine.active_called_addr.format()
                    if self.engine.active_called_addr is not None
                    else self.engine.local_addr.format()
                )
                # VARA/Pat convention: CONNECTED <caller> <callee> <bw>
                if self.engine.connect_originator == "remote":
                    # An inbound call is the TNC client's only if it is listening for one.
                    if self._ctrl_clients and self.listen_enabled:
                        self._winlink_session_active = True
                    caller, callee = peer, local
                else:
                    caller, callee = local, peer
                self._last_buffer_sent = None
                lines.append(f"CONNECTED {caller} {callee} {self.bw_mode}")
                emit_buf = True
            elif state == "IDLE":
                self._winlink_session_active = False
                self._last_buffer_sent = None
                was_rx_pending = self._rx_pending
                was_tx_pending = self._tx_pending
                self._rx_pending = False
                self._tx_pending = False
                self._rx_pending_since = None
                self._rx_burst_cleared_at = None
                if was_tx_pending or was_rx_pending:
                    lines.append("CANCELPENDING")
                lines.append("DISCONNECTED")
        for line in lines:
            self._send_ctrl_line(line)
        if emit_buf:
            self._emit_buffer(force=True)
        if self._prev_on_state_change is not None:
            self._prev_on_state_change(state, peer)

    def _on_status_update(self, status: dict) -> None:
        if status.get("state") == "CONNECTED":
            self._emit_buffer(force=False)
        snr = status.get("rx_snr_db")
        if snr is not None:
            snr_f = round(float(snr), 1)
            if snr_f != self._last_snr_sent:
                self._last_snr_sent = snr_f
                self._send_ctrl_line(f"SN {snr_f:.1f}")
        bps = status.get("tx_bps")
        if status.get("state") == "CONNECTED" and bps is not None:
            bps_i = int(bps)
            if bps_i != self._last_bps_sent:
                self._last_bps_sent = bps_i
                self._send_ctrl_line(f"BITRATE {bps_i}")
        if self._prev_on_status_update is not None:
            self._prev_on_status_update(status)

    def _on_stream_data(self, stream_id: int, offset: int, data: bytes, fin: bool) -> None:
        if stream_id == self.STREAM_ID and data:
            dead: list[socket.socket] = []
            with self._lock:
                for c in self._data_clients:
                    try:
                        c.sendall(data)
                    except OSError:
                        dead.append(c)
                for c in dead:
                    if c in self._data_clients:
                        self._data_clients.remove(c)
        if self._prev_on_stream_data is not None:
            self._prev_on_stream_data(stream_id, offset, data, fin)

    def _accept_ctrl(self) -> None:
        assert self._ctrl_srv is not None
        while self._running:
            try:
                conn, _ = self._ctrl_srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            conn.settimeout(0.5)
            with self._lock:
                self._ctrl_clients.append(conn)
            threading.Thread(target=self._handle_ctrl_client, args=(conn,), daemon=True).start()

    def _accept_data(self) -> None:
        assert self._data_srv is not None
        while self._running:
            try:
                conn, _ = self._data_srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            conn.settimeout(0.5)
            with self._lock:
                self._data_clients.append(conn)
            threading.Thread(target=self._handle_data_client, args=(conn,), daemon=True).start()

    def _handle_ctrl_client(self, conn: socket.socket) -> None:
        buf = bytearray()
        try:
            while self._running:
                try:
                    chunk = conn.recv(1024)
                except socket.timeout:
                    continue
                if not chunk:
                    break
                buf.extend(chunk)
                while b"\r" in buf or b"\n" in buf:
                    cr = buf.find(b"\r")
                    lf = buf.find(b"\n")
                    idx = min(x for x in (cr, lf) if x >= 0)
                    line = bytes(buf[:idx]).decode("ascii", errors="ignore").strip()
                    del buf[: idx + 1]
                    if not line:
                        continue
                    resp, post_action = self._exec_tnc_command(line)
                    if resp:
                        conn.sendall((resp + "\r").encode("ascii"))
                    if post_action is not None:
                        post_action()
                if len(buf) > MAX_TNC_CTRL_LINE_BYTES:
                    # VARA control commands are short: refuse an unterminated flood and hang up.
                    conn.sendall(b"WRONG\r")
                    break
        except OSError:
            pass
        finally:
            try:
                conn.close()
            except OSError:
                pass
            with self._tnc_action_lock:
                should_abort = False
                restore_listen = False
                with self._lock:
                    if conn in self._ctrl_clients:
                        self._ctrl_clients.remove(conn)
                    if not self._ctrl_clients:
                        # The last client leaving ends its session ownership and its LISTEN OFF.
                        should_abort = self._winlink_session_active
                        self._winlink_session_active = False
                        restore_listen = not self.listen_enabled
                        self.listen_enabled = True
                if restore_listen:
                    self.engine.set_accept_inbound_connects(True)
                # A DISCONNECT already under way is allowed to finish (bounded by DISCONNECT_MAX_HOLD_SEC / CW TTL):
                # aborting it would leave the peer repeating DATA and skip the § 97.119 end-of-communication ID.
                if should_abort and self.engine.state in ("CONNECTING", "CONNECTED"):
                    self.engine.abort()

    def _exec_tnc_command(self, line: str) -> tuple[str, object]:
        parts = line.split()
        cmd = parts[0].upper()
        if cmd == "MYCALL":
            if len(parts) < 2:
                return ("WRONG", None)
            updated = self.engine.set_registered_callsigns(parts[1:])
            if not updated:
                return ("WRONG", None)
            self.registered_calls = updated
            return ("OK", None)
        if cmd == "VERSION":
            return (self._vara_version_reply, None)
        if cmd == "REGISTERED":
            return (f"REGISTERED {self.engine.local_addr.format()}", None)
        if cmd == "LISTEN":
            arg = parts[1].upper() if len(parts) >= 2 else "ON"
            en = (arg != "OFF")
            cancel_pending = False
            with self._tnc_action_lock:
                with self._lock:
                    self.listen_enabled = en
                    if not en and self._rx_pending:
                        self._rx_pending = False
                        self._rx_pending_since = None
                        self._rx_burst_cleared_at = None
                        cancel_pending = True
                self.engine.set_accept_inbound_connects(en)
            if arg == "CQ":
                self.engine.set_monitor_dgrams(True)
            post = (lambda: self._send_ctrl_line("CANCELPENDING")) if cancel_pending else None
            return ("OK", post)
        if cmd == "COMPRESSION":
            arg = parts[1].upper() if len(parts) >= 2 else "FILES"
            self.compression_enabled = (arg != "OFF")
            self.engine.open_stream(self.STREAM_ID, name="winlink-b2f", compressible=self.compression_enabled, urgent=False)
            return ("OK", None)
        if cmd == "SN":
            snr = self.engine.last_rx_snr_db
            return (f"SN {snr:.1f}" if snr is not None else "OK", None)
        if cmd == "BITRATE":
            return (f"BITRATE {self.engine.acm.current_gear.net_bps}", None)
        if cmd == "PING":
            dst = parts[2] if len(parts) >= 3 else (parts[1] if len(parts) == 2 else "")
            if not dst:
                return ("WRONG", None)
            seq = self.engine.send_datagram(dst, b"PING", stream_id=int(StreamID.RAW_CQ), ack_req=True)
            self._pending_ping_seqs.add(seq)
            return ("OK", None)
        if cmd == "CWID":
            if len(parts) < 2:
                return ("OK", None)
            arg = parts[1].upper()
            if arg in ("ON", "TRUE", "1"):
                self.engine.set_cw_id_enabled(True)
                return ("OK", None)
            if arg in ("OFF", "FALSE", "0"):
                self.engine.set_cw_id_enabled(False)
                return ("OK", None)
            return ("WRONG", None)
        if cmd == "CQFRAME":
            if self.engine.state in ("CONNECTING", "CONNECTED"):
                return ("WRONG", None)
            parsed = parse_cqframe_args(parts, self.bw_mode)
            if parsed is None:
                return ("WRONG", None)
            cq_src, cq_bw = parsed
            # Only this station's own callsign (as set by MYCALL) may be advertised: the frame goes out
            # under our header, so another call would be a CQ nobody can answer.
            if cq_base_call(cq_src) != cq_base_call(self.engine.local_addr.format()):
                return ("WRONG", None)
            payload = f"CQFRAME {cq_src} {cq_bw}".encode("ascii")
            try:
                self.engine.send_datagram(
                    "CQ",
                    payload,
                    stream_id=int(StreamID.RAW_CQ),
                    ack_req=False,
                )
            except (ValueError, RuntimeError):
                return ("WRONG", None)
            return ("OK", None)
        if cmd in ("CHAT", "PUBLIC", "WINLINK", "P2P", "TUNE"):
            return ("OK", None)
        if cmd == "BW500":
            self.bw_mode = 500
            # Uses full 500 Hz Narrowband ladder G0, N1..N3 (100..900 bps, <500 Hz OBW)!
            self.engine.set_narrow_only(True)
            return ("OK", None)
        if cmd in ("BW2300", "BW2750"):
            if not self.engine.set_narrow_only(False):
                self.bw_mode = 500
                return ("WRONG", None)
            self.bw_mode = 2300 if cmd == "BW2300" else 2750
            return ("OK", None)
        if cmd == "CONNECT":
            # Accepts either `CONNECT <SRC> <DST>` (VARA/Pat style) or `CONNECT <DST>`
            dst = parts[2] if len(parts) >= 3 else (parts[1] if len(parts) == 2 else "")
            if not dst:
                return ("WRONG", None)
            from .callsign import CallsignAddress
            try:
                CallsignAddress.parse(dst)
            except ValueError:
                return ("WRONG", None)
            if self.engine.state in ("CONNECTING", "CONNECTED"):
                # Issue #62: a session (e.g. the GUI operator's) is already up; never take it over.
                return ("WRONG", None)
            self.engine.open_stream(self.STREAM_ID, name="winlink-b2f", compressible=self.compression_enabled, urgent=False)

            def _do_connect() -> None:
                with self._tnc_action_lock:
                    try:
                        self.engine.connect(dst)
                    except (ValueError, LinkBusyError):
                        return  # lost a race with another session: ownership stays as it was
                    with self._lock:
                        self._winlink_session_active = True

            return ("OK", _do_connect)
        if cmd == "DISCONNECT":
            return ("OK", self.engine.disconnect)
        if cmd == "ABORT":
            return ("OK", self.engine.abort)
        if cmd == "ID":
            return ("OK", self.engine.send_station_id)
        if cmd == "STATUS":
            st = self.engine.get_status()
            unacked = self.engine.stream_tx_unacked_bytes(self.STREAM_ID)
            return (f"STATUS {st['state']} GEAR={st['tx_gear']} BPS={st['tx_bps']} SNR={st['rx_snr_db']} BUFFER={unacked}", None)
        return ("WRONG", None)

    def _handle_data_client(self, conn: socket.socket) -> None:
        self.engine.open_stream(self.STREAM_ID, name="winlink-b2f", compressible=self.compression_enabled, urgent=False)
        try:
            while self._running:
                try:
                    data = conn.recv(4096)
                except socket.timeout:
                    continue
                if not data:
                    break
                self.engine.send_stream_data(self.STREAM_ID, data, compressible=self.compression_enabled)
                self._emit_buffer(force=True)
        except OSError:
            pass
        finally:
            with self._lock:
                if conn in self._data_clients:
                    self._data_clients.remove(conn)
            try:
                conn.close()
            except OSError:
                pass
