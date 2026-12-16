"""Held transmissions must expire, be cancelable, clear on stop, and respect operator TX Hold."""

from __future__ import annotations

import sys
import time
from pathlib import Path

_ROOT = Path(__file__).resolve().parents[2]
for _p in (_ROOT / "modem", _ROOT / "bench", _ROOT / "sim"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_l2.frames import StreamID  # noqa: E402
from open_hf_l2.link_engine import OpenHFLinkEngine  # noqa: E402
from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub  # noqa: E402


class _Logger:
    def __init__(self) -> None:
        self.events: list[tuple[str, dict]] = []

    def log_event(self, kind: str, **fields) -> None:
        self.events.append((kind, fields))


def _engine(**kw):
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=20.0), seed=4)
    eng = OpenHFLinkEngine("N0CALL", hub.register("N0CALL"), initial_gear="G4", **kw)
    log = _Logger()
    eng.logger = log
    return eng, log


def _queue(eng, text=b"hello"):
    return eng.send_datagram("CQ", text, stream_id=int(StreamID.CHAT))


def _states(log, seq):
    return [f["state"] for k, f in log.events if k == "tx_item" and f["seq"] == seq]


def test_busy_held_item_expires_after_timeout() -> None:
    eng, log = _engine(tx_expire_sec=30.0)
    seq = _queue(eng)
    eng._service_tx_queue(100.0, busy_held=True)
    assert eng.tx_queue_status()["tx_pending"][0]["state"] == "waiting"
    eng._service_tx_queue(129.0, busy_held=True)
    assert len(eng._pending_dgrams_tx) == 1
    eng._service_tx_queue(130.5, busy_held=False)  # BUSY cleared after the timeout: must not be sent
    assert eng._pending_dgrams_tx == []
    assert "expired" in _states(log, seq)


def test_a_dropped_item_is_traced_exactly_once() -> None:
    eng, _ = _engine(tx_expire_sec=30.0)
    traces: list[str] = []
    eng.on_trace = traces.append
    seq = _queue(eng)
    eng._service_tx_queue(100.0, busy_held=True)
    eng._service_tx_queue(131.0, busy_held=True)  # held past the expiry: dropped
    drops = [t for t in traces if t.startswith("[TX QUEUE]") and "EXPIRED" in t.upper()]
    assert len(drops) == 1 and f"seq={seq}" in drops[0], traces


def test_zero_timeout_is_opt_in_never_expires() -> None:
    eng, _ = _engine(tx_expire_sec=0.0)
    _queue(eng)
    eng._service_tx_queue(0.0, busy_held=True)
    eng._service_tx_queue(10_000.0, busy_held=True)
    assert len(eng._pending_dgrams_tx) == 1


def test_cancel_one_and_cancel_all() -> None:
    eng, log = _engine()
    a = _queue(eng, b"a")
    b = _queue(eng, b"b")
    assert eng.cancel_pending_tx(a) == 1
    assert [d.frame.seq for d in eng._pending_dgrams_tx] == [b]
    assert eng.cancel_pending_tx(None) == 1
    assert eng._pending_dgrams_tx == []
    assert _states(log, a)[-1] == "canceled" and _states(log, b)[-1] == "canceled"


def test_stop_clears_queue() -> None:
    eng, log = _engine()
    seq = _queue(eng)
    eng.stop()
    assert eng._pending_dgrams_tx == []
    assert _states(log, seq)[-1] == "canceled"


def test_override_off_and_frequency_change_drop_held_items() -> None:
    eng, log = _engine()
    seq = _queue(eng)
    eng.ignore_busy = True
    eng._service_tx_queue(10.0, busy_held=True)
    eng.ignore_busy = False  # operator turned the override off
    eng._service_tx_queue(11.0, busy_held=True)
    assert eng._pending_dgrams_tx == []
    assert _states(log, seq)[-1] == "canceled"

    eng, log = _engine()
    seq = _queue(eng)
    eng.backend._manual_freq_hz = 7_074_000.0
    eng._service_tx_queue(10.0, busy_held=True)
    eng.backend._manual_freq_hz = 7_088_000.0  # QSY
    eng._service_tx_queue(11.0, busy_held=True)
    assert eng._pending_dgrams_tx == []
    assert _states(log, seq)[-1] == "canceled"


def test_tx_hold_keeps_items_pending_until_expiry() -> None:
    eng, log = _engine(tx_expire_sec=30.0)
    seq = _queue(eng)
    assert eng.set_tx_hold(True) is True
    eng._service_tx_queue(0.0, busy_held=False)
    st = eng.tx_queue_status()
    assert st["tx_hold"] is True and st["tx_pending"][0]["reason"] == "TX Hold"
    eng._service_tx_queue(31.0, busy_held=False)
    assert eng._pending_dgrams_tx == []
    assert _states(log, seq)[-1] == "expired"
    assert ("tx_hold", {"enabled": True}) in log.events


def test_tx_hold_aborts_burst_in_progress_and_drops_ptt() -> None:
    eng, log = _engine()
    calls: list[str] = []
    eng.backend.abort_tx = lambda: calls.append("abort")
    eng.backend.is_tx_active = lambda: True
    eng.set_tx_hold(True)
    assert calls == ["abort"]
    eng.set_tx_hold(False)
    assert calls == ["abort"]
    assert [f["enabled"] for k, f in log.events if k == "tx_hold"] == [True, False]


