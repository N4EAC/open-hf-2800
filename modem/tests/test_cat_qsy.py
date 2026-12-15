"""Unit and integration tests for CAT QSY across rig drivers, link engine, and L2 API."""

from __future__ import annotations

import socket
import sys
import threading
import time
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (REPO_ROOT / "sim", REPO_ROOT / "bench", REPO_ROOT / "modem"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_l2.api_server import L2ApiClient, L2ApiServer
from open_hf_l2.link_engine import OpenHFLinkEngine
from open_hf_l2.rig_io import (
    BasePttDriver,
    CatPoller,
    CivPtt,
    FlrigPtt,
    KenwoodCatPtt,
    PttWatchdog,
    RigctldPtt,
    SimHFChannelHub,
    SimRigBackend,
    encode_civ_bcd_freq,
    format_kenwood_fa_set,
    parse_freq_input_hz,
    parse_kenwood_fa_response,
)


def _decode_civ_bcd(bcd: bytes) -> int:
    assert len(bcd) == 5
    hz = 0
    mult = 1
    for b in bcd:
        lo = b & 0x0F
        hi = (b >> 4) & 0x0F
        assert lo <= 9 and hi <= 9
        hz += lo * mult + hi * mult * 10
        mult *= 100
    return hz


def test_parse_freq_input_hz() -> None:
    assert parse_freq_input_hz("14.115") == 14_115_000.0
    assert parse_freq_input_hz("14.115 MHz") == 14_115_000.0
    assert parse_freq_input_hz("7088") == 7_088_000.0
    assert parse_freq_input_hz("7088.5 kHz") == 7_088_500.0
    assert parse_freq_input_hz("14115000") == 14_115_000.0
    assert parse_freq_input_hz("14115000Hz") == 14_115_000.0
    assert parse_freq_input_hz("20m") == 14_145_000.0
    assert parse_freq_input_hz("40M") == 7_088_000.0
    assert parse_freq_input_hz("10m") == 28_110_000.0

    for bad in ("", "   ", "abc", "-7.088", "0", "2000 MHz", "50 kHz"):
        try:
            parse_freq_input_hz(bad)
            raise AssertionError(f"Expected ValueError for {bad!r}")
        except ValueError:
            pass
    print("[PASS] parse_freq_input_hz")


def test_civ_and_kenwood_wire_encoding() -> None:
    for hz in (1_842_000, 7_088_000, 14_115_250, 28_110_000, 144_200_000, 432_100_000):
        bcd = encode_civ_bcd_freq(hz)
        assert _decode_civ_bcd(bcd) == hz, f"CI-V BCD mismatch for {hz}: {bcd.hex()}"

    fa = format_kenwood_fa_set(14_115_000.0)
    assert fa == b"FA00014115000;"
    assert parse_kenwood_fa_response(fa.decode("ascii")) == 14_115_000.0
    print("[PASS] CI-V BCD & Kenwood FA wire encoding")


def test_civ_ptt_set_dial_freq() -> None:
    civ = CivPtt.__new__(CivPtt)
    civ.rig_addr = 0x94
    civ.pc_addr = 0xE0
    civ._io_lock = threading.Lock()
    civ._fd = None

    class FakeSerial:
        def __init__(self, reply: bytes) -> None:
            self.written: list[bytes] = []
            self._reply = reply
            self._pos = 0

        def reset_input_buffer(self) -> None:
            pass

        def write(self, data: bytes) -> int:
            self.written.append(bytes(data))
            return len(data)

        def flush(self) -> None:
            pass

        @property
        def in_waiting(self) -> int:
            return max(0, len(self._reply) - self._pos)

        def read(self, n: int = 1) -> bytes:
            chunk = self._reply[self._pos : self._pos + n]
            self._pos += len(chunk)
            return chunk

    ack_reply = bytes([0xFE, 0xFE, 0xE0, 0x94, 0xFB, 0xFD])
    fake_ok = FakeSerial(ack_reply)
    civ._ser = fake_ok
    assert civ.set_dial_freq_hz(14_115_000.0) is True
    expected_frame = bytes([0xFE, 0xFE, 0x94, 0xE0, 0x05]) + encode_civ_bcd_freq(14_115_000.0) + bytes([0xFD])
    assert fake_ok.written == [expected_frame]

    nak_reply = bytes([0xFE, 0xFE, 0xE0, 0x94, 0xFA, 0xFD])
    civ._ser = FakeSerial(nak_reply)
    assert civ.set_dial_freq_hz(14_115_000.0) is False
    print("[PASS] CivPtt.set_dial_freq_hz ACK/NAK")


def test_kenwood_ptt_set_dial_freq() -> None:
    kw = KenwoodCatPtt.__new__(KenwoodCatPtt)
    kw._io_lock = threading.Lock()
    kw._ptt_ser = None

    class FakeSerial:
        def __init__(self) -> None:
            self.written: list[bytes] = []

        def reset_input_buffer(self) -> None:
            pass

        def write(self, data: bytes) -> int:
            self.written.append(bytes(data))
            return len(data)

        def flush(self) -> None:
            pass

    ser = FakeSerial()
    kw._ser = ser
    assert kw.set_dial_freq_hz(7_088_000.0) is True
    assert ser.written == [b"FA00007088000;"]
    assert kw.set_dial_freq_hz(50_000.0) is False
    print("[PASS] KenwoodCatPtt.set_dial_freq_hz")


def test_rigctld_ptt_set_dial_freq() -> None:
    state = {"freq_hz": 7_088_000, "reject_next": False, "cmds": []}
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", 0))
    port = srv.getsockname()[1]
    srv.listen(4)
    stop = threading.Event()

    def _handle_client(conn: socket.socket) -> None:
        conn.settimeout(0.2)
        buf = b""
        with conn:
            while not stop.is_set():
                try:
                    chunk = conn.recv(4096)
                except socket.timeout:
                    continue
                except OSError:
                    break
                if not chunk:
                    break
                buf += chunk
                while b"\n" in buf:
                    line, buf = buf.split(b"\n", 1)
                    txt = line.decode("ascii", errors="replace").strip()
                    state["cmds"].append(txt)
                    if txt.startswith("+\\dump_caps"):
                        conn.sendall(b"Caps dump for model: 3073\nModel name:\tIC-7300\nRPRT 0\n")
                    elif txt == "+f":
                        conn.sendall(f"get_freq:\nFrequency: {state['freq_hz']}\nRPRT 0\n".encode("ascii"))
                    elif txt.startswith("+F "):
                        if state["reject_next"]:
                            state["reject_next"] = False
                            conn.sendall(b"set_freq:\nRPRT -1\n")
                        else:
                            state["freq_hz"] = int(txt.split()[1])
                            conn.sendall(b"set_freq:\nRPRT 0\n")
                    else:
                        conn.sendall(b"RPRT 0\n")

    def _serve() -> None:
        srv.settimeout(0.2)
        while not stop.is_set():
            try:
                conn, _ = srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            threading.Thread(target=_handle_client, args=(conn,), daemon=True).start()

    th = threading.Thread(target=_serve, daemon=True)
    th.start()
    ptt = RigctldPtt(host="127.0.0.1", port=port, timeout=1.0)
    try:
        assert ptt.get_dial_freq_hz() == 7_088_000.0
        assert ptt.set_dial_freq_hz(14_115_000.0) is True
        assert state["freq_hz"] == 14_115_000
        assert ptt.get_dial_freq_hz() == 14_115_000.0

        # Watchdog refuses QSY while PTT is keyed.
        wd = PttWatchdog(ptt, max_tx_sec=30.0)
        wd.set_ptt(True)
        try:
            assert wd.set_dial_freq_hz(28_110_000.0) is False
            assert state["freq_hz"] == 14_115_000
        finally:
            wd.set_ptt(False)
        assert wd.set_dial_freq_hz(28_110_000.0) is True
        assert state["freq_hz"] == 28_110_000
    finally:
        stop.set()
        ptt.close()
        srv.close()
        th.join(timeout=1.5)
    print("[PASS] RigctldPtt + PttWatchdog QSY")


def test_flrig_and_cat_poller_qsy() -> None:
    calls: list[float] = []

    class FakeRigApi:
        def set_vfo(self, freq: float) -> None:
            calls.append(float(freq))

    class FakeProxy:
        rig = FakeRigApi()

    flrig = FlrigPtt.__new__(FlrigPtt)
    flrig._poll_proxy = FakeProxy()
    assert flrig.set_dial_freq_hz(10_133_000.0) is True
    assert calls == [10_133_000.0]

    class StubCatPtt(BasePttDriver):
        supports_cat = True

        def __init__(self) -> None:
            self.freq = 7_088_000.0

        def set_ptt(self, on: bool) -> None:
            pass

        def get_dial_freq_hz(self) -> float | None:
            return self.freq

        def set_dial_freq_hz(self, freq_hz: float) -> bool:
            self.freq = float(freq_hz)
            return True

    now = [100.0]
    stub = StubCatPtt()
    poller = CatPoller(stub, interval_sec=1.0, clock=lambda: now[0])
    assert poller.refresh(tx_active=False) == 7_088_000.0
    assert poller.set_freq(14_115_000.0, tx_active=True) is False
    assert poller._freq_hz == 7_088_000.0
    assert poller.set_freq(14_115_000.0, tx_active=False) is True
    assert poller._freq_hz == 14_115_000.0
    assert stub.freq == 14_115_000.0
    print("[PASS] FlrigPtt & CatPoller QSY")


def test_engine_and_api_server_qsy_end_to_end() -> None:
    hub = SimHFChannelHub()
    backend = hub.register("NT7S")
    reset_calls = [0]

    def _reset_busy() -> None:
        reset_calls[0] += 1

    backend.reset_busy_baseline = _reset_busy  # type: ignore[attr-defined]
    engine = OpenHFLinkEngine(callsign="NT7S", backend=backend)
    engine.start()
    srv = L2ApiServer(engine, host="127.0.0.1", port=0)
    srv.start()
    cli = L2ApiClient(host="127.0.0.1", port=srv.bound_port)
    try:
        # 1. Manual QSY via QSY command
        r1 = cli.qsy(7_088_000.0)
        assert r1["ok"] is True and r1["source"] == "manual" and r1["freq_hz"] == 7_088_000.0
        assert engine.get_status()["dial_freq_hz"] == 7_088_000.0

        # 2. Simulated CAT live QSY via SET_FREQ and band string
        backend.simulated_cat_freq_hz = 7_088_000.0
        engine._check_busy_context()
        r2 = cli.send_cmd({"cmd": "QSY", "freq": "20m"})
        assert r2["ok"] is True and r2["source"] == "cat" and r2["freq_hz"] == 14_145_000.0
        assert backend.simulated_cat_freq_hz == 14_145_000.0
        assert reset_calls[0] >= 1, "QSY >= 100 Hz should reset adaptive busy-detector baseline"

        # 3. Refuse QSY during calibration TX
        engine._calibrating_tx = True
        try:
            r3 = cli.qsy(28_110_000.0)
            assert r3["ok"] is False
            assert "calibrating" in r3["error"].lower() or "transmitting" in r3["error"].lower()
            assert backend.simulated_cat_freq_hz == 14_145_000.0
        finally:
            engine._calibrating_tx = False

        # 4. Reject out-of-range frequency
        r4 = cli.send_cmd({"cmd": "QSY", "freq_hz": 50_000.0})
        assert r4["ok"] is False
    finally:
        cli.close()
        srv.stop()
        engine.stop()
    print("[PASS] Engine + L2ApiServer QSY end-to-end")


def main() -> int:
    test_parse_freq_input_hz()
    test_civ_and_kenwood_wire_encoding()
    test_civ_ptt_set_dial_freq()
    test_kenwood_ptt_set_dial_freq()
    test_rigctld_ptt_set_dial_freq()
    test_flrig_and_cat_poller_qsy()
    test_engine_and_api_server_qsy_end_to_end()
    print("\nALL CAT QSY TESTS PASSED")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())


def test_80m_band_preset_is_3581_below_winlink_acds() -> None:
    """fix11: 80 m calling dial is 3.581 MHz (docs/08 section 6), not 3.585 MHz (Winlink ACDS 3.585-3.600)."""
    from open_hf_l2.rig_io import BAND_CALLING_FREQS_HZ
    from open_hf_l2.regulatory import ACDS_WIDE_HF_SEGMENTS_HZ

    assert BAND_CALLING_FREQS_HZ["80m"] == 3_581_000.0
    assert parse_freq_input_hz("80m") == 3_581_000.0
    lo, hi = next(seg for seg in ACDS_WIDE_HF_SEGMENTS_HZ if seg[0] == 3_585_000.0)
    # The signal occupies about dial+0.25 to dial+2.75 kHz; keep all of it below the ACDS segment.
    assert BAND_CALLING_FREQS_HZ["80m"] + 2_750.0 < lo
