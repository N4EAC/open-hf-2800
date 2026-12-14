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


def test_flrig_rig_name_probe_civ_names_and_cat_gating() -> None:
    import xmlrpc.client
    from open_hf_l2.rig_io import CatPoller, CivPtt, FlrigPtt, civ_addr_rig_name

    class FakeRig:
        def __init__(self) -> None:
            self.vfo_down = False
            self.xcvr_errors = 1
            self.xcvr: object = "Yaesu FT-710"
            self.xcvr_calls = 0

        def get_vfo(self) -> str:
            if self.vfo_down:
                raise ConnectionRefusedError("flrig down")
            return "14070000"

        def get_xcvr(self) -> object:
            self.xcvr_calls += 1
            if self.xcvr_errors > 0:
                self.xcvr_errors -= 1
                raise TimeoutError("slow flrig")
            if isinstance(self.xcvr, Exception):
                raise self.xcvr
            return self.xcvr

    class FakeProxy:
        def __init__(self, rig: FakeRig) -> None:
            self.rig = rig

    rig = FakeRig()
    fl = FlrigPtt()
    fl._poll_proxy = FakeProxy(rig)  # type: ignore[assignment]
    # A failed get_xcvr is retried on the next poll; once answered it is not asked again.
    assert fl.get_dial_freq_hz() == 14_070_000.0 and fl.rig_info() == (None, None)
    assert fl.get_dial_freq_hz() == 14_070_000.0 and fl.rig_info() == (None, "Yaesu FT-710")
    calls = rig.xcvr_calls
    fl.get_dial_freq_hz()
    assert rig.xcvr_calls == calls
    # One failed poll keeps the name; the next answer re-reads it.
    rig.vfo_down = True
    assert fl.get_dial_freq_hz() is None and fl.rig_info()[1] == "Yaesu FT-710"
    rig.vfo_down, rig.xcvr = False, "Icom IC-7300"
    fl.get_dial_freq_hz()
    assert fl.rig_info()[1] == "Icom IC-7300"
    # Faults, numbers and non-strings give no name.
    for bad in (xmlrpc.client.Fault(1, "unknown method"), "14070000", 0, "  "):
        rig.vfo_down = True
        fl.get_dial_freq_hz()
        rig.vfo_down, rig.xcvr = False, bad
        fl.get_dial_freq_hz()
        assert fl.rig_info()[1] is None, bad
    # Given up on after three failed calls.
    rig.vfo_down = True
    fl.get_dial_freq_hz()
    rig.vfo_down, rig.xcvr_errors = False, 100
    before = rig.xcvr_calls
    for _ in range(6):
        fl.get_dial_freq_hz()
    assert rig.xcvr_calls - before == 3

    assert civ_addr_rig_name(0x94) == "Icom IC-7300 (CI-V 0x94)"
    assert civ_addr_rig_name(0x8E) == "Icom IC-7850/7851 (CI-V 0x8E)"
    assert civ_addr_rig_name(0x96) == "Icom IC-R8600 (CI-V 0x96)"
    assert civ_addr_rig_name(0x42) == "Icom CI-V (0x42)"
    civ = CivPtt.__new__(CivPtt)
    civ.rig_addr = 0xA4
    assert civ.rig_info() == (None, "Icom IC-705 (CI-V 0xA4)")

    # CatPoller reports the name only while CAT is live.
    rig.xcvr_errors, rig.xcvr, rig.vfo_down = 0, "Icom IC-7300", True
    fl.get_dial_freq_hz()
    rig.vfo_down = False
    poller = CatPoller(fl, interval_sec=0.0, max_backoff_sec=0.0, offline_after=1)
    poller.refresh(False)
    assert poller.status()["cat_rig_name"] == "Icom IC-7300"
    rig.vfo_down = True
    poller.refresh(False)
    assert poller.status() == {"cat_live": False, "cat_rig_model": None, "cat_rig_name": None}
    print("[PASS] FLRIG get_xcvr probe, CI-V names and CAT-live gating")


def test_shutdown_summary_matches_modemd_fields() -> None:
    from open_hf_l2.cli import shutdown_summary

    status = {
        "cat_rig_model": 3073, "cat_rig_name": "Icom IC-7300", "dial_freq_hz": 14_115_000.4,
        "tx_check": {"state": "confirmed"}, "frames_tx": 4, "frames_rx": 5, "harq_repairs_tx": 0,
        "harq_repairs_rx": 1, "bytes_tx_app": 10, "bytes_rx_app": 20, "bytes_tx_wire": 30, "narrow_only": False,
    }
    f = shutdown_summary("stdin closed", status)
    assert f["reason"] == "stdin closed" and f["status"] is status
    assert f["dial_freq_hz"] == 14_115_000 and isinstance(f["dial_freq_hz"], int)
    for k in ("cat_rig_model", "cat_rig_name", "tx_check", "frames_tx", "bytes_tx_wire", "narrow_only"):
        assert f[k] == status[k], k
    print("[PASS] shutdown event carries the same summary fields as ohf-modemd")