def test_tx_hold_gates_scheduler_before_control_drain() -> None:
    import inspect

    src = inspect.getsource(OpenHFLinkEngine._run_tick)
    assert src.index("if self.tx_hold") < src.index("3. Drain immediate control frames")


def test_sounddevice_backend_abort_stops_playback_and_unkeys_immediately() -> None:
    import queue as _q
    import threading

    import numpy as np

    from open_hf_l2 import rig_io

    events: list[tuple[str, float]] = []
    clock = time.monotonic

    class SD:
        def __init__(self):
            self.stopped = threading.Event()

        def play(self, *_a, blocking=True, **_k):
            events.append(("play", clock()))
            if blocking:
                self.wait()

        def wait(self):
            # Block like a long burst until sd.stop() is called (python-sounddevice semantics).
            self.stopped.wait(5.0)
            events.append(("play_end", clock()))

        def stop(self):
            events.append(("sd.stop", clock()))
            self.stopped.set()

    class PTT:
        def set_ptt(self, on):
            events.append(("ptt_on" if on else "ptt_off", clock()))
            return True

    class Det:
        def reset(self):
            pass

    b = rig_io.SoundDeviceBackend.__new__(rig_io.SoundDeviceBackend)
    b._sd = SD()
    b.ptt = PTT()
    b._tx_abort = threading.Event()
    b._tx_active = threading.Event()
    b._detector = Det()
    b.on_audio_tap = None
    b.tx_gain = 1.0
    b.output_device = None
    b.ptt_lead_ms = 0.0
    b.ptt_tail_ms = 500.0
    b._raw_rx_q = _q.Queue()
    iq = np.zeros(4800, dtype=np.complex64)
    th = threading.Thread(target=b.transmit, args=(iq, np.zeros(4800, dtype=np.float32)))
    th.start()
    time.sleep(0.2)
    t_abort = clock()
    b.abort_tx()
    th.join(3.0)
    names = [e for e, _ in events]
    assert names.index("ptt_on") < names.index("play") < names.index("sd.stop") < names.index("ptt_off")
    t_off = [t for e, t in events if e == "ptt_off"][0]
    # PTT drops right after the abort, not after the 500 ms tail delay.
    assert t_off - t_abort < 0.3, t_off - t_abort


def test_restart_starts_with_empty_queue_and_hold_off() -> None:
    eng, _ = _engine()
    _queue(eng)
    eng.set_tx_hold(True)
    eng.stop()
    fresh, _ = _engine()
    st = fresh.tx_queue_status()
    assert st["tx_pending"] == [] and st["tx_hold"] is False


def test_per_item_states_logged_in_order() -> None:
    eng, log = _engine()
    seq = _queue(eng)
    eng._service_tx_queue(0.0, busy_held=True)
    eng.cancel_pending_tx(seq)
    assert _states(log, seq) == ["queued", "waiting", "canceled"]


def test_sounddevice_ptt_exception_always_clears_tx_active() -> None:
    import queue as _q
    import threading

    import numpy as np
    import pytest

    from open_hf_l2 import rig_io

    class DeadRigctldPtt:
        def set_ptt(self, _on: bool) -> bool:
            raise ConnectionRefusedError("rigctld offline")

    resets = 0

    class Det:
        def reset(self) -> None:
            nonlocal resets
            resets += 1

    class SD:
        def play(self, *_a, **_k) -> None:
            raise AssertionError("must not play audio when PTT key-up raised")

        def stop(self) -> None:
            pass

    b = rig_io.SoundDeviceBackend.__new__(rig_io.SoundDeviceBackend)
    b._sd = SD()
    b.ptt = DeadRigctldPtt()
    b._tx_abort = threading.Event()
    b._tx_active = threading.Event()
    b._detector = Det()
    b.on_audio_tap = None
    b.tx_gain = 1.0
    b.output_device = None
    b.ptt_lead_ms = 0.0
    b.ptt_tail_ms = 0.0
    b._raw_rx_q = _q.Queue()
    b._raw_rx_q.put(np.zeros(16))

    with pytest.raises(ConnectionRefusedError):
        b.transmit(np.zeros(480, dtype=np.complex64), np.zeros(480, dtype=np.float32))
    assert not b.is_tx_active(), "_tx_active stayed stuck True after PTT error"
    assert b._raw_rx_q.empty()
    assert resets >= 2

    with pytest.raises(ConnectionRefusedError):
        b.test_ptt(200)
    assert not b.is_tx_active(), "_tx_active stayed stuck True after test_ptt error"


