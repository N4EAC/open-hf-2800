"""Transmitter check from peer-reported EVM, and opening serial PTT ports without keying the radio."""

from __future__ import annotations

import os
from pathlib import Path
import sys
import time

ROOT = Path(__file__).resolve().parents[2]
for p in (ROOT / "sim", ROOT / "bench", ROOT / "modem"):
    if str(p) not in sys.path:
        sys.path.insert(0, str(p))

from open_hf_l2.link_engine import OpenHFLinkEngine  # noqa: E402
from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub, _open_serial_lines_low  # noqa: E402
from open_hf_l2.tx_quality import CLEAN_EVM_DB, MIN_REPORTS_FOR_HINT, TxQualityMonitor  # noqa: E402


def _wait_until(pred, timeout_sec: float = 15.0, step_sec: float = 0.05) -> bool:
    t0 = time.monotonic()
    while (time.monotonic() - t0) < timeout_sec:
        if pred():
            return True
        time.sleep(step_sec)
    return False


def test_monitor_states() -> None:
    m = TxQualityMonitor()
    assert m.status()["state"] == "no_reports"
    # narrow gears, missing values and "not measured" (0 dB) are ignored
    assert not m.record(-30.0, "N3") and not m.record(None, "G4") and not m.record(0.0, "G4")
    assert m.status()["reports"] == 0
    assert not m.record(-22.5, "G4", "W2BBB")
    st = m.status()
    assert st["state"] == "not_confirmed" and st["best_evm_db"] == -22.5 and "Not yet confirmed" in st["hint"]
    # only the first report at or below the clean level returns True
    assert m.record(CLEAN_EVM_DB, "G6", "W3CCC")
    assert not m.record(-30.0, "G7", "W4DDD")
    st = m.status()
    assert st["state"] == "confirmed" and st["best_evm_db"] == -30.0 and st["best_peer"] == "W4DDD"
    assert st["hint"] is None
    print("[PASS] TX check states, and which reports count")


def test_monitor_hints_at_distortion_only_after_many_poor_reports() -> None:
    m = TxQualityMonitor()
    for _ in range(MIN_REPORTS_FOR_HINT - 1):
        m.record(-18.0, "G3")
    assert "Not yet confirmed" in m.status()["hint"]
    m.record(-18.0, "G3")
    assert "may be distorting" in m.status()["hint"]
    m.record(-21.0, "G3")  # one report better than -20 dB: back to the neutral hint
    assert "Not yet confirmed" in m.status()["hint"]
    print("[PASS] TX check warns about distortion only after many poor reports")


def _transfer(snr_db: float) -> dict:
    hub = SimHFChannelHub(HFChannelConditions(snr_db=snr_db), seed=7)
    a = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"), initial_gear="G3", max_gear="G4", ack_timeout_sec=1.5)
    b = OpenHFLinkEngine("W2BBB", hub.register("W2BBB"), initial_gear="G3", max_gear="G4", ack_timeout_sec=1.5)
    done = {"fin": False}
    b.on_stream_data = lambda sid, off, d, f: done.__setitem__("fin", done["fin"] or f)
    a.start()
    b.start()
    try:
        a.connect("W2BBB")
        assert _wait_until(lambda: a.state == "CONNECTED" and b.state == "CONNECTED")
        a.send_stream_data(2, os.urandom(1500), fin=True, compressible=False)
        assert _wait_until(lambda: done["fin"] and a.is_tx_idle())
        return a.get_status()["tx_check"]
    finally:
        a.stop()
        b.stop()


def test_session_reports_feed_the_check() -> None:
    strong = _transfer(40.0)
    assert strong["state"] == "confirmed" and strong["best_peer"] == "W2BBB", strong
    weak = _transfer(14.0)
    assert weak["state"] == "not_confirmed" and weak["reports"] >= 1, weak
    print(f"[PASS] Session SACKs feed the TX check (40 dB: {strong['best_evm_db']} dB, 14 dB: {weak['best_evm_db']} dB)")


class _FakeSerial:
    """Records the line states pyserial would apply when the port opens."""

    def __init__(self, **kwargs) -> None:
        assert not kwargs, "port must be created unopened"
        self.port = None
        self.dtr = self.rts = True
        self.opened_with: tuple[bool, bool] | None = None

    def open(self) -> None:
        self.opened_with = (self.dtr, self.rts)


def test_serial_ports_open_with_lines_low() -> None:
    fake = type("serial", (), {"Serial": _FakeSerial})
    ser = _open_serial_lines_low(fake, "/dev/ttyUSB9", 19200, timeout=0.05)
    assert ser.port == "/dev/ttyUSB9" and ser.baudrate == 19200
    assert ser.opened_with == (False, False), "DTR/RTS must be low before the port opens"
    print("[PASS] Serial PTT ports open with DTR and RTS low")


def test_tx_check_logs_include_cat_rig_metadata() -> None:
    import json
    import tempfile
    from open_hf_l2.telemetry import FieldTrialLogger

    hub = SimHFChannelHub(HFChannelConditions(snr_db=40.0), seed=11)
    rig_a = hub.register("W1AAA")
    rig_a.set_dial_freq_hz(14_115_000.0)
    rig_a.cat_status = lambda: {"cat_live": True, "cat_rig_model": 3073, "cat_rig_name": "Icom IC-7300"}  # type: ignore[method-assign]
    with tempfile.TemporaryDirectory(prefix="ohf_py_txchk_") as tmp:
        logger = FieldTrialLogger(tmp, callsign="W1AAA", save_failed_wavs=False)
        a = OpenHFLinkEngine("W1AAA", rig_a, initial_gear="G3", max_gear="G4", ack_timeout_sec=1.5, logger=logger)
        a._record_tx_quality(-22.4, "G4", "W2BBB")
        a._record_tx_quality(-27.2, "G4", "W2BBB")
        logger.close()
        events = [json.loads(line) for line in Path(logger.log_path).read_text().splitlines() if line.strip()]
    reports = [e for e in events if e.get("kind") == "tx_check_report"]
    confirmed = [e for e in events if e.get("kind") == "tx_check_confirmed"]
    assert len(reports) == 2, reports
    assert len(confirmed) == 1, confirmed
    for ev in (reports[0], confirmed[0]):
        assert ev["cat_rig_model"] == 3073
        assert ev["cat_rig_name"] == "Icom IC-7300"
        assert ev["dial_freq_hz"] == 14115000
    print("[PASS] Python tx_check_report/confirmed logs include CAT rig metadata")


if __name__ == "__main__":
    test_monitor_states()
    test_monitor_hints_at_distortion_only_after_many_poor_reports()
    test_serial_ports_open_with_lines_low()
    test_session_reports_feed_the_check()
    test_tx_check_logs_include_cat_rig_metadata()
