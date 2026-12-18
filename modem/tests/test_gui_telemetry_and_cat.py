"""Regression tests for Override BUSY sync, live CAT frequency updates, and paced TX level telemetry."""

from __future__ import annotations

import contextlib
import io
import json
import queue
import socket
import struct
import sys
import time
import types
from pathlib import Path

import numpy as np

REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (REPO_ROOT / "sim", REPO_ROOT / "bench", REPO_ROOT / "modem"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_l2.api_server import L2ApiClient, L2ApiServer
from open_hf_l2.cli import _parse_audio_dev, build_daemon_parser, cli_daemon
from open_hf_l2.kiss_tnc import (
    FEND,
    FESC,
    KISS_CMD_RETURN,
    MAX_KISS_FRAME_BYTES,
    KissTncServer,
    kiss_decode_stream,
    kiss_encode,
)
from open_hf_l2.link_engine import OpenHFLinkEngine
from open_hf_l2.rig_io import KenwoodCatPtt, SimHFChannelHub, SimRigBackend, parse_kenwood_fa_response
from open_hf_l2.winlink_shim import WinlinkTncShim
from open_hf_l2.telemetry_stream import (
    FLAG_PTT,
    MSG_AUDIO_METER,
    MSG_FFT_ROW,
    OHFT_MAGIC,
    OHFT_VERSION,
    OhftTelemetryServer,
)


def _recv_exact(sock: socket.socket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError("socket closed")
        buf.extend(chunk)
    return bytes(buf)


def _next_event(cli: L2ApiClient, timeout: float = 0.25) -> dict | None:
    try:
        return cli.events.get(timeout=timeout)
    except queue.Empty:
        return None


def test_override_busy_broadcasts_link_status() -> None:
    hub = SimHFChannelHub()
    rig = hub.register("NT7S")
    eng = OpenHFLinkEngine("NT7S", rig)
    srv = L2ApiServer(eng, host="127.0.0.1", port=0)
    srv.start()
    try:
        cli = L2ApiClient("127.0.0.1", srv.bound_port)
        try:
            # Drain initial LINK_STATUS snapshot
            ev0 = _next_event(cli, timeout=1.0)
            assert ev0 is not None and ev0["event"] == "LINK_STATUS"
            assert ev0["ignore_busy"] is False

            resp = cli.set_ignore_busy(True)
            assert resp["ok"] is True
            assert resp["ignore_busy"] is True

            # Daemon must broadcast updated LINK_STATUS immediately
            saw_true = False
            deadline = time.monotonic() + 2.0
            while time.monotonic() < deadline:
                ev = _next_event(cli, timeout=0.2)
                if ev and ev.get("event") == "LINK_STATUS" and ev.get("ignore_busy") is True:
                    saw_true = True
                    break
            assert saw_true, "Expected LINK_STATUS broadcast with ignore_busy=True"

            resp2 = cli.set_ignore_busy(False)
            assert resp2["ok"] is True
            assert resp2["ignore_busy"] is False

            saw_false = False
            deadline = time.monotonic() + 2.0
            while time.monotonic() < deadline:
                ev = _next_event(cli, timeout=0.2)
                if ev and ev.get("event") == "LINK_STATUS" and ev.get("ignore_busy") is False:
                    saw_false = True
                    break
            assert saw_false, "Expected LINK_STATUS broadcast with ignore_busy=False"
        finally:
            cli.close()
    finally:
        srv.stop()


def test_cat_frequency_change_pushes_link_status_while_idle() -> None:
    hub = SimHFChannelHub()
    rig = hub.register("NT7S")
    rig.simulated_cat_freq_hz = 14_115_000.0
    eng = OpenHFLinkEngine("NT7S", rig)
    srv = L2ApiServer(eng, host="127.0.0.1", port=0)
    srv.start()
    try:
        cli = L2ApiClient("127.0.0.1", srv.bound_port)
        try:
            ev0 = _next_event(cli, timeout=1.0)
            assert ev0 is not None and ev0["event"] == "LINK_STATUS"
            assert ev0["dial_freq_hz"] == 14_115_000.0

            # Tune radio VFO to 40m while modem is completely idle (no RX/TX frames)
            rig.simulated_cat_freq_hz = 7_088_000.0

            saw_40m = False
            deadline = time.monotonic() + 3.0
            while time.monotonic() < deadline:
                ev = _next_event(cli, timeout=0.25)
                if ev and ev.get("event") == "LINK_STATUS" and ev.get("dial_freq_hz") == 7_088_000.0:
                    saw_40m = True
                    break
            assert saw_40m, "Expected periodic LINK_STATUS update with new 40m CAT dial_freq_hz"
        finally:
            cli.close()
    finally:
        srv.stop()


def test_tx_audio_telemetry_is_paced_and_reports_rms_and_peak() -> None:
    tel = OhftTelemetryServer(host="127.0.0.1", port=0, fps=30)
    tel.start()
    try:
        sock = socket.create_connection(("127.0.0.1", tel.bound_port), timeout=2.0)
        sock.settimeout(1.5)
        try:
            # Give accept thread a moment to register subscriber
            time.sleep(0.05)

            # Push a 0.35 s 1500 Hz tone at amplitude 0.5 (~ -9 dBFS RMS, -6 dBFS peak)
            t = np.arange(int(0.35 * 48_000), dtype=np.float32) / 48_000.0
            tone = (0.5 * np.sin(2.0 * np.pi * 1500.0 * t)).astype(np.float32)
            t_push = time.monotonic()
            tel.push_audio(tone, is_tx=True)

            tx_fft_times: list[float] = []
            tx_rms_vals: list[float] = []
            tx_peak_vals: list[float] = []

            deadline = time.monotonic() + 1.0
            while time.monotonic() < deadline:
                try:
                    hdr = _recv_exact(sock, 16)
                except socket.timeout:
                    break
                magic, ver, mtype, _flags, _seq, plen = struct.unpack("<4sBBHII", hdr)
                assert magic == OHFT_MAGIC and ver == OHFT_VERSION
                payload = _recv_exact(sock, plen)
                now = time.monotonic() - t_push
                if mtype == MSG_FFT_ROW:
                    _ts, _fs, _nfft, _b0, _nb, st_flags, _pad, _rx_r, _rx_p, tx_r = struct.unpack_from(
                        "<QIHHHBBfff", payload, 0
                    )
                    if (st_flags & FLAG_PTT) and tx_r > -30.0:
                        tx_fft_times.append(now)
                        tx_rms_vals.append(tx_r)
                elif mtype == MSG_AUDIO_METER:
                    _ts, _rx_r, _rx_p, tx_r, tx_p, st_flags = struct.unpack("<QffffB3x", payload)
                    if (st_flags & FLAG_PTT) and tx_r > -30.0:
                        tx_peak_vals.append(tx_p)
                if len(tx_fft_times) >= 8 and len(tx_peak_vals) >= 8:
                    break

            assert len(tx_fft_times) >= 6, f"Expected multiple live TX FFT rows, got {len(tx_fft_times)}"
            assert len(tx_peak_vals) >= 6, f"Expected live TX AUDIO_METER peak frames, got {len(tx_peak_vals)}"
            span = tx_fft_times[-1] - tx_fft_times[0]
            assert span >= 0.12, f"TX telemetry burst was not paced in real time (span={span:.4f}s)"
            assert max(tx_rms_vals) > -12.0 and max(tx_rms_vals) < -5.0
            assert max(tx_peak_vals) > -8.0 and max(tx_peak_vals) < -4.0
        finally:
            sock.close()
    finally:
        tel.stop()


def test_wide_gear_datagram_clamps_carrier_to_1500_hz() -> None:
    hub = SimHFChannelHub()
    rig = hub.register("NT7S")
    eng = OpenHFLinkEngine("NT7S", rig)
    # Wide gear G2 with an off-center narrow slot must clamp to 1500 Hz (#16)
    eng.send_datagram("CQ", b"CQ CQ NT7S", gear_id="G2", carrier_hz=600.0)
    assert len(eng._pending_dgrams_tx) == 1
    assert eng._pending_dgrams_tx[0].carrier_hz == 1500.0

    # Narrow gear N2 preserves its 600 Hz narrow slot
    eng.send_datagram("CQ", b"CQ CQ NT7S", gear_id="N2", carrier_hz=600.0)
    assert len(eng._pending_dgrams_tx) == 2
    assert eng._pending_dgrams_tx[1].carrier_hz == 600.0


def test_kenwood_cat_fa_parser_and_cli_flags() -> None:
    assert parse_kenwood_fa_response("FA00014115000;") == 14_115_000.0
    assert parse_kenwood_fa_response("IF00014115000;FA00007088000;") == 7_088_000.0
    assert parse_kenwood_fa_response("FA00000000000;") is None
    assert parse_kenwood_fa_response("?;") is None

    args = build_daemon_parser().parse_args(
        [
            "--ptt",
            "kenwood",
            "--kenwood-port",
            "COM5",
            "--kenwood-baud",
            "38400",
            "--kenwood-ptt-mode",
            "rts",
            "--kenwood-ptt-port",
            "COM6",
        ]
    )
    assert args.ptt == "kenwood"
    assert args.kenwood_port == "COM5"
    assert args.kenwood_baud == 38400
    assert args.kenwood_ptt_mode == "rts"
    assert args.kenwood_ptt_port == "COM6"

    args2 = build_daemon_parser().parse_args(["--list-audio-json", "--list-serial-json", "--kiss-port", "8100"])
    assert args2.list_audio_json is True
    assert args2.list_serial_json is True
    assert args2.kiss_port == 8100


def test_tnc_mycall_alias_pending_and_ping_pong() -> None:
    hub = SimHFChannelHub()
    rig_a = hub.register("NT7S")
    rig_b = hub.register("N0CALL")
    eng_a = OpenHFLinkEngine("NT7S", rig_a, initial_gear="G2", ack_timeout_sec=1.0)
    eng_b = OpenHFLinkEngine("N0CALL", rig_b, initial_gear="G2", ack_timeout_sec=1.0)
    tnc_a = WinlinkTncShim(eng_a, host="127.0.0.1", ctrl_port=0, data_port=0)
    tnc_b = WinlinkTncShim(eng_b, host="127.0.0.1", ctrl_port=0, data_port=0)
    tnc_a.start()
    tnc_b.start()
    eng_a.start()
    eng_b.start()
    try:
        sock_a = socket.create_connection(("127.0.0.1", tnc_a.bound_ctrl_port), timeout=2.0)
        sock_b = socket.create_connection(("127.0.0.1", tnc_b.bound_ctrl_port), timeout=2.0)
        sock_a.settimeout(2.0)
        sock_b.settimeout(2.0)
        try:
            def _cmd(s: socket.socket, line: str) -> str:
                s.sendall((line + "\r").encode("ascii"))
                buf = bytearray()
                deadline = time.monotonic() + 2.0
                while time.monotonic() < deadline:
                    ch = s.recv(512)
                    if not ch:
                        break
                    buf.extend(ch)
                    if b"\r" in buf:
                        break
                return buf.decode("ascii", errors="ignore")

            # Station B dynamically sets primary + alias callsign via MYCALL (#22)
            assert "OK" in _cmd(sock_b, "MYCALL K5CG K5CG-10")
            assert eng_b.local_addr.format() == "K5CG"
            assert "REGISTERED K5CG" in _cmd(sock_b, "REGISTERED")
            assert "BITRATE " in _cmd(sock_a, "BITRATE")

            # Station A sends PING to K5CG-10 alias -> receives PONG over RF
            assert "OK" in _cmd(sock_a, "PING NT7S K5CG-10")
            pong_buf = ""
            deadline = time.monotonic() + 5.0
            sock_a.settimeout(0.25)
            while time.monotonic() < deadline and "PONG " not in pong_buf:
                try:
                    pong_buf += sock_a.recv(512).decode("ascii", errors="ignore")
                except socket.timeout:
                    continue
            assert "PONG " in pong_buf, f"Expected PONG reply, got {pong_buf!r}"

            # Station A connects to Station B's alias K5CG-10 -> PENDING then CONNECTED NT7S K5CG-10
            sock_a.sendall(b"CONNECT NT7S K5CG-10\r")
            ev_a = ""
            ev_b = ""
            sock_b.settimeout(0.25)
            deadline = time.monotonic() + 6.0
            while time.monotonic() < deadline and ("CONNECTED NT7S K5CG-10" not in ev_a or "CONNECTED NT7S K5CG-10" not in ev_b):
                try:
                    ev_a += sock_a.recv(512).decode("ascii", errors="ignore")
                except socket.timeout:
                    pass
                try:
                    ev_b += sock_b.recv(512).decode("ascii", errors="ignore")
                except socket.timeout:
                    pass
            assert "PENDING" in ev_a, f"Expected PENDING on caller, got {ev_a!r}"
            assert "CONNECTED NT7S K5CG-10" in ev_a, f"Caller did not see CONNECTED to alias: {ev_a!r}"
            assert "CONNECTED NT7S K5CG-10" in ev_b, f"Callee did not see CONNECTED to alias: {ev_b!r}"
        finally:
            sock_a.close()
            sock_b.close()
    finally:
        eng_a.stop()
        eng_b.stop()
        tnc_a.stop()
        tnc_b.stop()


def test_kiss_framing_and_over_the_air_roundtrip() -> None:
    # Pure framing + escaping edge cases (embedded FEND 0xC0 and FESC 0xDB, split chunks)
    raw = bytes([0x82, 0xA0, FEND, 0x01, FESC, 0x02, FEND, FESC])
    enc = kiss_encode(raw)
    buf = bytearray(enc[:5])
    assert kiss_decode_stream(buf) == []
    buf.extend(enc[5:])
    decoded = kiss_decode_stream(buf)
    assert len(decoded) == 1
    assert decoded[0] == (0, 0, raw)

    # Full 2-station KISS-over-TCP -> RF DGRAM (StreamID.KISS) -> KISS-over-TCP roundtrip (#23)
    hub = SimHFChannelHub()
    rig_a = hub.register("NT7S")
    rig_b = hub.register("K5CG")
    eng_a = OpenHFLinkEngine("NT7S", rig_a, initial_gear="G2", monitor_dgrams=True)
    eng_b = OpenHFLinkEngine("K5CG", rig_b, initial_gear="G2", monitor_dgrams=True)
    kiss_a = KissTncServer(eng_a, host="127.0.0.1", port=0)
    kiss_b = KissTncServer(eng_b, host="127.0.0.1", port=0)
    kiss_a.start()
    kiss_b.start()
    eng_a.start()
    eng_b.start()
    try:
        sock_a = socket.create_connection(("127.0.0.1", kiss_a.bound_port), timeout=2.0)
        sock_b = socket.create_connection(("127.0.0.1", kiss_b.bound_port), timeout=2.0)
        sock_b.settimeout(0.25)
        try:
            time.sleep(0.05)
            ax25_payload = b"\x82\xa0\xa4\xa6@@`\x9c\xa8n\xa6@@\x61\x03\xf0!4507.00N/12312.00W-open-hf-2800 KISS" + bytes([FEND, FESC])
            sock_a.sendall(kiss_encode(ax25_payload))

            rx_buf = bytearray()
            got = []
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline and not got:
                try:
                    chunk = sock_b.recv(4096)
                    if chunk:
                        rx_buf.extend(chunk)
                        got.extend(kiss_decode_stream(rx_buf))
                except socket.timeout:
                    continue
            assert len(got) == 1, f"Expected 1 KISS frame on receiver, got {got!r}"
            assert got[0][2] == ax25_payload
        finally:
            sock_a.close()
            sock_b.close()
    finally:
        eng_a.stop()
        eng_b.stop()
        kiss_a.stop()
        kiss_b.stop()


def test_kenwood_cat_mock_serial_and_split_ptt() -> None:
    """Mock pyserial verification for Kenwood/Flex CAT TX;/RX;/FA; and split COM RTS/DTR PTT (#17)."""
    opened: list[object] = []

    class _FakeSerial:
        def __init__(self) -> None:
            self.port = ""
            self.baudrate = 0
            self.timeout = 0.0
            self.rts = True
            self.dtr = True
            self.is_open = False
            self.writes: list[bytes] = []
            self.rx_buf = bytearray()
            self.closed = False

        def open(self) -> None:
            self.is_open = True
            opened.append(self)

        def reset_input_buffer(self) -> None:
            self.rx_buf.clear()

        def write(self, data: bytes) -> int:
            self.writes.append(bytes(data))
            if data == b"FA;":
                self.rx_buf.extend(b"FA00014074000;")
            return len(data)

        def flush(self) -> None:
            pass

        def read(self, n: int = 1) -> bytes:
            out = bytes(self.rx_buf[:n])
            del self.rx_buf[:n]
            return out

        def close(self) -> None:
            self.closed = True
            self.is_open = False

    fake_mod = types.ModuleType("serial")
    fake_mod.Serial = _FakeSerial  # type: ignore[attr-defined]
    prev_serial = sys.modules.get("serial")
    sys.modules["serial"] = fake_mod
    try:
        # 1. Single-port CAT TX;/RX; + FA; query
        cat = KenwoodCatPtt(port="COM10", baud=38400, ptt_mode="cat")
        ser_cat = opened[-1]
        assert ser_cat.rts is False and ser_cat.dtr is False  # type: ignore[attr-defined]
        assert cat.set_ptt(True) is True
        assert b"TX;" in ser_cat.writes  # type: ignore[attr-defined]
        assert cat.get_dial_freq_hz() == 14_074_000.0
        assert cat.set_ptt(False) is True
        assert b"RX;" in ser_cat.writes  # type: ignore[attr-defined]
        cat.close()
        assert ser_cat.closed is True  # type: ignore[attr-defined]

        # 2. Split-port Flex SmartSDR mode: CAT on COM10, RTS PTT on COM11
        opened.clear()
        split = KenwoodCatPtt(port="COM10", baud=38400, ptt_mode="rts", ptt_port="COM11")
        assert len(opened) == 2
        cat_ser, ptt_ser = opened[0], opened[1]
        assert cat_ser.port == "COM10" and ptt_ser.port == "COM11"  # type: ignore[attr-defined]
        assert cat_ser.rts is False and ptt_ser.rts is False  # type: ignore[attr-defined]
        assert split.set_ptt(True) is True
        assert ptt_ser.rts is True and cat_ser.rts is False  # type: ignore[attr-defined]
        assert split.get_dial_freq_hz() == 14_074_000.0
        assert split.set_ptt(False) is True
        assert ptt_ser.rts is False  # type: ignore[attr-defined]
        split.close()
        assert cat_ser.closed is True and ptt_ser.closed is True  # type: ignore[attr-defined]
    finally:
        if prev_serial is None:
            sys.modules.pop("serial", None)
        else:
            sys.modules["serial"] = prev_serial


def test_audio_dev_parser_and_isolated_probe_cli() -> None:
    """Verify _parse_audio_dev index/name handling and --list-serial-json isolated probe (#18, #21)."""
    assert _parse_audio_dev("") is None
    assert _parse_audio_dev(None) is None
    assert _parse_audio_dev("7") == 7
    assert _parse_audio_dev("DAX Audio RX 1 (FlexRadio Systems DAX Audio)") == "DAX Audio RX 1 (FlexRadio Systems DAX Audio)"

    # --list-serial-json must succeed and emit valid JSON without touching PortAudio / sounddevice
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        rc = cli_daemon(["--list-serial-json"])
    assert rc == 0
    payload = json.loads(buf.getvalue().strip())
    assert payload["inputs"] == []
    assert payload["outputs"] == []
    assert isinstance(payload["ports"], list)


def test_tnc_alias_data_transfer_and_abort_cancelpending() -> None:
    """Verify bidirectional :8301 data + BUFFER drain over a MYCALL alias and ABORT -> CANCELPENDING (#22)."""
    hub = SimHFChannelHub()
    rig_a = hub.register("NT7S")
    rig_b = hub.register("N0CALL")
    eng_a = OpenHFLinkEngine("NT7S", rig_a, initial_gear="G2", ack_timeout_sec=1.0)
    eng_b = OpenHFLinkEngine("N0CALL", rig_b, initial_gear="G2", ack_timeout_sec=1.0)
    tnc_a = WinlinkTncShim(eng_a, host="127.0.0.1", ctrl_port=0, data_port=0)
    tnc_b = WinlinkTncShim(eng_b, host="127.0.0.1", ctrl_port=0, data_port=0)
    tnc_a.start()
    tnc_b.start()
    eng_a.start()
    eng_b.start()
    try:
        ctrl_a = socket.create_connection(("127.0.0.1", tnc_a.bound_ctrl_port), timeout=2.0)
        data_a = socket.create_connection(("127.0.0.1", tnc_a.bound_data_port), timeout=2.0)
        ctrl_b = socket.create_connection(("127.0.0.1", tnc_b.bound_ctrl_port), timeout=2.0)
        data_b = socket.create_connection(("127.0.0.1", tnc_b.bound_data_port), timeout=2.0)
        for s in (ctrl_a, data_a, ctrl_b, data_b):
            s.settimeout(0.25)
        try:
            # Invalid MYCALL (broadcast CQ) must be rejected with WRONG
            ctrl_b.sendall(b"MYCALL CQ\r")
            assert b"WRONG" in ctrl_b.recv(256)

            # Set alias on B and verify ABORT mid-connect to unreachable peer emits CANCELPENDING
            ctrl_b.sendall(b"MYCALL K5CG K5CG-10\r")
            assert b"OK" in ctrl_b.recv(256)

            ctrl_a.sendall(b"CONNECT NT7S W9NONE\r")
            abort_ev = ""
            deadline = time.monotonic() + 2.0
            while time.monotonic() < deadline and "PENDING" not in abort_ev:
                try:
                    abort_ev += ctrl_a.recv(512).decode("ascii", errors="ignore")
                except socket.timeout:
                    pass
            assert "PENDING" in abort_ev, f"Expected PENDING before ABORT, got {abort_ev!r}"

            ctrl_a.sendall(b"ABORT\r")
            deadline = time.monotonic() + 2.0
            while time.monotonic() < deadline and ("CANCELPENDING" not in abort_ev or "DISCONNECTED" not in abort_ev):
                try:
                    abort_ev += ctrl_a.recv(512).decode("ascii", errors="ignore")
                except socket.timeout:
                    pass
            assert "CANCELPENDING" in abort_ev, f"Expected CANCELPENDING after ABORT, got {abort_ev!r}"
            assert "DISCONNECTED" in abort_ev, f"Expected DISCONNECTED after ABORT, got {abort_ev!r}"

            # Connect to alias K5CG-10 and pass bidirectional B2F-style payload over :8301
            ctrl_a.sendall(b"CONNECT NT7S K5CG-10\r")
            ev_a = ""
            ev_b = ""
            deadline = time.monotonic() + 6.0
            while time.monotonic() < deadline and (
                "CONNECTED NT7S K5CG-10" not in ev_a or "CONNECTED NT7S K5CG-10" not in ev_b
            ):
                for s_idx, s in enumerate((ctrl_a, ctrl_b)):
                    try:
                        chunk = s.recv(512).decode("ascii", errors="ignore")
                        if s_idx == 0:
                            ev_a += chunk
                        else:
                            ev_b += chunk
                    except socket.timeout:
                        pass
            assert "CONNECTED NT7S K5CG-10" in ev_a and "CONNECTED NT7S K5CG-10" in ev_b

            msg_ab = b"[WL2K-5.0-B2FWIHJM$]\r;PQ: 12345678\rFF\r"
            data_a.sendall(msg_ab)
            rx_b = bytearray()
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline and len(rx_b) < len(msg_ab):
                try:
                    rx_b.extend(data_b.recv(1024))
                except socket.timeout:
                    pass
            assert bytes(rx_b) == msg_ab, f"A->B alias data mismatch: {rx_b!r}"

            msg_ba = b"FQ\r"
            data_b.sendall(msg_ba)
            rx_a = bytearray()
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline and len(rx_a) < len(msg_ba):
                try:
                    rx_a.extend(data_a.recv(1024))
                except socket.timeout:
                    pass
            assert bytes(rx_a) == msg_ba, f"B->A alias data mismatch: {rx_a!r}"
        finally:
            for s in (ctrl_a, data_a, ctrl_b, data_b):
                s.close()
    finally:
        eng_a.stop()
        eng_b.stop()
        tnc_a.stop()
        tnc_b.stop()


def test_kiss_control_frames_and_oversize_guard() -> None:
    """Verify KISS non-data control frames (TXDELAY/PERSIST/SET_HARDWARE/RETURN) never TX RF and oversize frames drop (#23)."""
    # 1. Pure decoder: non-data control commands + RETURN + oversize frame rejection
    buf = bytearray()
    buf.extend(kiss_encode(bytes([30]), port=0, cmd=0x01))  # TXDELAY
    buf.extend(kiss_encode(bytes([63]), port=0, cmd=0x02))  # PERSIST
    buf.extend(kiss_encode(b"OHF", port=0, cmd=0x06))  # SET_HARDWARE
    buf.extend(bytes([FEND, KISS_CMD_RETURN, FEND]))  # RETURN
    buf.extend(kiss_encode(b"A" * (MAX_KISS_FRAME_BYTES + 16), port=0, cmd=0x00))  # oversized -> dropped
    buf.extend(kiss_encode(b"VALID", port=0, cmd=0x00))
    decoded = kiss_decode_stream(buf)
    assert decoded == [
        (0, 0x01, bytes([30])),
        (0, 0x02, bytes([63])),
        (0, 0x06, b"OHF"),
        (0, KISS_CMD_RETURN, b""),
        (0, 0x00, b"VALID"),
    ], f"Unexpected KISS control/oversize decode: {decoded!r}"

    # 2. Live KissTncServer must ignore startup TXDELAY/PERSIST/SET_HARDWARE without keying RF
    hub = SimHFChannelHub()
    rig = hub.register("NT7S")
    eng = OpenHFLinkEngine("NT7S", rig, initial_gear="G2")
    kiss = KissTncServer(eng, host="127.0.0.1", port=0)
    kiss.start()
    eng.start()
    try:
        sock = socket.create_connection(("127.0.0.1", kiss.bound_port), timeout=2.0)
        try:
            sock.sendall(
                kiss_encode(bytes([30]), cmd=0x01)
                + kiss_encode(bytes([63]), cmd=0x02)
                + kiss_encode(bytes([10]), cmd=0x03)
                + kiss_encode(b"SET", cmd=0x06)
                + bytes([FEND, KISS_CMD_RETURN, FEND])
            )
            time.sleep(0.3)
            assert eng.frames_tx == 0, f"KISS control frames must not trigger RF TX, got frames_tx={eng.frames_tx}"
        finally:
            sock.close()
    finally:
        eng.stop()
        kiss.stop()


def test_tnc_inbound_burst_pending_and_cancelpending_for_bpq_scanners() -> None:
    """Verify inbound Open-HF bursts emit PENDING to hold BPQ scanners, then CANCELPENDING or CONNECTED (#57)."""
    from open_hf_l2.rig_io import RxBurstPacket

    hub = SimHFChannelHub()
    rig_a = hub.register("NT7S")
    rig_b = hub.register("W7AW-10")
    eng_a = OpenHFLinkEngine("NT7S", rig_a)
    eng_b = OpenHFLinkEngine("W7AW-10", rig_b)
    eng_a.start()
    eng_b.start()
    tnc_b = WinlinkTncShim(eng_b, host="127.0.0.1", ctrl_port=0, data_port=0)
    tnc_b.start()
    ctrl = socket.create_connection(("127.0.0.1", tnc_b.bound_ctrl_port), timeout=2.0)
    ctrl.settimeout(0.05)

    def _read_lines(timeout_sec: float, pred) -> list[str]:
        out: list[str] = []
        buf = bytearray()
        deadline = time.monotonic() + timeout_sec
        while time.monotonic() < deadline:
            if pred(out):
                break
            try:
                chunk = ctrl.recv(1024)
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
                if line:
                    out.append(line)
        return out

    try:
        # Synchronize with the control accept loop so `_ctrl_clients` has our socket before toggling flags.
        ctrl.sendall(b"VERSION\r")
        ver = _read_lines(2.0, lambda l: any(x.startswith("VERSION ") for x in l))
        assert any(x.startswith("VERSION ") for x in ver), f"Expected VERSION reply, got {ver!r}"

        # 1. Plain channel BUSY (without Open-HF burst) must emit BUSY ON only, never PENDING.
        rig_b.forced_rx_active = True
        ev1 = _read_lines(0.5, lambda l: "BUSY ON" in l)
        assert "BUSY ON" in ev1, f"Expected BUSY ON, got {ev1!r}"
        assert "PENDING" not in ev1, f"Plain BUSY must not emit PENDING: {ev1!r}"
        rig_b.forced_rx_active = False
        _read_lines(0.5, lambda l: "BUSY OFF" in l)

        # 2. Inbound Open-HF burst that fails decode -> PENDING then CANCELPENDING (no DISCONNECTED).
        rig_b.forced_burst_active = True
        ev2 = _read_lines(0.5, lambda l: "PENDING" in l)
        assert "PENDING" in ev2, f"Expected inbound PENDING on burst_active, got {ev2!r}"
        rig_b.forced_burst_active = False
        rig_b._rx_q.put(
            RxBurstPacket(
                samples=np.zeros(1920, dtype=np.complex128),
                is_baseband=True,
                fs_hz=19200.0,
                timestamp=time.monotonic(),
                carrier_hz=1500.0,
                mode_hint="wide",
            )
        )
        ev3 = _read_lines(2.0, lambda l: "CANCELPENDING" in l)
        assert "CANCELPENDING" in ev3, f"Expected CANCELPENDING after corrupt burst, got {ev3!r}"
        assert "DISCONNECTED" not in ev3, f"Failed inbound burst must not emit DISCONNECTED: {ev3!r}"

        # 3. LISTEN OFF while pending emits OK + CANCELPENDING.
        rig_b.forced_burst_active = True
        ev4 = _read_lines(0.5, lambda l: "PENDING" in l)
        assert "PENDING" in ev4, f"Expected PENDING before LISTEN OFF: {ev4!r}"
        ctrl.sendall(b"LISTEN OFF\r")
        ev5 = _read_lines(0.5, lambda l: "CANCELPENDING" in l)
        assert "OK" in ev5 and "CANCELPENDING" in ev5, f"Expected OK + CANCELPENDING on LISTEN OFF: {ev5!r}"
        rig_b.forced_burst_active = False
        ctrl.sendall(b"LISTEN ON\r")
        _read_lines(0.5, lambda l: "OK" in l)

        # 4. Inbound burst followed by real CONNECT for us -> PENDING then CONNECTED (no CANCELPENDING).
        rig_b.forced_burst_active = True
        ev6 = _read_lines(0.5, lambda l: "PENDING" in l)
        assert "PENDING" in ev6, f"Expected PENDING before CONNECT: {ev6!r}"
        rig_b.forced_burst_active = False
        eng_a.connect("W7AW-10")
        ev7 = _read_lines(5.0, lambda l: any(x.startswith("CONNECTED ") for x in l))
        assert "CONNECTED NT7S W7AW-10 2750" in ev7, f"Expected CONNECTED, got {ev7!r}"
        assert "CANCELPENDING" not in ev7, f"Successful inbound CONNECT must not emit CANCELPENDING: {ev7!r}"
    finally:
        ctrl.close()
        tnc_b.stop()
        eng_a.stop()
        eng_b.stop()

def test_python_daemon_accepts_supervisor_pskreporter_flags():
    """PR #66: `build_daemon_args` passes these when PSKReporter is enabled; the Python
    reference daemon must parse them (and ignore spotting) instead of exiting on startup."""
    args = build_daemon_parser().parse_args(
        [
            "--callsign", "K5PO",
            "--pskreporter",
            "--pskreporter-host=report.pskreporter.info",
            "--pskreporter-port=4739",
            "--pskreporter-mode=OHF2800",
            "--pskreporter-antenna=-3 dB loop",
            "--pskreporter-rig=IC-7300",
            "--pskreporter-include-hdr-only",
        ]
    )
    assert args.pskreporter is True
    assert args.pskreporter_port == 4739
    assert args.pskreporter_antenna == "-3 dB loop"
    assert args.pskreporter_include_hdr_only is True
    assert build_daemon_parser().parse_args(["--pskreporter", "--no-pskreporter"]).pskreporter is False
    assert build_daemon_parser().parse_args(["--no-pskreporter", "--pskreporter"]).pskreporter is True
    assert build_daemon_parser().parse_args([]).pskreporter is False


def test_python_daemon_accepts_supervisor_ohfd_flags():
    """ohf-gui's build_daemon_args always emits --ohfd/--ohfd-center-hz or --no-ohfd (Deep-SNR,
    ohf-modemd only). The Python reference daemon must accept them or it exits at startup."""
    from open_hf_l2.cli import build_daemon_parser

    on = build_daemon_parser().parse_args(["--ohfd", "--ohfd-center-hz=2600.0", "--ohfd-save-captures"])
    assert on.ohfd is True
    assert on.ohfd_center_hz == 2600.0
    assert on.ohfd_save_captures is True
    assert build_daemon_parser().parse_args(["--no-ohfd"]).ohfd is False
    assert build_daemon_parser().parse_args([]).ohfd is False

    ig = build_daemon_parser().parse_args([
        "--aprs-igate", "--aprs-host", "127.0.0.1", "--aprs-port", "14581",
        "--sondehub", "--sondehub-url", "http://127.0.0.1:8080/telemetry",
        "--pskreporter-ohfd",
    ])
    assert ig.aprs_igate is True
    assert ig.aprs_host == "127.0.0.1"
    assert ig.aprs_port == 14581
    assert ig.sondehub is True
    assert ig.pskreporter_ohfd is True
    ig_off = build_daemon_parser().parse_args(["--aprs-igate", "--no-aprs-igate", "--sondehub", "--no-sondehub", "--pskreporter-ohfd", "--no-pskreporter-ohfd"])
    assert ig_off.aprs_igate is False
    assert ig_off.sondehub is False
    assert ig_off.pskreporter_ohfd is False


if __name__ == "__main__":
    test_override_busy_broadcasts_link_status()
    print("[PASS] Override BUSY broadcasts LINK_STATUS")
    test_cat_frequency_change_pushes_link_status_while_idle()
    print("[PASS] CAT frequency changes push LINK_STATUS while idle")
    test_tx_audio_telemetry_is_paced_and_reports_rms_and_peak()
    print("[PASS] TX audio telemetry is paced in real time and reports RMS + peak")
    test_wide_gear_datagram_clamps_carrier_to_1500_hz()
    print("[PASS] Wide gears clamp carrier_hz to 1500 Hz while narrow gears keep slots (#16)")
    test_kenwood_cat_fa_parser_and_cli_flags()
    print("[PASS] Kenwood/Flex CAT FA; parser and split-PTT CLI flags (#17)")
    test_kenwood_cat_mock_serial_and_split_ptt()
    print("[PASS] Kenwood/Flex CAT mock serial TX;/RX;/FA; & split COM RTS PTT (#17)")
    test_audio_dev_parser_and_isolated_probe_cli()
    print("[PASS] Audio device parser & isolated --list-serial-json probe (#18, #21)")
    test_python_daemon_accepts_supervisor_pskreporter_flags()
    print("[PASS] Python daemon accepts the supervisor's --pskreporter* flags (PR #66)")
    test_python_daemon_accepts_supervisor_ohfd_flags()
    print("[PASS] Python daemon accepts the supervisor's --ohfd* flags (Deep-SNR)")
    test_tnc_mycall_alias_pending_and_ping_pong()
    print("[PASS] TCP 8300 TNC MYCALL alias, PENDING, CONNECTED, and PING/PONG (#22)")
    test_tnc_alias_data_transfer_and_abort_cancelpending()
    print("[PASS] TCP 8300/8301 alias B2F data transfer & ABORT -> CANCELPENDING (#22)")
    test_tnc_inbound_burst_pending_and_cancelpending_for_bpq_scanners()
    print("[PASS] TCP 8300 inbound burst PENDING -> CANCELPENDING/CONNECTED for BPQ scanners (#57)")
    test_kiss_framing_and_over_the_air_roundtrip()
    print("[PASS] KISS-over-TCP framing & 2-station over-the-air roundtrip (#23)")
    test_kiss_control_frames_and_oversize_guard()
    print("[PASS] KISS control frames ignored for RF TX & oversize frame guard (#23)")
    print("\nALL GUI TELEMETRY & CAT REGRESSION TESTS PASSED!")