def test_sounddevice_inhibit_and_pre_ptt_abort_never_pulse_ptt() -> None:
    import queue as _q
    import threading

    import numpy as np

    from open_hf_l2 import rig_io

    ptt_calls: list[bool] = []

    class PTT:
        def set_ptt(self, on: bool) -> bool:
            ptt_calls.append(bool(on))
            return True

    on_reset: list = []

    class Det:
        def reset(self) -> None:
            for fn in on_reset:
                fn()

    class SD:
        def play(self, *_a, **_k) -> None:
            raise AssertionError("must not play when inhibited/aborted")

        def stop(self) -> None:
            pass

    b = rig_io.SoundDeviceBackend.__new__(rig_io.SoundDeviceBackend)
    b._sd = SD()
    b.ptt = PTT()
    b._tx_abort = threading.Event()
    b._tx_active = threading.Event()
    b._detector = Det()
    b.on_audio_tap = None
    b.tx_gain = 1.0
    b.output_device = None
    b.ptt_lead_ms = 500.0
    b.ptt_tail_ms = 500.0
    b._raw_rx_q = _q.Queue()

    # Case 1: TX Hold inhibit engaged before transmit() starts (even before _tx_abort.clear()).
    b.set_tx_inhibit(True)
    b.transmit(np.zeros(480, dtype=np.complex64), np.zeros(480, dtype=np.float32))
    assert ptt_calls == []
    assert b.was_tx_aborted() is True
    assert b.test_ptt(200) is False
    assert ptt_calls == []

    # Case 2: abort_tx() races between _tx_active.set() and set_ptt(True) (during audio prep).
    # (The TX audio tap now fires after keying, per beta.2 meter pacing, so the race is injected
    # from the detector reset that runs during prep.)
    b.set_tx_inhibit(False)
    on_reset.append(lambda: b.abort_tx() if b.is_tx_active() else None)
    b.transmit(np.zeros(480, dtype=np.complex64), np.zeros(480, dtype=np.float32))
    assert True not in ptt_calls, f"PTT keyed after abort_tx: {ptt_calls}"
    assert b.was_tx_aborted() is True
    assert not b.is_tx_active()


def test_ptt_watchdog_and_rigctld_unkey_on_close_and_retry_unkey() -> None:
    import socket
    import threading

    from open_hf_l2.rig_io import BasePttDriver, PttWatchdog, RigctldPtt

    # 1. PttWatchdog.close() forces PTT OFF if currently keyed, no-op if idle.
    log: list[bool] = []

    class RecPtt(BasePttDriver):
        def set_ptt(self, on: bool) -> bool:
            log.append(bool(on))
            return True

    wd_idle = PttWatchdog(RecPtt(), max_tx_sec=10.0)
    wd_idle.close()
    assert log == []

    wd_keyed = PttWatchdog(RecPtt(), max_tx_sec=10.0)
    wd_keyed.set_ptt(True)
    wd_keyed.close()
    assert log == [True, False]

    # 2. RigctldPtt retries T 0 on transient error and sends T 0 on close() if still keyed.
    cmds: list[bytes] = []
    fail_first_off = True
    srv = socket.socket()
    srv.bind(("127.0.0.1", 0))
    srv.listen(8)
    port = srv.getsockname()[1]
    stop_srv = threading.Event()

    def run_srv() -> None:
        nonlocal fail_first_off
        srv.settimeout(0.1)
        while not stop_srv.is_set():
            try:
                c, _ = srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with c:
                data = c.recv(64)
                cmds.append(data)
                if data.startswith(b"T 0") and fail_first_off:
                    fail_first_off = False
                    c.sendall(b"RPRT -5\n")
                else:
                    c.sendall(b"RPRT 0\n")

    th = threading.Thread(target=run_srv, daemon=True)
    th.start()
    try:
        ptt = RigctldPtt("127.0.0.1", port, timeout=0.5)
        assert ptt.set_ptt(True) is True
        assert ptt.set_ptt(False) is True  # first T 0 returns RPRT -5, retry returns RPRT 0
        assert cmds.count(b"T 0\n") == 2

        cmds.clear()
        assert ptt.set_ptt(True) is True
        ptt.close()  # still keyed -> close() must send T 0
        assert b"T 0\n" in cmds
    finally:
        stop_srv.set()
        srv.close()
        th.join(1.0)


def test_send_beacon_now_succeeds_cancels_by_kind_and_aborts_without_sent() -> None:
    # 1. Clear channel: send_beacon_now must not raise TypeError and must record queued -> sending -> sent.
    eng, log = _engine()
    eng.backend.set_manual_freq_hz(14_078_000.0)
    eng.start()
    try:
        bseq = eng.send_beacon_now(grid="EM12", pwr_dbm=37)
        deadline = time.monotonic() + 8.0
        while eng.frames_tx == 0 and time.monotonic() < deadline:
            time.sleep(0.05)
        assert eng.frames_tx == 1
        bcn_states = [
            f["state"] for k, f in log.events if k == "tx_item" and f["item_kind"] == "BEACON" and f["seq"] == bseq
        ]
        assert bcn_states == ["queued", "sending", "sent"]
    finally:
        eng.stop()

    # 2. Held beacon can be canceled individually by seq + kind without touching same-seq DGRAM.
    eng2, _ = _engine()
    eng2.backend.forced_rx_active = True
    dseq = eng2.send_datagram("CQ", b"keep me", seq=1, stream_id=int(StreamID.CHAT))
    bseq2 = eng2.send_beacon_now(grid="EM12", pwr_dbm=37)
    assert dseq == 1 and bseq2 == 1
    assert eng2.cancel_pending_tx(1, kind="BEACON") == 1
    assert eng2._pending_beacons_tx == []
    assert [d.frame.seq for d in eng2._pending_dgrams_tx] == [1]

    # 3. Beacon aborted mid-burst by TX Hold must record 'canceled', never 'sent'.
    import threading

    eng3, log3 = _engine()
    eng3.backend.set_manual_freq_hz(14_078_000.0)
    in_tx = threading.Event()
    aborted_ev = threading.Event()

    def slow_tx(_iq, _usb) -> None:
        in_tx.set()
        aborted_ev.wait(timeout=3.0)

    eng3.backend.transmit = slow_tx
    eng3.backend.is_tx_active = lambda: in_tx.is_set() and not aborted_ev.is_set()
    eng3.backend.abort_tx = aborted_ev.set
    eng3.backend.was_tx_aborted = aborted_ev.is_set
    eng3.start()
    try:
        bseq3 = eng3.send_beacon_now(grid="EM12", pwr_dbm=37)
        assert in_tx.wait(timeout=3.0)
        eng3.set_tx_hold(True)
        deadline = time.monotonic() + 3.0
        while time.monotonic() < deadline:
            st = [
                f["state"]
                for k, f in log3.events
                if k == "tx_item" and f["item_kind"] == "BEACON" and f["seq"] == bseq3
            ]
            if st and st[-1] in ("canceled", "sent", "failed"):
                break
            time.sleep(0.02)
        st = [f["state"] for k, f in log3.events if k == "tx_item" and f["item_kind"] == "BEACON" and f["seq"] == bseq3]
        assert st == ["queued", "sending", "canceled"]
    finally:
        eng3.stop()


