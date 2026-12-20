"""Regression tests for M3 review follow-ups (Python side of the shared Rust/Python behaviour).

Covers:
  1. Strict boolean API fields: a wrong-typed `enabled` is rejected, never read as the default
     (for SET_IGNORE_BUSY the default would turn the busy override on).
  2. Bounded API and Winlink control-port line buffers.
  3. Strict numeric API fields (M4 review): wrong-typed or out-of-range numbers are rejected like Rust
     `parse_opt_u64`/`parse_opt_f64`, and a bad SET_FREQ never clears the manual dial frequency.
"""

from __future__ import annotations

import json
from pathlib import Path
import socket
import sys
import time

_ROOT = Path(__file__).resolve().parents[2]
for _p in (_ROOT / "sim", _ROOT / "bench", _ROOT / "modem"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_l2.api_server import MAX_API_LINE_BYTES, L2ApiServer, _req_bool, _req_float, _req_uint
from open_hf_l2.link_engine import OpenHFLinkEngine
from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub, SimRigBackend
from open_hf_l2.winlink_shim import MAX_TNC_CTRL_LINE_BYTES, WinlinkTncShim


def _wait_until(pred, timeout_sec: float = 15.0, step: float = 0.03) -> bool:
    deadline = time.monotonic() + timeout_sec
    while time.monotonic() < deadline:
        if pred():
            return True
        time.sleep(step)
    return False


def _make_api() -> tuple[L2ApiServer, OpenHFLinkEngine]:
    eng = OpenHFLinkEngine("N0BOOL", SimRigBackend(SimHFChannelHub(), "N0BOOL"), cw_id_enabled=False)
    return L2ApiServer(eng, port=0), eng


def _cmd(api: L2ApiServer, obj: dict) -> dict:
    return api._handle_cmd(json.dumps(obj).encode("utf-8"))


def test_req_bool_is_strict() -> None:
    assert _req_bool({}, "x", True) is True
    assert _req_bool({"x": None}, "x", False) is False
    assert _req_bool({}, "x", None) is None
    assert _req_bool({"x": True}, "x", False) is True
    assert _req_bool({"x": 0}, "x", True) is False
    assert _req_bool({"x": 1}, "x", False) is True
    for bad in ("false", "true", "", 0.0, 2, -1, [], {}):
        try:
            _req_bool({"x": bad}, "x", True)
        except ValueError as exc:
            assert "'x' must be a boolean" in str(exc)
        else:
            raise AssertionError(f"{bad!r} must be rejected")
    print("[PASS] _req_bool accepts only booleans and 0/1")


def test_set_ignore_busy_rejects_non_boolean_enabled() -> None:
    api, eng = _make_api()
    assert eng.ignore_busy is False
    for bad in ("false", "true", 0.0, 2, [], {}):
        r = _cmd(api, {"cmd": "SET_IGNORE_BUSY", "enabled": bad})
        assert r["ok"] is False and "'enabled' must be a boolean" in r["error"], (bad, r)
        assert eng.ignore_busy is False, f"enabled={bad!r} must not change the override"
    r = _cmd(api, {"cmd": "SET_IGNORE_BUSY", "enabled": 1})
    assert r["ok"] is True and r["ignore_busy"] is True, r
    r = _cmd(api, {"cmd": "SET_IGNORE_BUSY", "enabled": 0})
    assert r["ok"] is True and r["ignore_busy"] is False, r
    r = _cmd(api, {"cmd": "SET_IGNORE_BUSY", "enabled": True})
    assert r["ignore_busy"] is True, r
    r = _cmd(api, {"cmd": "SET_IGNORE_BUSY", "enabled": False})
    assert r["ignore_busy"] is False, r
    r = _cmd(api, {"cmd": "SET_TX_HOLD", "enabled": "yes"})
    assert r["ok"] is False, f"SET_TX_HOLD must also reject non-booleans: {r}"
    print("[PASS] SET_IGNORE_BUSY / SET_TX_HOLD reject non-boolean 'enabled'")


def test_req_numeric_helpers_are_strict() -> None:
    assert _req_uint({}, "n", 7) == 7
    assert _req_uint({"n": None}, "n", None) is None
    assert _req_uint({"n": 0}, "n", None) == 0
    assert _req_uint({"n": 123_456}, "n", None) == 123_456
    assert _req_uint({"n": 65535}, "n", None, 0xFFFF) == 65535
    assert _req_uint({"n": 255}, "n", None, 0xFF) == 255
    for bad in (-1, 1.5, 1.0, "5", True, False, [], {}):
        try:
            _req_uint({"n": bad}, "n", 0)
        except ValueError as exc:
            assert "'n'" in str(exc)
        else:
            raise AssertionError(f"_req_uint must reject {bad!r}")
    for value, limit in ((65536, 0xFFFF), (256, 0xFF)):
        try:
            _req_uint({"n": value}, "n", 0, limit)
        except ValueError as exc:
            assert "out of range" in str(exc)
        else:
            raise AssertionError(f"{value} must be out of range for max {limit}")

    assert _req_float({}, "x", 1.5) == 1.5
    assert _req_float({"x": None}, "x", None) is None
    assert _req_float({"x": -3.5}, "x", None) == -3.5
    assert _req_float({"x": 42}, "x", None) == 42.0
    for bad in ("1.5", True, False, [], {}, float("nan"), float("inf")):
        try:
            _req_float({"x": bad}, "x", 0.0)
        except ValueError as exc:
            assert "'x'" in str(exc)
        else:
            raise AssertionError(f"_req_float must reject {bad!r}")
    print("[PASS] _req_uint / _req_float accept only in-range JSON numbers of the right kind")


def test_api_rejects_non_numeric_fields_and_preserves_state() -> None:
    api, eng = _make_api()
    r = _cmd(api, {"cmd": "SET_FREQ", "freq_hz": 14_115_000.0})
    assert r["ok"] is True, r
    assert eng.get_status()["dial_freq_hz"] == 14_115_000.0

    # Wrong-typed SET_FREQ fields are errors and must not clear the manual dial frequency.
    for bad in (
        {"cmd": "SET_FREQ", "freq_hz": "bad"},
        {"cmd": "SET_FREQ", "freq_hz": True},
        {"cmd": "SET_FREQ", "freq_mhz": "14.115"},
        {"cmd": "SET_FREQ", "freq": []},
        {"cmd": "QSY", "freq_hz": "14115000"},
    ):
        r = _cmd(api, bad)
        assert r["ok"] is False, (bad, r)
        assert eng.get_status()["dial_freq_hz"] == 14_115_000.0, f"{bad} must keep the dial frequency"

    r = _cmd(api, {"cmd": "SET_FREQ", "freq": 7_088_000})
    assert r["ok"] is True, r
    assert eng.get_status()["dial_freq_hz"] == 7_088_000.0
    r = _cmd(api, {"cmd": "SET_FREQ"})
    assert r["ok"] is True and r["source"] == "cleared", r

    # Same table as the Rust unit test handle_cmd_rejects_non_numeric_fields_and_preserves_state.
    bad_cmds = [
        ({"cmd": "CONNECT", "peer": "W1AW", "carrier_hz": "1500"}, "'carrier_hz'"),
        ({"cmd": "STREAM_OPEN", "stream_id": "1"}, "'stream_id'"),
        ({"cmd": "STREAM_OPEN", "stream_id": 300}, "'stream_id'"),
        ({"cmd": "STREAM_OPEN", "resume_offset": -5}, "'resume_offset'"),
        ({"cmd": "STREAM_DATA", "data_b64": "QQ==", "stream_id": True}, "'stream_id'"),
        ({"cmd": "STREAM_RESUME", "stream_id": 999}, "'stream_id'"),
        ({"cmd": "STREAM_RESUME", "rx_offset": "0"}, "'rx_offset'"),
        ({"cmd": "DGRAM_TX", "data_b64": "QQ==", "seq": 70_000}, "'seq'"),
        ({"cmd": "DGRAM_TX", "data_b64": "QQ==", "rv": 256}, "'rv'"),
        ({"cmd": "DGRAM_TX", "data_b64": "QQ==", "backoff_ms": "10"}, "'backoff_ms'"),
        ({"cmd": "TX_CANCEL", "seq": "12"}, "'seq'"),
        ({"cmd": "SET_BUSY_SETTINGS", "extra_offset_db": "2.0"}, "'extra_offset_db'"),
        ({"cmd": "SET_BUSY_SETTINGS", "sensitivity": 123}, "'sensitivity'"),
        ({"cmd": "SET_TX_EXPIRE", "tx_expire_sec": "30"}, "'tx_expire_sec'"),
        ({"cmd": "GET_HEARD", "max_age_sec": "60"}, "'max_age_sec'"),
        ({"cmd": "BEACON_TX", "pwr_dbm": 300}, "'pwr_dbm'"),
        ({"cmd": "BEACON_TX", "caps": "1"}, "'caps'"),
        ({"cmd": "BEACON_CONFIG", "interval_sec": "300"}, "'interval_sec'"),
        ({"cmd": "SET_WATERFALL_FPS", "fps": "60"}, "'fps'"),
        ({"cmd": "SET_WATERFALL_FPS", "fps": -10}, "'fps'"),
        ({"cmd": "PTT_TEST", "duration_ms": "500"}, "'duration_ms'"),
        ({"cmd": "SET_TX_GAIN", "gain": "0.5"}, "'gain'"),
        ({"cmd": "CALIBRATE_TX", "mode": "burst_g4", "duration_sec": "5"}, "'duration_sec'"),
        ({"cmd": "CALIBRATE_TX", "mode": "burst_g4", "gain": True}, "'gain'"),
    ]
    for req, field in bad_cmds:
        r = _cmd(api, req)
        assert r["ok"] is False, (req, r)
        assert field in r.get("error", ""), (req, field, r)

    # The busy settings, TX expiry and gain are untouched by the rejected requests above.
    assert eng.busy_sensitivity == "normal"
    r = _cmd(api, {"cmd": "SET_WATERFALL_FPS", "fps": 5})
    assert r["ok"] is True and r["fps"] == 15, r
    r = _cmd(api, {"cmd": "SET_WATERFALL_FPS", "fps": 500})
    assert r["ok"] is True and r["fps"] == 240, r
    r = _cmd(api, {"cmd": "SET_TX_GAIN", "gain": 0.42})
    assert r["ok"] is True and r["gain"] == 0.42, r
    print("[PASS] API rejects wrong-typed numeric fields (Rust parity) and keeps existing state")


def _flood_without_newline(port: int, n_bytes: int) -> bytes:
    """Send `n_bytes` with no line terminator; return everything the server sends until it hangs up."""
    with socket.create_connection(("127.0.0.1", port), timeout=10.0) as s:
        s.settimeout(10.0)
        block = b"x" * 65536
        sent = 0
        try:
            while sent < n_bytes:
                sent += s.send(block[: min(len(block), n_bytes - sent)])
        except OSError:
            pass  # server may hang up before we finish
        got = bytearray()
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline:
            try:
                chunk = s.recv(65536)
            except socket.timeout:
                break
            except OSError:
                # Closing with our unread flood still queued makes the kernel send RST: also a hang-up.
                return bytes(got)
            if not chunk:
                return bytes(got)
            got.extend(chunk)
        raise AssertionError(f"server did not close the connection; got {bytes(got[-200:])!r}")


def test_api_line_buffer_is_capped() -> None:
    api, _eng = _make_api()
    api.start()
    try:
        got = _flood_without_newline(api.bound_port, MAX_API_LINE_BYTES + 200_000)
        lines = [json.loads(x) for x in got.decode("utf-8").splitlines() if x.strip()]
        errs = [x for x in lines if x.get("ok") is False]
        assert errs and "exceeds" in errs[-1]["error"], lines[-3:]
        # Server still serves new clients
        with socket.create_connection(("127.0.0.1", api.bound_port), timeout=5.0) as s:
            s.sendall(b'{"cmd":"STATUS"}\n')
            f = s.makefile("rb")
            seen = [json.loads(f.readline()) for _ in range(3)]
            assert any(x.get("event") == "LINK_STATUS" and x.get("ok") is True for x in seen), seen
    finally:
        api.stop()
    print("[PASS] API closes a client whose line exceeds MAX_API_LINE_BYTES")


def test_winlink_ctrl_line_buffer_is_capped() -> None:
    _api, eng = _make_api()
    shim = WinlinkTncShim(eng, ctrl_port=0, data_port=0)
    shim.start()
    try:
        got = _flood_without_newline(shim.bound_ctrl_port, MAX_TNC_CTRL_LINE_BYTES * 4)
        assert got.endswith(b"WRONG\r"), got[-50:]
    finally:
        shim.stop()
    print("[PASS] Winlink control port closes a client whose line exceeds MAX_TNC_CTRL_LINE_BYTES")


def test_ssid_peer_receives_harq_nack_on_crc_fail() -> None:
    from open_hf_l2.callsign import CallsignAddress
    from open_hf_l2.frames import FrameType, L2Frame, pack_l2_frame
    from open_hf_l2.phy_bridge import HARQPhyModem
    from open_hf_l2.rig_io import RxBurstPacket

    hub = SimHFChannelHub()
    eng = OpenHFLinkEngine("NT7S-2", SimRigBackend(hub, "NT7S-2"), cw_id_enabled=False)
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("NT7S-1")
        eng.session_id = 0x1234
        eng.session_carrier_hz = 1500.0

    tx_phy = HARQPhyModem()
    frame = L2Frame(
        ftype=FrameType.DATA,
        src=CallsignAddress.parse("NT7S-1"),
        dst=CallsignAddress.parse("NT7S-2"),
        seq=47482,
        session_id=0x1234,
        payload=bytes([0x5A]) * 600,
    )
    tx_bb = tx_phy.encode_harq_burst(pack_l2_frame(frame), "G5", "NT7S-1", 47482, rv=0).baseband_iq.copy()
    tx_bb[(len(tx_bb) * 6) // 10 :] = 0.0  # Keep preamble/header intact; break payload CRC
    eng._handle_rx_packet(RxBurstPacket(samples=tx_bb, fs_hz=48000, timestamp=time.monotonic(), is_baseband=True, carrier_hz=1500.0))

    with eng._lock:
        assert len(eng._pending_control_tx) == 1, f"expected NACK SACK for SSID peer, got {eng._pending_control_tx}"
        sack = eng._pending_control_tx[0].frame
        assert sack.ftype == FrameType.SACK
        assert sack.dst.format() == "NT7S-1"
        assert sack.meta["ack_seq"] == 47482
        assert sack.meta["ok"] is False
        assert sack.meta["next_rv"] == 1
    print("[PASS] SSID peer receives HARQ NACK SACK on payload CRC fail")


def test_rx_turnaround_guard_post_sack_yield_and_data_busy_hold_clear() -> None:
    from open_hf_l2.callsign import CallsignAddress
    from open_hf_l2.frames import FrameType, L2Frame, SubFrame, pack_l2_frame
    from open_hf_l2.phy_bridge import HARQPhyModem
    from open_hf_l2.rig_io import BaseRigBackend, RxBurstPacket

    tx_times: list[float] = []
    busy_cleared_before_tx: list[bool] = []
    eng_holder: list[OpenHFLinkEngine] = []

    class _GuardedRig(BaseRigBackend):
        def transmit(self, baseband_iq, usb_audio) -> None:
            tx_times.append(time.monotonic())
            if eng_holder:
                busy_cleared_before_tx.append(eng_holder[0]._busy_hold_started == 0.0)

        def receive(self, timeout_sec: float = 0.05):
            return None

        def rx_turnaround_guard_sec(self) -> float:
            return 0.12

        def post_sack_yield_sec(self) -> float:
            return 0.50

    eng = OpenHFLinkEngine("NT7S-1", _GuardedRig(), cw_id_enabled=False)
    eng_holder.append(eng)
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("NT7S-2")
        eng.session_id = 0x4242
        eng.session_carrier_hz = 1500.0
    eng.send_stream_data(1, b"hello mid-file", fin=False, urgent=True, compressible=False)

    tx_phy = HARQPhyModem()
    burst = L2Frame(
        ftype=FrameType.DATA_BURST,
        src=CallsignAddress.parse("NT7S-2"),
        dst=CallsignAddress.parse("NT7S-1"),
        seq=100,
        session_id=0x4242,
        subframes=[SubFrame(stream_id=2, flags=0, stream_offset=0, payload=b"chunk1")],
    )
    bb = tx_phy.encode_harq_burst(pack_l2_frame(burst), "G3", "NT7S-2", 100, rv=0).baseband_iq
    t0 = time.monotonic()
    eng._handle_rx_packet(RxBurstPacket(samples=bb, fs_hz=48000, timestamp=t0, is_baseband=True, carrier_hz=1500.0))

    # Tick 1: SACK waits out the 120 ms RX->TX turnaround guard before transmitting.
    eng._run_tick()
    assert len(tx_times) == 1
    assert (tx_times[0] - t0) >= 0.11, f"SACK fired too early: {tx_times[0] - t0:.3f}s"
    assert eng._sack_yield_until > time.monotonic(), "non-FIN DATA_BURST SACK must arm post-SACK yield"

    # Tick 2 (still inside post-SACK yield): outbound chat DATA must wait.
    eng._run_tick()
    assert len(tx_times) == 1, "outbound DATA collided during post-SACK yield window"

    # Advance past yield with an active busy hold -> DATA transmit must clear _busy_hold_started BEFORE transmit().
    with eng._lock:
        eng._sack_yield_until = time.monotonic() - 0.01
        eng._busy_hold_started = time.monotonic() - 0.2
        eng._busy_hold_items = ["DATA (link with NT7S-2)"]
    eng._run_tick()
    assert len(tx_times) == 2, "outbound DATA should transmit once yield expires"
    assert busy_cleared_before_tx[-1] is True, "_busy_hold_started must clear before DATA transmit()"
    print("[PASS] RX turnaround guard, post-SACK yield, and DATA busy-hold clear")


def test_set_narrow_slots_live_and_strict_validation() -> None:
    import types
    import numpy as np
    from open_hf_l2.api_server import L2ApiClient
    from open_hf_l2.rig_io import AUDIO_FS_HZ, DEFAULT_NARROW_SLOTS_HZ, MultiSlotBurstDetector, busy_levels

    # 1. Detector rebuild preserves busy_detector adaptive state
    det = MultiSlotBurstDetector(fs_audio=AUDIO_FS_HZ, narrow_slots_hz=(), scan_interval_sec=0.25)
    assert det.narrow_slots_hz == ()
    assert len(det._detectors) == 1
    rng = np.random.default_rng(42)
    noise = rng.normal(0.0, 0.005, size=int(AUDIO_FS_HZ))
    for i in range(0, len(noise), 2400):
        det.push(noise[i : i + 2400], skip_idle_scan=True)
    busy_before = busy_levels(types.SimpleNamespace(_detector=det))

    applied = det.set_narrow_slots(DEFAULT_NARROW_SLOTS_HZ)
    assert applied == list(DEFAULT_NARROW_SLOTS_HZ)
    assert len(det._detectors) == 6
    assert busy_levels(types.SimpleNamespace(_detector=det)) == busy_before

    cleared = det.set_narrow_slots([])
    assert cleared == []
    assert len(det._detectors) == 1

    # 2. API SET_NARROW_SLOTS live updates status key and enforces strict validation
    srv, eng = _make_api()
    k0 = srv._status_change_key(eng.get_status())
    r_on = _cmd(srv, {"cmd": "SET_NARROW_SLOTS", "enabled": True})
    assert r_on["ok"] is True, r_on
    assert r_on["enabled"] is True
    assert r_on["narrow_slots_hz"] == list(DEFAULT_NARROW_SLOTS_HZ)
    assert srv._status_change_key(eng.get_status()) != k0

    r_custom = _cmd(srv, {"cmd": "SET_NARROW_SLOTS", "slots_hz": [700.0, 1500.0]})
    assert r_custom["ok"] is True, r_custom
    assert r_custom["narrow_slots_hz"] == [700.0, 1500.0]

    for bad in (
        {"cmd": "SET_NARROW_SLOTS"},
        {"cmd": "SET_NARROW_SLOTS", "enabled": "true"},
        {"cmd": "SET_NARROW_SLOTS", "slots_hz": "default"},
        {"cmd": "SET_NARROW_SLOTS", "slots_hz": ["600"]},
        {"cmd": "SET_NARROW_SLOTS", "slots_hz": [100.0]},
        {"cmd": "SET_NARROW_SLOTS", "slots_hz": [3200.0]},
        {"cmd": "SET_NARROW_SLOTS", "enabled": False, "slots_hz": [600.0]},
        {"cmd": "SET_NARROW_SLOTS", "enabled": True, "slots_hz": []},
    ):
        resp = _cmd(srv, bad)
        assert resp["ok"] is False, f"expected error for {bad}: {resp}"
    assert eng.get_status()["narrow_slots_hz"] == [700.0, 1500.0]

    # Issue #69 review: never drop the slot a live session is using (link would go deaf).
    _cmd(srv, {"cmd": "SET_NARROW_SLOTS", "enabled": True})
    eng.state = "CONNECTED"
    eng.session_carrier_hz = 600.0
    r_deaf = _cmd(srv, {"cmd": "SET_NARROW_SLOTS", "enabled": False})
    assert r_deaf["ok"] is False and r_deaf["narrow_slots_hz"] == list(DEFAULT_NARROW_SLOTS_HZ), r_deaf
    assert _cmd(srv, {"cmd": "SET_NARROW_SLOTS", "slots_hz": [1150.0]})["ok"] is False
    assert _cmd(srv, {"cmd": "SET_NARROW_SLOTS", "slots_hz": [600.0, 1700.0]})["ok"] is True
    eng.session_carrier_hz = 1500.0
    assert _cmd(srv, {"cmd": "SET_NARROW_SLOTS", "enabled": False})["ok"] is True
    eng.state = "IDLE"

    # Issue #69 review: the UDP audio backend starts receiving and (like Rust) refuses live slot changes.
    from open_hf_l2.rig_io import UdpAudioBackend

    udp = UdpAudioBackend("127.0.0.1", 0, "127.0.0.1", 9)
    try:
        assert udp._rx_thread.is_alive()
        assert udp.set_narrow_slots_hz(DEFAULT_NARROW_SLOTS_HZ) is None
        assert udp.get_narrow_slots_hz() == []
    finally:
        udp.close()

    # Issue #69 review: --narrow-slots reports what the detector would drop (Rust parse_narrow_slots_arg).
    from open_hf_l2.cli import parse_narrow_slots_arg

    assert parse_narrow_slots_arg("") == ((), [])
    assert parse_narrow_slots_arg("Default") == ((600.0, 1150.0, 1700.0, 2250.0), [])
    assert parse_narrow_slots_arg("600, 1150,1150.5,1700,3250,abc,100") == (
        (600.0, 1150.0, 1700.0),
        ["1150.5", "3250", "abc", "100"],
    )
    kept9, dropped9 = parse_narrow_slots_arg(",".join(str(300 + i * 250) for i in range(9)))
    assert len(kept9) == 8 and dropped9 == ["2300"]

    r_off = _cmd(srv, {"cmd": "SET_NARROW_SLOTS", "enabled": False})
    assert r_off["ok"] is True, r_off
    assert r_off["enabled"] is False
    assert r_off["narrow_slots_hz"] == []
    print("[PASS] SET_NARROW_SLOTS live switching and strict validation")


def test_stream_abort_api_file_receiver_and_qso_default_profile() -> None:
    import tempfile
    import threading
    from pathlib import Path
    from open_hf_l2.file_transfer import AutoFileReceiver, pack_file_stream_payload
    from open_hf_l2.qso_cli import QsoSessionState

    # 1. AutoFileReceiver.abort() clears partial transfer and allows a subsequent file
    with tempfile.TemporaryDirectory() as tmpdir:
        tmp = Path(tmpdir)
        evs: list[dict] = []
        rx = AutoFileReceiver(tmp / "inbox", on_event=evs.append)
        assert rx.abort("none", peer="K5PO") is None
        src1 = tmp / "abort_me.bin"
        src1.write_bytes(b"X" * 2048)
        framed, _ = pack_file_stream_payload(src1)
        done = rx.feed_chunk(0, framed[: len(framed) // 2], fin=False, peer="K5PO")
        assert done is None and evs and evs[0]["phase"] == "start"
        assert rx.partial_bytes > 0
        ab = rx.abort("Aborted by operator", peer="K5PO")
        assert ab is not None and ab["phase"] == "aborted" and ab["name"] == "abort_me.bin"
        assert rx.partial_bytes == 0
        assert rx.abort("twice", peer="K5PO") is None

        src2 = tmp / "clean.txt"
        src2.write_bytes(b"ok after abort")
        framed2, _ = pack_file_stream_payload(src2)
        done2 = rx.feed_chunk(0, framed2, fin=True, peer="K5PO")
        assert done2 is not None and done2["sha_ok"] is True

    # 2. STREAM_ABORT API strict validation + engine abort_stream behavior
    srv, eng = _make_api()
    assert _cmd(srv, {"cmd": "STREAM_ABORT", "stream_id": "2"})["ok"] is False
    assert _cmd(srv, {"cmd": "STREAM_ABORT", "stream_id": 2, "side": "both"})["ok"] is False
    r_idle = _cmd(srv, {"cmd": "STREAM_ABORT", "stream_id": 2, "side": "tx"})
    assert r_idle["ok"] is True and r_idle["aborted"] is False

    # 3. QsoSessionState defaults to casual profile ("CQ DE <CALL> <GRID>"), not POTA
    qso = QsoSessionState(my_call="NT7S", my_grid="CN85kc")
    assert qso.profile == "casual"
    _sid, _raw, txt = qso.build_cq_payload()
    assert txt == "CQ DE NT7S CN85kc", txt
    print("[PASS] STREAM_ABORT API, AutoFileReceiver.abort(), and QsoSessionState casual CQ default")



def test_stream_abort_epoch_cap_gate_and_mixed_burst_pr81() -> None:
    """PR #81 review: mirrors Rust `stream_abort_gates_on_peer_cap_carries_epoch_and_strips_mixed_burst_pr81`
    and `file_after_tx_abort_is_delivered_whatever_the_epoch_history_pr81`."""
    import tempfile
    from open_hf_l2.callsign import CallsignAddress
    from open_hf_l2.file_transfer import pack_file_stream_payload
    from open_hf_l2.frames import FrameType, L2Frame, SubFrame
    from open_hf_l2.link_engine import CAP_STREAM_ABORT, SubframeState

    # 1. Capability gate, epoch in the abort frame, mixed DATA_BURST stripping (no radio needed)
    eng = OpenHFLinkEngine("NT7S", SimRigBackend(SimHFChannelHub(), "NT7S"), cw_id_enabled=False)
    # The capability is advertised by a CONNECT / CONN_ACK header bit (see the 4c5287a test).
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("K5PO")
        eng.session_id = 0x1234
        eng.peer_capabilities = ["chat", "file", "qso"]
    try:
        eng.abort_stream(2, "tx")
        raise AssertionError("abort toward an older peer must be refused")
    except RuntimeError as exc:
        assert "older version" in str(exc)
    assert not eng._pending_control_tx

    def sub(sid: int, off: int) -> SubframeState:
        return SubframeState(stream_id=sid, stream_offset=off, raw_data=bytes([sid]) * 8, was_fin=False, urgent=sid == 1, epoch=0)

    with eng._lock:
        eng.peer_capabilities.append(CAP_STREAM_ABORT)
        wire_subs = [SubFrame(stream_id=1, flags=0, stream_offset=0, payload=b"\x01" * 8), SubFrame(stream_id=2, flags=0, stream_offset=4096, payload=b"\x02" * 8)]
        burst = L2Frame(ftype=FrameType.DATA_BURST, src=eng._session_local_addr(), dst=eng.peer_addr, seq=9, stream_id=1, subframes=wire_subs)
        eng._set_in_flight(burst, "G4", subframes=[sub(1, 0), sub(2, 4096)])
        eng._retry_subframes = [sub(2, 8192), sub(1, 8)]
    assert eng.abort_stream(2, "tx") is True
    with eng._lock:
        assert eng._in_flight is None, "burst carrying aborted file data must not be retransmitted"
        assert [(sf.stream_id, sf.stream_offset) for sf in eng._retry_subframes] == [(1, 0), (1, 8)]
        ctl = eng._pending_control_tx[-1].frame
        assert ctl.ftype == FrameType.STREAM_RESUME
        assert ctl.meta["epoch"] == eng._streams[2].tx_epoch & 1
        st = eng.open_stream(2)
        st.rx_epoch, st.rx_closed, st.rx_offset = 1, False, 4096
    assert eng.abort_stream(2, "rx") is True
    with eng._lock:
        assert eng._streams[2].rx_closed and eng._streams[2].rx_epoch == 1
        assert eng._pending_control_tx[-1].frame.meta["epoch"] == 0

    # 2. Two stations: the file after an abort-before-data / a double abort is still delivered
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=22.0), seed=81)
    eng_a = OpenHFLinkEngine("NT7S-1", hub.register("NT7S-1"), initial_gear="G6", cw_id_enabled=False)
    eng_b = OpenHFLinkEngine("K5PO", hub.register("K5PO"), initial_gear="G6", cw_id_enabled=False)
    with tempfile.TemporaryDirectory() as td:
        tdp = Path(td)
        inbox_b = tdp / "inbox_b"
        api_b = L2ApiServer(eng_b, port=0, rx_dir=inbox_b)
        peer_aborts: list[str] = []
        prev_cb = eng_b.on_stream_abort

        def _count(sid: int, side: str, by: str) -> None:
            if prev_cb is not None:
                prev_cb(sid, side, by)
            if sid == 2 and by == "peer":
                peer_aborts.append(side)

        eng_b.on_stream_abort = _count
        api_b.start()
        eng_a.start()
        eng_b.start()

        def send(name: str, body: bytes) -> None:
            fp = tdp / name
            fp.write_bytes(body)
            framed, _ = pack_file_stream_payload(fp)
            eng_a.send_stream_data(2, framed, fin=True, compressible=False)

        def delivered(name: str, body: bytes) -> bool:
            p = inbox_b / name
            return _wait_until(lambda: p.exists() and p.read_bytes() == body, timeout_sec=20.0)

        try:
            eng_a.connect("K5PO", initial_gear="G6")
            assert _wait_until(lambda: eng_a.state == "CONNECTED" and eng_b.state == "CONNECTED", timeout_sec=10.0)
            send("one.txt", b"first file")
            assert delivered("one.txt", b"first file")
            assert _wait_until(lambda: eng_a.is_tx_idle(), timeout_sec=10.0)

            # (a) file 2 queued on the next epoch and aborted before a byte leaves A
            eng_a.set_tx_hold(True)
            send("two.txt", b"\x22" * 3000)
            eng_a.abort_stream(2, "tx")
            eng_a.set_tx_hold(False)
            assert _wait_until(lambda: len(peer_aborts) >= 1, timeout_sec=10.0)
            send("three.txt", b"third file after an abort before any data")
            assert delivered("three.txt", b"third file after an abort before any data"), "file after abort-before-data dropped"
            assert _wait_until(lambda: eng_a.is_tx_idle(), timeout_sec=10.0)

            # (b) two aborts in a row with nothing queued (A stops re-sending once they are SACKed)
            eng_a.abort_stream(2, "tx")
            eng_a.abort_stream(2, "tx")
            assert _wait_until(lambda: len(peer_aborts) >= 3, timeout_sec=10.0)
            assert _wait_until(lambda: not eng_a._unacked_aborts, timeout_sec=15.0), "aborts never SACKed"
            send("four.txt", b"fourth file after a double abort")
            assert delivered("four.txt", b"fourth file after a double abort"), "file after a double abort dropped"
            assert not (inbox_b / "two.txt").exists()
        finally:
            eng_a.stop()
            eng_b.stop()
            api_b.stop()
    print("[PASS] STREAM_ABORT cap gate, epoch handoff, mixed-burst strip, and next file after abort")


def test_stream_abort_no_double_flip_lost_rx_abort_and_thread_safety_pr81() -> None:
    """PR #81 independent-review regression tests (Findings #1, #2, #5, #7) in Python."""
    import tempfile
    import threading
    from pathlib import Path
    from open_hf_l2.callsign import CallsignAddress
    from open_hf_l2.file_transfer import AutoFileReceiver, pack_file_stream_payload
    from open_hf_l2.frames import FrameType, L2Frame
    from open_hf_l2.link_engine import CAP_STREAM_ABORT
    from open_hf_l2.phy_bridge import HARQRxResult
    from open_hf_l2.rig_io import RxBurstPacket

    # Finding #1a & #1b: no double tx_epoch flip when tx_closed=True & tx_buf empty,
    # RX abort leaves local TX untouched, and Stream #1 preserves urgent=True.
    eng = OpenHFLinkEngine("NT7S", SimRigBackend(SimHFChannelHub(), "NT7S"), cw_id_enabled=False)
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("K5PO")
        eng.session_id = 0x5678
        eng.peer_capabilities = ["chat", "file", CAP_STREAM_ABORT]
        st2 = eng.open_stream(2, name="file", compressible=False, urgent=False)
        st2.tx_offset = 512
        st2.tx_acked_offset = 0
        st2.tx_closed = True
        st2.tx_epoch = 0
        assert len(st2.tx_buf) == 0
        f = L2Frame(
            ftype=FrameType.DATA,
            src=eng._session_local_addr(),
            dst=eng.peer_addr,
            seq=10,
            stream_id=2,
            session_id=0x5678,
            flags=0,
            payload=b"\xaa" * 64,
        )
        eng._set_in_flight(f, "G4")
        eng.open_stream(1, name="chat", compressible=True, urgent=True)

    assert eng.abort_stream(2, "tx") is True
    with eng._lock:
        assert eng._streams[2].tx_epoch == 1, "must flip 0->1 once, not double-flip to 0"
        assert eng._streams[2].compressible is False
        assert eng._pending_control_tx[-1].frame.meta["epoch"] == 1
        st2 = eng._streams[2]
        st2.tx_offset, st2.tx_closed, st2.tx_epoch = 256, True, 1
        st2.rx_epoch, st2.rx_offset, st2.rx_closed = 0, 1024, False
        eng._pending_control_tx.clear()

    assert eng.abort_stream(2, "rx") is True
    with eng._lock:
        st2 = eng._streams[2]
        assert st2.tx_offset == 256 and st2.tx_closed is True and st2.tx_epoch == 1
        assert st2.rx_closed is True and st2.rx_aborted is True and st2.rx_epoch == 0
    eng.abort_stream(1, "tx")
    assert eng._streams[1].urgent is True

    # Finding #2: lost initial RX-abort frame -> incoming DATA on aborted epoch re-emits STREAM_RESUME(abort)
    with eng._lock:
        eng._pending_control_tx.clear()
    from open_hf_l2.frames import pack_l2_frame
    from open_hf_l2.phy_bridge import HARQPhyModem

    tx_phy = HARQPhyModem()
    stale = L2Frame(
        ftype=FrameType.DATA,
        src=CallsignAddress.parse("K5PO"),
        dst=CallsignAddress.parse("NT7S"),
        seq=42,
        stream_id=2,
        stream_offset=1024,
        session_id=0x5678,
        flags=0,  # tx_epoch=0 (aborted!)
        payload=b"\xbb" * 48,
    )
    bb = tx_phy.encode_harq_burst(pack_l2_frame(stale), "G4", "K5PO", 42, rv=0).baseband_iq
    eng._handle_rx_packet(RxBurstPacket(samples=bb, fs_hz=48000, timestamp=time.monotonic(), is_baseband=True, carrier_hz=1500.0))
    with eng._lock:
        assert len(eng._pending_control_tx) == 1
        ctl = eng._pending_control_tx[0].frame
        assert ctl.ftype == FrameType.STREAM_RESUME, f"expected STREAM_RESUME re-emit, got {ctl.ftype}"
        assert ctl.meta.get("abort") is True and ctl.meta.get("side") == "rx" and ctl.meta.get("epoch") == 1

    # Finding #7: offset-0 replacement in AutoFileReceiver emits "aborted" for replaced file
    with tempfile.TemporaryDirectory() as td:
        tdp = Path(td)
        evs: list[dict] = []
        rx = AutoFileReceiver(tdp / "inbox", on_event=evs.append)
        f1 = tdp / "lost_abort.bin"
        f1.write_bytes(b"Z" * 2048)
        s1, _ = pack_file_stream_payload(f1)
        rx.feed_chunk(0, s1[: len(s1) // 2], fin=False, peer="K5PO")
        f2 = tdp / "replacement.txt"
        f2.write_bytes(b"new file")
        s2, _ = pack_file_stream_payload(f2)
        done = rx.feed_chunk(0, s2, fin=True, peer="K5PO")
        assert done is not None and done["sha_ok"] is True
        assert any(e.get("phase") == "aborted" and e.get("name") == "lost_abort.bin" for e in evs), evs

    # Finding #5: concurrent _on_stream_data + _on_stream_abort on L2ApiServer is lock-safe
    with tempfile.TemporaryDirectory() as td:
        tdp = Path(td)
        api = L2ApiServer(eng, port=0, rx_dir=tdp / "inbox_conc")
        src = tdp / "conc.bin"
        src.write_bytes(b"C" * 4096)
        framed, _ = pack_file_stream_payload(src)
        errs: list[BaseException] = []

        def _feeder() -> None:
            try:
                for _ in range(40):
                    api._on_stream_data(2, 0, framed[:512], False)
                    api._on_stream_data(2, 512, framed[512:], True)
            except BaseException as exc:
                errs.append(exc)

        def _aborter() -> None:
            try:
                for _ in range(40):
                    api._on_stream_abort(2, "rx", "local")
            except BaseException as exc:
                errs.append(exc)

        t1 = threading.Thread(target=_feeder)
        t2 = threading.Thread(target=_aborter)
        t1.start()
        t2.start()
        t1.join(timeout=10.0)
        t2.join(timeout=10.0)
        assert not errs, f"concurrent file_receiver race raised: {errs!r}"
    print("[PASS] PR #81 independent-review regressions (no double flip, lost RX abort, offset-0 replace, thread safety)")



def test_abort_flag_cleared_duplicates_ignored_and_lost_aborts_retried_pr81() -> None:
    """Review of 4c5287a. Mirrors Rust `abort_flag_cleared_duplicates_ignored_and_lost_aborts_retried_pr81`."""
    from open_hf_l2.callsign import CallsignAddress
    from open_hf_l2.frames import FrameType, L2Frame, make_flags, pack_l2_frame
    from open_hf_l2.link_engine import CAP_STREAM_ABORT, FLAG_STREAM_ABORT_CAP, _peer_caps_with_flags
    from open_hf_l2.phy_bridge import HARQPhyModem
    from open_hf_l2.rig_io import RxBurstPacket

    def k5po(ftype: FrameType, seq: int, stream_id: int = 2, **kw) -> L2Frame:
        return L2Frame(
            ftype=ftype, src=CallsignAddress.parse("K5PO"), dst=CallsignAddress.parse("NT7S"),
            seq=seq, session_id=0x4242, stream_id=stream_id, **kw,
        )

    def inject(eng: OpenHFLinkEngine, f: L2Frame) -> None:
        bb = HARQPhyModem().encode_harq_burst(pack_l2_frame(f), "G4", "K5PO", f.seq, rv=0).baseband_iq
        eng._handle_rx_packet(RxBurstPacket(samples=bb, fs_hz=48000, timestamp=time.monotonic(), is_baseband=True, carrier_hz=1500.0))

    def abort(seq: int, side: str, epoch: int) -> L2Frame:
        return k5po(FrameType.STREAM_RESUME, seq, meta={"rx_offset": 0, "abort": True, "side": side, "epoch": epoch})

    # Capability rides on a header bit, not an extra CONNECT string.
    hello = k5po(FrameType.CONNECT, 1, stream_id=0)
    assert CAP_STREAM_ABORT not in _peer_caps_with_flags(hello)
    hello.flags |= FLAG_STREAM_ABORT_CAP
    assert CAP_STREAM_ABORT in _peer_caps_with_flags(hello)

    eng = OpenHFLinkEngine("NT7S", SimRigBackend(SimHFChannelHub(), "NT7S"), cw_id_enabled=False)
    assert CAP_STREAM_ABORT not in eng.capabilities, "the string capability must not grow CONNECT"
    aborts: list[tuple[str, str]] = []
    eng.on_stream_abort = lambda _sid, side, by: aborts.append((side, by))

    def connect() -> None:
        with eng._lock:
            eng.state = "CONNECTED"
            eng.peer_addr = CallsignAddress.parse("K5PO")
            eng.session_id = 0x4242
            eng.peer_capabilities = [CAP_STREAM_ABORT]

    connect()
    # 1. RX abort, link drop + reconnect: reset clears rx_aborted; FIN clears a stale flag too.
    with eng._lock:
        eng.open_stream(2).rx_offset = 512
    eng.abort_stream(2, "rx")
    with eng._lock:
        assert eng._streams[2].rx_aborted
        eng._reset_session_state()
        assert not eng._streams[2].rx_aborted, "session reset must clear rx_aborted"
        assert not eng._unacked_aborts, "session reset must drop pending abort retries"
        eng._streams[2].rx_aborted = True
        eng._pending_control_tx.clear()
    connect()
    fin = k5po(FrameType.DATA, 300, flags=make_flags(fin=True), payload=b"whole file")
    inject(eng, fin)
    with eng._lock:
        assert eng._streams[2].rx_closed and not eng._streams[2].rx_aborted, "FIN must clear rx_aborted"
        eng._pending_control_tx.clear()
    inject(eng, k5po(FrameType.DATA, 301, flags=make_flags(fin=True), payload=b"whole file"))
    with eng._lock:
        assert not any(p.frame.ftype == FrameType.STREAM_RESUME for p in eng._pending_control_tx), (
            "a completed file must never be answered with an abort"
        )

    # 2. The peer's RX abort is applied once; a re-send (same seq, our SACK lost) must not wipe the
    #    next file queued in between.
    with eng._lock:
        eng._streams[2].tx_buf = bytearray(b"aborted")
    aborts.clear()
    inject(eng, abort(310, "rx", 1))
    assert len(aborts) == 1, "the first copy is applied"
    with eng._lock:
        s2 = eng._streams[2]
        assert not s2.tx_buf
        s2.tx_closed, s2.tx_buf = True, bytearray(b"next file")
        eng._pending_control_tx.clear()
    inject(eng, abort(310, "rx", 1))
    with eng._lock:
        assert len(eng._streams[2].tx_buf) == 9, "re-sent RX abort must not wipe the next file"
        assert any(p.frame.ftype == FrameType.SACK for p in eng._pending_control_tx), "re-send still SACKed"
    assert len(aborts) == 1, "re-sent abort must not reach the UI again"

    # 3. A TX abort whose "next" epoch we already receive on resets nothing AND fires no callback.
    aborts.clear()
    with eng._lock:
        s2 = eng._streams[2]
        s2.rx_closed, s2.rx_aborted, s2.rx_epoch, s2.rx_offset = False, False, 1, 2048
    inject(eng, abort(311, "tx", 1))
    with eng._lock:
        assert eng._streams[2].rx_offset == 2048 and not eng._streams[2].rx_closed
    assert not aborts, "stale TX abort must not fire on_stream_abort while receiving the next file"

    # 3b. Re-emitted RX abort reuses tracked seq, and receiving data on the new epoch clears retries.
    eng.abort_stream(2, "rx")
    with eng._lock:
        rx_abort_seq = next(u.seq for u in eng._unacked_aborts if u.frame.stream_id == 2 and u.frame.meta.get("side") == "rx")
        eng._pending_control_tx.clear()
    inject(eng, k5po(FrameType.DATA, 314, flags=make_flags(tx_epoch=1), payload=b"late burst"))
    with eng._lock:
        reply = next(p.frame for p in eng._pending_control_tx if p.frame.ftype == FrameType.STREAM_RESUME)
        assert reply.seq == rx_abort_seq, "re-emitted RX abort must reuse tracked seq"
    inject(eng, k5po(FrameType.DATA, 315, flags=make_flags(tx_epoch=0), payload=b"next epoch"))
    with eng._lock:
        assert not eng._unacked_aborts, "data on new epoch clears pending RX abort retries"

    # 4. Our TX abort is re-sent until SACKed; a stale RX abort meanwhile re-sends ours instead of wiping.
    eng.abort_stream(2, "tx")
    with eng._lock:
        seq = eng._unacked_aborts[-1].seq
        eng._pending_control_tx.clear()
        eng._streams[2].tx_buf = bytearray(b"queued after abort")
    eng._service_abort_retries(1000.0)
    eng._service_abort_retries(1009.0)
    with eng._lock:
        assert any(p.frame.seq == seq for p in eng._pending_control_tx), "lost abort is re-sent"
        eng._pending_control_tx.clear()
        next_tx = eng._streams[2].tx_epoch & 1
    inject(eng, abort(312, "rx", next_tx ^ 1))
    with eng._lock:
        assert len(eng._streams[2].tx_buf) == 18, "stale RX abort must not wipe the queued file"
        assert any(p.frame.seq == seq for p in eng._pending_control_tx), "our abort is re-sent at once"
    inject(eng, k5po(FrameType.SACK, 313, stream_id=0, meta={"ack_seq": seq, "ok": True}))
    with eng._lock:
        assert not eng._unacked_aborts, "SACK stops the retries"
        s2 = eng._streams[2]
        s2.tx_buf.clear()
        s2.tx_closed = False
        epoch_before = s2.tx_epoch & 1
    # 5. A repeat abort with nothing sent since keeps the epoch, so it duplicates the first one.
    eng.abort_stream(2, "tx")
    with eng._lock:
        assert eng._streams[2].tx_epoch & 1 == epoch_before, "idle repeat abort must not flip the epoch"
        assert eng._unacked_aborts[-1].frame.meta["epoch"] == epoch_before
    print("[PASS] rx_aborted cleared on reset/FIN, duplicate aborts ignored, lost aborts retried")


def test_abort_retries_defer_while_in_flight_is_active_pr93() -> None:
    """PR 93 parity: mirrors Rust `abort_retries_defer_while_in_flight_is_active`."""
    from open_hf_l2.callsign import CallsignAddress
    from open_hf_l2.frames import FrameType, L2Frame
    from open_hf_l2.link_engine import CAP_STREAM_ABORT

    eng = OpenHFLinkEngine("K5PO", SimRigBackend(SimHFChannelHub(), "K5PO"), cw_id_enabled=False)
    eng.ack_timeout_sec = 4.0
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("NT7S")
        eng.peer_capabilities = [CAP_STREAM_ABORT]
        eng.session_id = 7
        eng.open_stream(2).tx_buf = bytearray(b"payload")
    eng.abort_stream(2, "tx")
    with eng._lock:
        seq = eng._unacked_aborts[-1].seq
        eng._pending_control_tx.clear()  # initial send transmitted
        data = L2Frame(
            ftype=FrameType.DATA, src=CallsignAddress.parse("K5PO"), dst=CallsignAddress.parse("NT7S"),
            seq=20975, session_id=7, stream_id=2, payload=b"x",
        )
        eng._set_in_flight(data, "N1", 57)

    # Even well past 2 * ack_timeout_sec, do not re-queue STREAM_RESUME while data is in flight.
    eng._service_abort_retries(1000.0)
    eng._service_abort_retries(1020.0)
    with eng._lock:
        assert not eng._pending_control_tx, "must defer STREAM_RESUME abort retry while a frame is in flight"
        assert eng._unacked_aborts[0].retries == 0
        eng._in_flight = None

    # Once in_flight clears, the abort retry runs on schedule.
    eng._service_abort_retries(1020.0)
    eng._service_abort_retries(1029.0)
    with eng._lock:
        assert any(p.frame.seq == seq for p in eng._pending_control_tx), "abort retry must resume once in_flight clears"
        assert eng._unacked_aborts[0].retries == 1
    eng.stop()
    print("[PASS] abort retries defer while a frame is in flight (PR 93 parity)")


def test_file_rx_sanitizes_windows_paths_like_rust_pr100() -> None:
    """PR 100: received file names collapse POSIX and Windows paths exactly like Rust `sanitize_filename`."""
    import hashlib
    import struct
    import tempfile

    from open_hf_l2.cbor_codec import cbor_dumps
    from open_hf_l2.file_transfer import AutoFileReceiver, _sanitize_filename

    cases = {
        "qsl_card.png": "qsl_card.png",
        "/tmp/dir/sub/qsl_card.png": "qsl_card.png",
        r"C:\Users\op\workspace\artifacts\qsl\k5po_qsl.png": "k5po_qsl.png",
        r"workspace\artifacts\qsl\k5po_qsl.png": "k5po_qsl.png",
        r"..\secret.txt": "secret.txt",
        "C:foo.txt": "foo.txt",
        "C:..": "received_file.bin",
        "C:\\": "received_file.bin",
        "C:": "received_file.bin",
        "..": "received_file.bin",
        ".": "received_file.bin",
        "///": "received_file.bin",
        "": "received_file.bin",
    }
    for raw, want in cases.items():
        got = _sanitize_filename(raw)
        assert got == want, f"{raw!r}: expected {want!r}, got {got!r}"

    # End to end: a Windows-path name from a peer is saved (and announced) under its bare filename.
    body = b"QSL" * 100
    meta = cbor_dumps(
        {"name": r"C:\Users\op\qsl\k5po_qsl.png", "size": len(body), "sha256": hashlib.sha256(body).hexdigest()}
    )
    framed = struct.pack(">I", len(meta)) + meta + body
    with tempfile.TemporaryDirectory() as tmpdir:
        inbox = Path(tmpdir) / "inbox"
        evs: list[dict] = []
        rx = AutoFileReceiver(inbox, on_event=evs.append)
        rx.feed_chunk(0, framed, fin=True, peer="K5PO")
        assert (inbox / "k5po_qsl.png").read_bytes() == body, sorted(p.name for p in inbox.iterdir())
        starts = [e for e in evs if e.get("phase") == "start"]
        assert starts and starts[0]["name"] == "k5po_qsl.png", starts
    print("[PASS] received file names collapse POSIX + Windows paths (PR 100 Rust parity)")


def test_band_calling_freqs_match_rust_ohf_rig_table_pr91() -> None:
    """PR 91: Python BAND_CALLING_FREQS_HZ must equal Rust `ohf_rig::BAND_CALLING_FREQS_HZ` (30 m moved to 10.145 MHz)."""
    import re
    from pathlib import Path

    from open_hf_l2.rig_io import BAND_CALLING_FREQS_HZ

    src = (Path(__file__).resolve().parents[2] / "native/crates/ohf-rig/src/lib.rs").read_text()
    body = src.split("pub const BAND_CALLING_FREQS_HZ", 1)[1].split("];", 1)[0]
    rust = {k: float(v.replace("_", "")) for k, v in re.findall(r'\("([^"]+)",\s*([0-9_\.]+)\)', body)}
    assert rust, "failed to parse the Rust table"
    assert BAND_CALLING_FREQS_HZ == rust, f"Python/Rust calling table drift: py={BAND_CALLING_FREQS_HZ} rust={rust}"
    assert BAND_CALLING_FREQS_HZ["30m"] == 10_145_000.0
    print("[PASS] Python/Rust calling-frequency tables match (PR 91)")


def test_set_narrow_only_preserves_configured_wide_gears_issue_89() -> None:
    from open_hf_l2.link_engine import OpenHFLinkEngine

    class _NoopRig:
        def get_dial_freq_hz(self):
            return 14_115_000.0

        def has_live_cat_freq(self) -> bool:
            return True

        def transmit(self, *args, **kwargs):
            pass

        def receive(self, timeout_sec: float = 0.05):
            return None

    eng = OpenHFLinkEngine(
        "IW2OHX-15",
        _NoopRig(),
        narrow_only=False,
        initial_gear="G4",
        min_gear="G1",
        max_gear="G6",
        control_gear="G2",
        cw_id_enabled=False,
    )
    # Redundant set_narrow_only(False) (e.g. BPQ BW2750 after every session) keeps active ACM.
    eng.acm.current_idx = eng.acm.ladder.index(next(g for g in eng.acm.ladder if g.gear_id == "G5"))
    assert eng.set_narrow_only(False) is True
    assert eng.acm.current_gear.gear_id == "G5"
    assert eng.acm.ladder[eng.acm.min_idx].gear_id == "G1"
    assert eng.acm.ladder[eng.acm.max_idx].gear_id == "G6"
    assert eng.control_gear == "G2"

    # Switching narrow -> wide restores configured G4 / G1..G6 / G2, not hardcoded G2 / G0..G7 / G1.
    assert eng.set_narrow_only(True) is True
    assert eng.acm.current_gear.gear_id == "N1"
    # A redundant BW500 while already narrow keeps the narrow ACM position too.
    eng.acm.reset_to("N3")
    assert eng.set_narrow_only(True) is True
    assert eng.acm.current_gear.gear_id == "N3"
    assert eng.set_narrow_only(False) is True
    assert eng.acm.current_gear.gear_id == "G4"
    assert eng.acm.ladder[eng.acm.min_idx].gear_id == "G1"
    assert eng.acm.ladder[eng.acm.max_idx].gear_id == "G6"
    assert eng.control_gear == "G2"
    print("[PASS] set_narrow_only preserves configured wide gears (#89)")


def test_busy_crest_db_ignores_muted_zero_blocks() -> None:
    import numpy as np
    from open_hf_l2.rig_io import AUDIO_FS_HZ, ChannelBusyDetector

    rng = np.random.default_rng(77)
    fs = int(AUDIO_FS_HZ)
    det = ChannelBusyDetector(fs_audio=fs)
    noise = 0.01 * rng.normal(size=fs)
    for i in range(0, len(noise), 2048):
        det.push(noise[i : i + 2048])
    assert det.last_crest_db < 15.0, det.last_crest_db

    # Simulate TX blanking / exact-zero muted audio frames followed by noise.
    zeros = np.zeros(fs // 5, dtype=np.float64)
    for i in range(0, len(zeros), 2048):
        det.push(zeros[i : i + 2048])
    for i in range(0, fs // 10, 2048):
        det.push(noise[i : i + 2048])
    assert det.last_crest_db < 20.0, f"muted zero blocks poisoned crest_db: {det.last_crest_db}"
    print("[PASS] busy crest_db ignores muted zero blocks after unkey")


def _xorshift_normals(seed: int, n: int) -> list[float]:
    """Same generator as the Rust rail-clip parity test (xorshift64 + Box-Muller)."""
    import math

    mask = (1 << 64) - 1
    s = seed
    out: list[float] = []

    def uni() -> float:
        nonlocal s
        s ^= (s << 13) & mask
        s ^= s >> 7
        s ^= (s << 17) & mask
        return min(max((s >> 11) / float(1 << 53), 1e-12), 1.0 - 1e-12)

    for _ in range(n):
        u1, u2 = uni(), uni()
        out.append(math.sqrt(-2.0 * math.log(u1)) * math.cos(2.0 * math.pi * u2))
    return out


def rail_clip_parity_vector():
    import numpy as np

    g = np.array(_xorshift_normals(0x0BAD_5EED_1234_5678, 24_000))
    return np.round(826.0 / 32768.0 * np.clip(g / 2.0, -1.0, 1.0) * 32768.0) / 32768.0


def test_upstream_rail_clipping_detector_pr92() -> None:
    import numpy as np
    from open_hf_l2.rig_io import detect_upstream_rail_clipping as det

    q = lambda v: np.round(v * 32768.0) / 32768.0  # noqa: E731
    rng = np.random.default_rng(92)

    def band_noise(n: int, fs: float) -> np.ndarray:
        spec = np.fft.rfft(rng.normal(size=n))
        f = np.fft.rfftfreq(n, 1.0 / fs)
        spec[(f < 300) | (f > 2700)] = 0
        y = np.fft.irfft(spec, n)
        return y / np.std(y)

    # Clean tones at any amplitude/phase (1500 Hz repeats every 32 samples at 48 kHz) and clean noise.
    t = np.arange(24_000) / 48_000.0
    for f in (50.0, 300.0, 1000.0, 1500.0, 2000.0, 2700.0):
        for amp in np.geomspace(0.004, 0.6, 60):
            for ph in (0.0, 0.3, 1.1):
                rep = det(q(amp * np.sin(2 * np.pi * f * t + ph)))
                assert not rep["clipped"], (f, amp, ph, rep)
    for amp in (0.003, 0.01, 0.05, 0.3):
        assert not det(q(amp * rng.normal(size=24_000)))["clipped"]
        assert not det(q(amp * band_noise(24_000, 48_000.0)))["clipped"]
        assert not det(q(amp * (band_noise(24_000, 48_000.0) + np.sin(2 * np.pi * 1500 * t))))["clipped"]
    # M9IAN pattern: noise clipped at a rail then scaled down, at 48 and 44.1 kHz.
    for fs in (48_000.0, 44_100.0):
        n = int(fs / 2)
        for clip_sigma in (1.0, 2.0, 3.0):
            for att in (826.0 / 32768.0, 0.2):
                for s in (rng.normal(size=n), band_noise(n, fs)):
                    rep = det(q(att * np.clip(s / clip_sigma, -1.0, 1.0)))
                    assert rep["clipped"], (fs, clip_sigma, att, rep)
    # A clipped pure tone is skipped, not judged.
    rep = det(q(0.0252 * np.clip(1.25 * np.sin(2 * np.pi * 1000 * t), -1.0, 1.0)))
    assert rep["skipped_tonal"] and not rep["clipped"], rep
    # Rust parity: `rail_clip::tests::python_parity_vector_counts_match`.
    rep = det(rail_clip_parity_vector())
    assert (rep["rail_samples"], rep["near_rail_samples"], rep["clipped"]) == (1149, 142, True), rep
    assert rep["density_ratio"] > 150.0, rep
    print("[PASS] upstream rail-clipping detector: no clean-tone false positives, clipped noise caught")


def test_probe_rx_audio_reports_rail_clip_from_raw_blocks_pr92() -> None:
    import threading

    import numpy as np
    from open_hf_l2.rig_io import BaseRigBackend, _RxHealthMixin

    class _FakeLive(_RxHealthMixin, BaseRigBackend):
        def __init__(self, vec: np.ndarray) -> None:
            self._level_lock = threading.Lock()
            self._vec = vec
            self._init_rx_health()

        def probe_rx_level(self, duration_sec: float = 0.5):
            with self._level_lock:
                for i in range(0, len(self._vec), 2400):
                    self._clip_probe_feed(self._vec[i : i + 2400])
            return float(np.max(np.abs(self._vec))), float(np.sqrt(np.mean(self._vec**2)))

    probe = _FakeLive(rail_clip_parity_vector()).probe_rx_audio(0.5)
    assert probe is not None and probe["rail_clip"] is not None
    assert probe["rail_clip"]["clipped"], probe
    assert probe["peak"] < 0.03

    short_probe = _FakeLive(np.zeros(128)).probe_rx_audio(0.5)
    assert short_probe is not None and short_probe["rail_clip"] is None

    t = np.arange(24_000) / 48_000.0
    tonal_probe = _FakeLive(0.0252 * np.clip(1.25 * np.sin(2 * np.pi * 1000 * t), -1.0, 1.0)).probe_rx_audio(0.5)
    assert tonal_probe is not None and tonal_probe["rail_clip"] is not None
    assert tonal_probe["rail_clip"]["skipped_tonal"] and not tonal_probe["rail_clip"]["clipped"]
    print("[PASS] probe_rx_audio feeds raw RX blocks to the rail-clip detector")


if __name__ == "__main__":
    test_req_bool_is_strict()
    test_set_ignore_busy_rejects_non_boolean_enabled()
    test_req_numeric_helpers_are_strict()
    test_api_rejects_non_numeric_fields_and_preserves_state()
    test_api_line_buffer_is_capped()
    test_winlink_ctrl_line_buffer_is_capped()
    test_ssid_peer_receives_harq_nack_on_crc_fail()
    test_rx_turnaround_guard_post_sack_yield_and_data_busy_hold_clear()
    test_set_narrow_slots_live_and_strict_validation()
    test_stream_abort_api_file_receiver_and_qso_default_profile()
    test_stream_abort_epoch_cap_gate_and_mixed_burst_pr81()
    test_stream_abort_no_double_flip_lost_rx_abort_and_thread_safety_pr81()
    test_abort_flag_cleared_duplicates_ignored_and_lost_aborts_retried_pr81()
    test_abort_retries_defer_while_in_flight_is_active_pr93()
    test_band_calling_freqs_match_rust_ohf_rig_table_pr91()
    test_file_rx_sanitizes_windows_paths_like_rust_pr100()
    test_set_narrow_only_preserves_configured_wide_gears_issue_89()
    test_busy_crest_db_ignores_muted_zero_blocks()
    test_upstream_rail_clipping_detector_pr92()
    test_probe_rx_audio_reports_rail_clip_from_raw_blocks_pr92()
    print("[PASS] All M3 review hardening tests passed!")