def test_profile_flags_and_fields_match_modemd() -> None:
    """The GUI supervisor passes `--profile <id>` (and maybe `--enforce-bandplan`) to whichever
    daemon it launches; the Python reference must accept them and report the same telemetry /
    status keys as ohf-modemd (always `us-fcc`, the only rules it enforces)."""
    from open_hf_l2.cli import build_daemon_parser, shutdown_summary
    from open_hf_l2.regulatory import PROFILE_ID, profile_arg_warnings, profile_revision

    args = build_daemon_parser().parse_args(["--profile", "uk-rsgb", "--enforce-bandplan"])
    assert args.profile == "uk-rsgb" and args.enforce_bandplan is True
    assert build_daemon_parser().parse_args([]).profile == "us-fcc"
    assert profile_arg_warnings("us-fcc", False) == []
    warns = profile_arg_warnings("uk-rsgb", True)
    assert len(warns) == 2 and "us-fcc" in warns[0]

    import tomllib
    from pathlib import Path
    toml_path = Path(__file__).resolve().parents[2] / "profiles" / "us-fcc.toml"
    assert profile_revision() == tomllib.loads(toml_path.read_text(encoding="utf-8"))["revision"] != ""

    f = shutdown_summary("stdin closed", {"profile_id": PROFILE_ID, "enforce_bandplan": False})
    assert f["profile_id"] == "us-fcc" and f["enforce_bandplan"] is False
    print("[PASS] --profile/--enforce-bandplan accepted; profile fields match ohf-modemd")


def test_roundtable_flags_accepted_like_modemd() -> None:
    """The GUI supervisor passes `--talkgroup <#GROUP>` for `default_talkgroups`; the Python
    reference must accept it (and `--relay`) instead of exiting on an unknown argument, and refuse
    `--relay --unattended` exactly like ohf-modemd (exit code 2)."""
    from open_hf_l2.cli import build_daemon_parser, cli_daemon, roundtable_arg_warnings

    args = build_daemon_parser().parse_args(
        ["--talkgroup", "#PNWNET", "--talkgroup", "#EMCOMM", "--relay", "--auto-bands", "40m,20m", "--no-qsy-auto-same-band"]
    )
    assert args.talkgroups == ["#PNWNET", "#EMCOMM"] and args.relay is True
    assert args.auto_bands == ["40m,20m"] and args.no_qsy_auto_same_band is True
    assert build_daemon_parser().parse_args([]).talkgroups == []
    assert roundtable_arg_warnings([], False) == []
    warns = roundtable_arg_warnings(["#PNWNET"], True, ["40m"], True)
    assert len(warns) == 3 and "#PNWNET" in warns[0] and "--auto-bands" in warns[2]
    assert cli_daemon(["--relay", "--unattended"]) == 2
    print("[PASS] --talkgroup/--relay/--auto-bands accepted; --relay --unattended refused like ohf-modemd")


def test_stream_ids_match_rust_registry() -> None:
    """Every StreamId in ohf-proto must exist in the Python StreamID enum with the same value
    (13 BULLETIN / 14 RELAY are registered for wire compatibility even though they are Rust-only)."""
    import re
    from pathlib import Path
    from open_hf_l2.frames import FrameType, StreamID

    src = (Path(__file__).resolve().parents[2] / "native" / "crates" / "ohf-proto" / "src" / "constants.rs").read_text()
    body = src[src.index("pub enum StreamId {"):]
    body = body[: body.index("}")]
    rust = {re.sub(r"(?<!^)(?=[A-Z])", "_", name).upper(): int(val) for name, val in re.findall(r"^\s*(\w+)\s*=\s*(\d+),", body, re.M)}
    assert rust["BULLETIN"] == 13 and rust["RELAY"] == 14, rust
    py = {m.name: int(m.value) for m in StreamID}
    missing = {k: v for k, v in rust.items() if py.get(k) != v}
    assert not missing, f"Python StreamID out of sync with Rust: {missing}"

    fsrc = (Path(__file__).resolve().parents[2] / "native" / "crates" / "ohf-l2" / "src" / "frames.rs").read_text()
    fbody = fsrc[fsrc.index("pub enum FrameType {"):]
    fbody = fbody[: fbody.index("}")]
    rust_ft = {
        re.sub(r"(?<!^)(?=[A-Z])", "_", name).upper(): int(val, 0)
        for name, val in re.findall(r"^\s*(\w+)\s*=\s*(0x[0-9A-Fa-f]+|\d+),", fbody, re.M)
    }
    assert rust_ft["QSY_REQ"] == 0x0B and rust_ft["QSY_ACK"] == 0x0C, rust_ft
    py_ft = {m.name: int(m.value) for m in FrameType}
    missing_ft = {k: v for k, v in rust_ft.items() if py_ft.get(k) != v}
    assert not missing_ft, f"Python FrameType out of sync with Rust: {missing_ft}"
    print("[PASS] Python StreamID and FrameType match the Rust registries")


def test_link_status_reports_profile_keys() -> None:
    from open_hf_l2.link_engine import OpenHFLinkEngine
    from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub

    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=20.0), seed=9)
    eng = OpenHFLinkEngine("NT7S-1", hub.register("NT7S-1"), initial_gear="G4")
    st = eng.get_status()
    assert st["profile_id"] == "us-fcc"
    assert st["profile_name"] == "United States (FCC Part 97)"
    assert st["enforce_bandplan"] is False and st["bandplan_advisory"] is None
    print("[PASS] LINK_STATUS carries profile_id/profile_name/enforce_bandplan/bandplan_advisory")


if __name__ == "__main__":
    test_monitor_states()
    test_monitor_hints_at_distortion_only_after_many_poor_reports()
    test_serial_ports_open_with_lines_low()
    test_session_reports_feed_the_check()
    test_tx_check_logs_include_cat_rig_metadata()
    test_flrig_rig_name_probe_civ_names_and_cat_gating()
    test_shutdown_summary_matches_modemd_fields()
    test_profile_flags_and_fields_match_modemd()
    test_roundtable_flags_accepted_like_modemd()
    test_stream_ids_match_rust_registry()
    test_link_status_reports_profile_keys()