def test_held_control_frames_expire_drop_on_qsy_and_never_queue_under_tx_hold() -> None:
    import numpy as np

    from open_hf_l2.callsign import CallsignAddress
    from open_hf_l2.frames import FrameType, L2Frame, make_flags, pack_l2_frame
    from open_hf_l2.phy_bridge import HARQPhyModem
    from open_hf_l2.rig_io import RxBurstPacket

    phy = HARQPhyModem()
    pad = np.zeros(4800, dtype=np.complex128)

    def inject_rx(eng: OpenHFLinkEngine, frame: L2Frame) -> None:
        tx = phy.encode_harq_burst(
            pack_l2_frame(frame), gear_id="G1", callsign=frame.src.callsign, seq_num=frame.seq, rv=0
        )
        sig = np.concatenate([pad, tx.baseband_iq, pad])
        eng._handle_rx_packet(RxBurstPacket(sig, True, 19200.0, time.monotonic(), 1500.0, "wide"))

    # 1. Under TX Hold, inbound ACK_REQ datagram and inbound CONNECT must not queue SACK / CONN_ACK or enter CONNECTED.
    eng, _ = _engine(tx_expire_sec=10.0)
    eng.backend.set_manual_freq_hz(14_115_000.0)
    eng.set_tx_hold(True)
    inject_rx(
        eng,
        L2Frame(
            ftype=FrameType.DGRAM,
            src=CallsignAddress("K5PO"),
            dst=CallsignAddress("N0CALL"),
            seq=7,
            stream_id=int(StreamID.QSO),
            flags=make_flags(ack_req=True),
            payload=b"QSO",
        ),
    )
    inject_rx(
        eng,
        L2Frame(
            ftype=FrameType.CONNECT,
            src=CallsignAddress("K5PO"),
            dst=CallsignAddress("N0CALL"),
            seq=8,
            session_id=0x1234,
            flags=make_flags(eot_id=True),
            meta={"comp": ["zlib"], "caps": []},
        ),
    )
    assert eng._pending_control_tx == []
    assert eng.state == "IDLE"

    # 2. Directed ACK_REQ datagram received while BUSY queues CTRL/SACK, holds on LBT, and expires after timeout.
    eng2, log2 = _engine(tx_expire_sec=5.0)
    eng2.backend.set_manual_freq_hz(14_115_000.0)
    eng2.backend.forced_rx_active = True
    inject_rx(
        eng2,
        L2Frame(
            ftype=FrameType.DGRAM,
            src=CallsignAddress("K5PO"),
            dst=CallsignAddress("N0CALL"),
            seq=9,
            stream_id=int(StreamID.QSO),
            flags=make_flags(ack_req=True),
            payload=b"QSO",
        ),
    )
    assert len(eng2._pending_control_tx) == 1
    assert eng2.tx_queue_status()["tx_pending"][0]["kind"] == "CTRL/SACK"
    eng2._service_tx_queue(100.0, busy_held=True)
    eng2._service_tx_queue(105.5, busy_held=False)
    assert eng2._pending_control_tx == []
    assert any(k == "tx_item" and f["item_kind"] == "CTRL/SACK" and f["state"] == "expired" for k, f in log2.events)

    # 3. Held CTRL/ID_FRAME drops on QSY >= 100 Hz.
    eng3, log3 = _engine(tx_expire_sec=30.0)
    eng3.backend.set_manual_freq_hz(14_115_000.0)
    eng3.send_station_id()
    assert len(eng3._pending_control_tx) == 1
    eng3.backend.set_manual_freq_hz(14_115_250.0)
    eng3._service_tx_queue(10.0, busy_held=False)
    assert eng3._pending_control_tx == []
    assert any(k == "tx_item" and f["item_kind"] == "CTRL/ID_FRAME" and f["state"] == "canceled" for k, f in log3.events)


def test_mid_encode_races_and_stop_abort_active_burst() -> None:
    import threading

    # 1. Cancel, QSY, or TX Hold during encode_harq_burst must prevent backend.transmit from firing.
    for action in ("tx_hold", "cancel", "qsy"):
        eng, log = _engine()
        eng.backend.set_manual_freq_hz(14_115_000.0)
        tx_calls = 0

        def count_tx(_iq, _usb) -> None:
            nonlocal tx_calls
            tx_calls += 1

        eng.backend.transmit = count_tx
        seq = _queue(eng, b"race test")
        real_encode = eng.phy.encode_harq_burst

        def hooked_encode(*args, _eng=eng, _seq=seq, _action=action, _real=real_encode, **kwargs):
            res = _real(*args, **kwargs)
            if _action == "tx_hold":
                _eng.set_tx_hold(True)
            elif _action == "cancel":
                _eng.cancel_pending_tx(_seq)
            elif _action == "qsy":
                _eng.backend.set_manual_freq_hz(14_120_000.0)
            return res

        eng.phy.encode_harq_burst = hooked_encode
        eng._run_tick()
        assert tx_calls == 0, f"backend.transmit called despite {action} during encode"
        if action in ("cancel", "qsy"):
            assert _states(log, seq)[-1] == "canceled"
        else:
            assert len(eng._pending_dgrams_tx) == 1  # held by TX Hold without keying

    # 2. engine.stop() during an active burst calls abort_tx() immediately and exits quickly.
    eng_s, log_s = _engine()
    eng_s.backend.set_manual_freq_hz(14_115_000.0)
    in_tx = threading.Event()
    aborted = threading.Event()

    def long_tx(_iq, _usb) -> None:
        in_tx.set()
        aborted.wait(timeout=5.0)

    eng_s.backend.transmit = long_tx
    eng_s.backend.is_tx_active = lambda: in_tx.is_set() and not aborted.is_set()
    eng_s.backend.abort_tx = aborted.set
    eng_s.backend.was_tx_aborted = aborted.is_set
    seq_s = _queue(eng_s, b"stop mid burst")
    eng_s.start()
    assert in_tx.wait(timeout=3.0)
    t0 = time.monotonic()
    eng_s.stop()
    assert aborted.is_set()
    assert (time.monotonic() - t0) < 1.0
    assert _states(log_s, seq_s)[-1] == "canceled"


def test_api_watch_past_200_history_and_tx_hold_blocks_ptt_test_and_calibrate() -> None:
    from open_hf_l2.api_server import L2ApiClient, L2ApiServer

    eng, _ = _engine()
    eng.backend.set_manual_freq_hz(14_115_000.0)
    # Fill _tx_history to its 200-entry cap so len(_tx_history) stays constant at 200.
    for i in range(205):
        eng._record_tx_item("sent", kind="DGRAM/CHAT", seq=i + 1, gear="G1", size=4)
    assert len(eng._tx_history) == 200

    abort_calls: list[str] = []
    eng.backend.abort_tx = lambda: abort_calls.append("abort")

    api = L2ApiServer(eng, host="127.0.0.1", port=0)
    api.start()
    cli = L2ApiClient("127.0.0.1", api.bound_port)
    eng.start()
    try:
        # With TX Hold ON, PTT_TEST and CALIBRATE_TX must be rejected, while CALIBRATE_TX stop calls abort_tx().
        assert cli.send_cmd({"cmd": "SET_TX_HOLD", "enabled": True})["ok"] is True
        r_ptt = cli.send_cmd({"cmd": "PTT_TEST", "duration_ms": 200})
        assert r_ptt["ok"] is False and "TX Hold" in r_ptt["error"]
        r_cal = cli.send_cmd({"cmd": "CALIBRATE_TX", "mode": "burst_g4"})
        assert r_cal["ok"] is False and "TX Hold" in r_cal["error"]
        r_stop = cli.send_cmd({"cmd": "CALIBRATE_TX", "mode": "stop"})
        assert r_stop["ok"] is True and abort_calls == ["abort"]

        # Clear TX Hold and send a datagram: watch loop must still push LINK_STATUS with 'sent' past 200 history items.
        assert cli.send_cmd({"cmd": "SET_TX_HOLD", "enabled": False})["ok"] is True
        r_dg = cli.send_dgram("CQ", b"201st", gear="G4", stream_id=int(StreamID.CHAT))
        seq = r_dg["seq"]
        got_sent = False
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline and not got_sent:
            while not cli.events.empty():
                ev = cli.events.get_nowait()
                if ev.get("event") == "LINK_STATUS":
                    hist = ev.get("tx_history") or []
                    if any(h.get("seq") == seq and h.get("state") == "sent" for h in hist):
                        got_sent = True
                        break
            time.sleep(0.05)
        assert got_sent, "L2ApiServer failed to broadcast sent tx_history update after 200-entry cap"
    finally:
        cli.close()
        eng.stop()
        api.stop()




def _fake_sd_backend():
    import queue as _q
    import threading

    from open_hf_l2 import rig_io

    class PTT:
        def __init__(self):
            self.calls = []

        def set_ptt(self, on):
            self.calls.append(bool(on))
            return True

    class SD:
        def play(self, *_a, **_k):
            raise AssertionError("playback must not start after modem stop")

        def stop(self):
            pass

    class Det:
        def reset(self):
            pass

    b = rig_io.SoundDeviceBackend.__new__(rig_io.SoundDeviceBackend)
    b._sd = SD()
    b.ptt = PTT()
    b._tx_abort = threading.Event()
    b._tx_active = threading.Event()
    b._tx_lock = threading.Lock()
    b._detector = Det()
    b.on_audio_tap = None
    b.tx_gain = 1.0
    b.output_device = None
    b.ptt_lead_ms = 0.0
    b.ptt_tail_ms = 0.0
    b._raw_rx_q = _q.Queue()
    return b


def test_modem_stop_before_transmit_starts_never_keys() -> None:
    import numpy as np

    eng, _ = _engine()
    b = _fake_sd_backend()
    eng.backend = b
    eng.stop()  # no burst active yet
    b.transmit(np.zeros(480, dtype=np.complex64), np.zeros(480, dtype=np.float32))
    assert True not in b.ptt.calls
    assert b.was_tx_aborted()


# --- Auto-expire is optional: the default is "never expire" ---------------------------------------------------------


def test_default_engine_never_expires_a_held_message() -> None:
    eng, log = _engine()  # no tx_expire_sec given
    assert eng.tx_expire_sec == 0.0
    seq = _queue(eng)
    eng._service_tx_queue(0.0, busy_held=True)
    eng._service_tx_queue(600.0, busy_held=True)  # ten minutes of BUSY
    assert len(eng._pending_dgrams_tx) == 1
    item = eng.tx_queue_status()["tx_pending"][0]
    assert item["state"] == "waiting" and item["expires_in_sec"] is None and item["held_sec"] >= 599.0
    assert "expired" not in _states(log, seq)
    eng._service_tx_queue(601.0, busy_held=False)  # channel clears: still pending, free to go out (not dropped)
    assert len(eng._pending_dgrams_tx) == 1


def test_blank_zero_negative_and_junk_expiry_all_mean_never() -> None:
    for value in (0, 0.0, -5, None, "", "abc", float("nan"), float("inf")):
        eng, _ = _engine(tx_expire_sec=value)  # type: ignore[arg-type]
        assert eng.tx_expire_sec == 0.0, value
        _queue(eng)
        eng._service_tx_queue(0.0, busy_held=True)
        eng._service_tx_queue(100_000.0, busy_held=True)
        assert len(eng._pending_dgrams_tx) == 1, value


def test_set_expiry_still_expires_and_shows_countdown() -> None:
    eng, log = _engine(tx_expire_sec=45.0)
    seq = _queue(eng)
    t0 = time.monotonic() - 10.0  # the item has been waiting about 10 s
    eng._service_tx_queue(t0, busy_held=True)
    status = eng.tx_queue_status()
    assert status["tx_expire_sec"] == 45.0
    assert 30.0 < status["tx_pending"][0]["expires_in_sec"] <= 45.0
    eng._service_tx_queue(t0 + 44.0, busy_held=True)
    assert len(eng._pending_dgrams_tx) == 1
    eng._service_tx_queue(t0 + 46.0, busy_held=True)
    assert eng._pending_dgrams_tx == []
    assert _states(log, seq)[-1] == "expired"


def test_tx_item_events_record_the_expiry_setting_in_use() -> None:
    eng, log = _engine()
    seq = _queue(eng)
    eng._service_tx_queue(0.0, busy_held=True)
    eng.cancel_pending_tx(seq=seq)
    items = [f for k, f in log.events if k == "tx_item" and f["seq"] == seq]
    assert items and all(f["expire_sec"] is None for f in items)
    assert eng.tx_queue_status()["tx_expire_sec"] is None

    eng2, log2 = _engine(tx_expire_sec=20.0)
    seq2 = _queue(eng2)
    eng2._service_tx_queue(0.0, busy_held=True)
    eng2._service_tx_queue(21.0, busy_held=True)
    items2 = [f for k, f in log2.events if k == "tx_item" and f["seq"] == seq2]
    assert items2 and all(f["expire_sec"] == 20.0 for f in items2)
    assert items2[-1]["state"] == "expired"


def test_no_expiry_does_not_weaken_the_other_stale_guards() -> None:
    eng, log = _engine()  # never expire
    seq = _queue(eng)
    eng.backend._manual_freq_hz = 7_074_000.0
    eng._service_tx_queue(0.0, busy_held=True)
    eng.backend._manual_freq_hz = 7_088_000.0  # QSY of 100 Hz or more still drops it
    eng._service_tx_queue(1.0, busy_held=True)
    assert eng._pending_dgrams_tx == []
    assert _states(log, seq)[-1] == "canceled"

    # Cancel All still works with no expiry set.
    _queue(eng, b"second")
    _queue(eng, b"third")
    eng._service_tx_queue(2.0, busy_held=True)
    assert eng.cancel_pending_tx() == 2
    assert eng._pending_dgrams_tx == []

    # TX Hold keeps an item pending (never expiring) and it only leaves via cancel.
    _queue(eng, b"fourth")
    eng.set_tx_hold(True)
    eng._service_tx_queue(3.0, busy_held=False)
    eng._service_tx_queue(50_000.0, busy_held=False)
    assert len(eng._pending_dgrams_tx) == 1
    assert eng.tx_queue_status()["tx_pending"][0]["reason"] == "TX Hold"
    assert eng.cancel_pending_tx() == 1


def test_daemon_cli_expiry_default_and_flags() -> None:
    from open_hf_l2.cli import build_daemon_parser

    p = build_daemon_parser()
    assert p.parse_args([]).tx_expire_sec == 0.0
    assert p.parse_args(["--tx-expire-sec", "90"]).tx_expire_sec == 90.0
    assert p.parse_args(["--busy-hold-timeout", "45"]).tx_expire_sec == 45.0


# --- Review fixes for #20 (PR 3): § 97.119 ID timer, counters, stop latch, abort races --------------------------------


def _id_frame(eng):
    from open_hf_l2.frames import FrameType, L2Frame, make_flags

    return L2Frame(
        ftype=FrameType.ID_FRAME,
        src=eng.local_addr,
        dst=eng.local_addr,
        seq=eng._alloc_seq(),
        session_id=0,
        flags=make_flags(eot_id=True),
        meta={"id": "DE N0CALL"},
    )


def test_dropped_id_frame_keeps_id_timer_armed_and_retries() -> None:
    from open_hf_l2 import link_engine as le

    eng, _ = _engine()
    eng.id_tracker.record_tx(now=0.0)  # we have transmitted: ID owed
    assert eng.id_tracker.tx_since_last_id
    eng._queue_control_tx(_id_frame(eng), eng.control_gear, 1500.0)
    item = eng._pending_control_tx[0]
    eng._pending_control_tx.remove(item)
    eng._drop_pending_item(item, "canceled", "frequency changed", 1000.0)
    assert eng.id_tracker.tx_since_last_id, "a dropped ID must not disarm the 10-minute ID"
    assert eng._id_retry_after >= 1000.0 + le.ID_DROP_RETRY_SEC


class _AcctBackend:
    def __init__(self, aborted: bool, keyed: bool) -> None:
        self._a, self._k = aborted, keyed

    def was_tx_aborted(self) -> bool:
        return self._a

    def was_tx_keyed(self) -> bool:
        return self._k


def test_counters_and_id_only_for_bursts_that_went_out() -> None:
    eng, _ = _engine()
    base = eng.frames_tx
    # Inhibited / aborted before PTT: nothing went out, nothing is recorded.
    eng.backend = _AcctBackend(aborted=True, keyed=False)
    assert eng._account_tx(explicit_id=True) is True
    assert eng.frames_tx == base and eng.id_tracker.last_tx_monotonic is None and eng.id_tracker.id_count == 0
    # Aborted after PTT keyed: RF may have gone out, so the ID clock is armed, but no frame/ID credit.
    eng.backend = _AcctBackend(aborted=True, keyed=True)
    assert eng._account_tx(explicit_id=True) is True
    assert eng.frames_tx == base and eng.id_tracker.tx_since_last_id and eng.id_tracker.id_count == 0
    # Completed burst with an explicit ID: counted and credited.
    eng.backend = _AcctBackend(aborted=False, keyed=True)
    assert eng._account_tx(explicit_id=True) is False
    assert eng.frames_tx == base + 1 and eng.id_tracker.id_count == 1 and not eng.id_tracker.tx_since_last_id


def test_disconnect_held_by_busy_is_bounded_even_without_auto_expire() -> None:
    from open_hf_l2 import link_engine as le
    from open_hf_l2.callsign import CallsignAddress

    eng, _ = _engine()  # tx_expire_sec = 0 (never)
    # 1. Connecting disconnect stays LBT-gated and expires at DISCONNECT_MAX_HOLD_SEC (5 s)
    eng.peer_addr = CallsignAddress.parse("K5PO")
    eng.state = "CONNECTING"
    eng.disconnect()
    assert eng.state == "DISCONNECTING"
    assert eng._pending_control_tx[0].session_bound is False
    eng._service_tx_queue(0.0, busy_held=True)
    eng._service_tx_queue(le.DISCONNECT_MAX_HOLD_SEC - 1.0, busy_held=True)
    assert eng.state == "DISCONNECTING" and len(eng._pending_control_tx) == 1
    eng._service_tx_queue(le.DISCONNECT_MAX_HOLD_SEC + 0.5, busy_held=True)
    assert eng.state == "IDLE" and eng._pending_control_tx == []

    # 2. Connected disconnect is session_bound (bypasses passive passband BUSY) but if held by
    #    an active incoming OHF burst, it still expires at DISCONNECT_MAX_HOLD_SEC.
    eng.peer_addr = CallsignAddress.parse("K5PO")
    eng.state = "CONNECTED"
    eng.backend.forced_burst_active = True
    eng.disconnect()
    assert eng.state == "DISCONNECTING"
    assert eng._pending_control_tx[0].session_bound is True
    eng._service_tx_queue(10.0, busy_held=True)
    eng._service_tx_queue(10.0 + le.DISCONNECT_MAX_HOLD_SEC - 1.0, busy_held=True)
    assert eng.state == "DISCONNECTING" and len(eng._pending_control_tx) == 1
    eng._service_tx_queue(10.0 + le.DISCONNECT_MAX_HOLD_SEC + 0.5, busy_held=True)
    assert eng.state == "IDLE" and eng._pending_control_tx == []


def test_tx_hold_mid_encode_keeps_control_frame_queued() -> None:
    from open_hf_l2.callsign import CallsignAddress

    eng, _ = _engine()
    eng.peer_addr = CallsignAddress.parse("K5PO")
    eng.state = "CONNECTED"
    eng.disconnect()
    frame = eng._pending_control_tx[0]

    def fake_wire(*_a, pre_tx_gate=None, **_k):
        assert pre_tx_gate is not None and pre_tx_gate()  # gate takes the frame...
        eng.tx_hold = True  # ...then the operator hits TX Hold during encode
        return False

    eng._transmit_wire = fake_wire
    eng._run_tick()
    assert eng._pending_control_tx and eng._pending_control_tx[0] is frame, "held frame must stay queued"
    assert eng.state == "DISCONNECTING"


def test_start_lifts_stop_latch_for_in_process_restart() -> None:
    eng, _ = _engine()
    eng.start()
    eng.stop()
    assert eng.backend._tx_stopped
    eng.start()
    try:
        assert not eng.backend._tx_stopped
    finally:
        eng.stop()


def test_sim_backend_abort_flag_resets_on_next_burst() -> None:
    import numpy as np

    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=20.0), seed=4)
    b = hub.register("N0CALL")
    b.abort_tx()
    assert b.was_tx_aborted()
    b.transmit(np.zeros(480, dtype=np.complex64), np.zeros(480, dtype=np.float32))
    assert not b.was_tx_aborted() and b.was_tx_keyed()


def test_sounddevice_abort_right_before_play_never_plays() -> None:
    import queue as _q
    import threading

    import numpy as np

    from open_hf_l2 import rig_io

    events: list[str] = []

    class SD:
        def play(self, *_a, **_k):
            events.append("play")

        def wait(self):
            events.append("wait")

        def stop(self):
            events.append("sd.stop")

    class PTT:
        def set_ptt(self, on):
            events.append("ptt_on" if on else "ptt_off")
            return True

    class Det:
        def reset(self):
            pass

    b = rig_io.SoundDeviceBackend.__new__(rig_io.SoundDeviceBackend)
    b._sd = SD()
    b.ptt = PTT()
    b._tx_abort = threading.Event()
    b._tx_active = threading.Event()
    b._detector = Det()
    b.tx_gain = 1.0
    b.output_device = None
    b.ptt_lead_ms = 0.0
    b.ptt_tail_ms = 0.0
    b._raw_rx_q = _q.Queue()
    # The audio tap runs after PTT is keyed and just before playback: abort there.
    b.on_audio_tap = lambda *_a: b.abort_tx()
    b.transmit(np.zeros(480, dtype=np.complex64), np.zeros(480, dtype=np.float32))
    assert "play" not in events, events
    assert events[-1] == "ptt_off" and b.was_tx_aborted() and b.was_tx_keyed()


def _pipewire_backend(events: list[str]):
    import queue as _q
    import threading

    from open_hf_l2 import rig_io

    class PTT:
        trip_count = 0

        def set_ptt(self, on):
            events.append("ptt_on" if on else "ptt_off")
            return True

    class Det:
        def reset(self):
            pass

    b = rig_io.PipeWireCivBackend.__new__(rig_io.PipeWireCivBackend)  # no paplay/parecord needed
    b.sink_name = "sink"
    b._play_proc = None
    b.ptt = PTT()
    b._tx_abort = threading.Event()
    b._tx_active = threading.Event()
    b._tx_lock = threading.Lock()
    b._detector = Det()
    b.tx_gain = 1.0
    b.ptt_lead_ms = 0.0
    b.ptt_tail_ms = 0.0
    b._raw_rx_q = _q.Queue()
    b.on_audio_tap = None
    return b


def test_pipewire_abort_right_before_play_never_spawns_paplay(monkeypatch) -> None:
    import numpy as np

    from open_hf_l2 import rig_io

    events: list[str] = []
    b = _pipewire_backend(events)
    monkeypatch.setattr(rig_io.subprocess, "Popen", lambda *a, **k: events.append("popen"))
    # The audio tap runs after PTT is keyed and just before playback: abort there.
    b.on_audio_tap = lambda *_a: b.abort_tx()
    b.transmit(np.zeros(480, dtype=np.complex64), np.zeros(480, dtype=np.float32))
    assert "popen" not in events, events
    assert events[-1] == "ptt_off" and b.was_tx_aborted() and b.was_tx_keyed()


def test_pipewire_popen_and_play_proc_publish_happen_under_the_tx_lock(monkeypatch) -> None:
    """abort_tx() takes the same lock, so it either lands before the re-check or sees `_play_proc`."""
    import threading

    import numpy as np

    from open_hf_l2 import rig_io

    events: list[str] = []
    b = _pipewire_backend(events)
    seen: dict[str, object] = {}

    class Proc:
        killed = False

        def poll(self):
            return 0 if self.killed else None

        def kill(self):
            self.killed = True
            events.append("kill")

        def wait(self, timeout=None):
            seen["abort_thread"].join(2.0)  # type: ignore[union-attr]  # playback "lasts" until the abort lands
            return 0

    proc = Proc()

    def fake_popen(*_a, **_k):
        seen["locked_at_popen"] = b._tx_lock.locked()
        # An abort arriving mid-Popen must wait for the lock, then find `_play_proc` and kill it.
        t = threading.Thread(target=b.abort_tx, daemon=True)
        seen["abort_thread"] = t
        t.start()
        time.sleep(0.2)
        seen["aborted_during_popen"] = b._tx_abort.is_set()
        return proc

    monkeypatch.setattr(rig_io.subprocess, "Popen", fake_popen)
    b.transmit(np.zeros(480, dtype=np.complex64), np.zeros(480, dtype=np.float32))
    seen["abort_thread"].join(2.0)  # type: ignore[union-attr]
    assert seen["locked_at_popen"] is True
    assert seen["aborted_during_popen"] is False, "abort_tx() got in between Popen and the _play_proc assignment"
    assert proc.killed, "abort that arrived during Popen must kill the just-started paplay"
    assert b.was_tx_aborted()
