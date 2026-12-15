"""Regression tests for Issue #67: VarAC VARA-HF VERSION (>= 4.8.8, default 4.9.3) and CQFRAME TX/RX."""

from __future__ import annotations

import socket
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "modem"))
sys.path.insert(0, str(ROOT / "bench"))

from open_hf_l2.link_engine import OpenHFLinkEngine
from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub
from open_hf_l2.winlink_shim import (
    cq_base_call,
    WinlinkTncShim,
    format_vara_version_reply,
    parse_cqframe_args,
    parse_cqframe_payload,
)


def _read_lines_until(sock: socket.socket, buf: bytearray, timeout: float, pred) -> list[str]:
    lines: list[str] = []
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            chunk = sock.recv(4096)
            if not chunk:
                break
            buf.extend(chunk)
        except socket.timeout:
            pass
        while True:
            idx_r = buf.find(b"\r")
            idx_n = buf.find(b"\n")
            cands = [i for i in (idx_r, idx_n) if i != -1]
            if not cands:
                break
            cut = min(cands)
            line = buf[:cut].decode("ascii", errors="replace").strip()
            del buf[: cut + 1]
            if line:
                lines.append(line)
        if pred(lines):
            break
    return lines


def test_version_formatter_and_cqframe_parsers() -> None:
    assert format_vara_version_reply("") == "VERSION VARA HF 4.9.3 (open-hf-2800)"
    assert format_vara_version_reply("5.0.1") == "VERSION VARA HF 5.0.1 (open-hf-2800)"
    assert format_vara_version_reply("VARA HF 5.0.1") == "VERSION VARA HF 5.0.1"
    assert format_vara_version_reply("VERSION VARA HF 5.0.1") == "VERSION VARA HF 5.0.1"
    assert format_vara_version_reply("4.9.9\r\nOK") == "VERSION VARA HF 4.9.9 (open-hf-2800)"

    assert parse_cqframe_args(["CQFRAME"], 500) is None
    assert parse_cqframe_args(["CQFRAME", "!!!", "500"], 500) is None
    assert parse_cqframe_args(["CQFRAME", "NT7S", "999"], 500) is None
    assert parse_cqframe_args(["CQFRAME", "NT7S", "500", "EXTRA"], 500) is None
    assert parse_cqframe_args(["CQFRAME", "nt7s-b", "500"], 2750) == ("NT7S-B", 500)
    assert parse_cqframe_args(["CQFRAME", "W1AW/7"], 2300) == ("W1AW/7", 2300)

    assert parse_cqframe_payload(b"CQFRAME NT7S-B 500") == ("NT7S-B", 500)
    assert cq_base_call("NT7S-B") == "NT7S"
    assert cq_base_call("VE3/W1AW/P") == "W1AW"
    assert cq_base_call("nt7s-10") == "NT7S"
    assert parse_cqframe_payload(b"PING") is None
    assert parse_cqframe_payload(b"CQFRAME NT7S 999") is None


def test_two_station_cqframe_tx_rx_and_version_override() -> None:
    hub = SimHFChannelHub(HFChannelConditions(snr_db=18.0))
    rig_a = hub.register("NT7S")
    rig_b = hub.register("W7AW")
    eng_a = OpenHFLinkEngine("NT7S", rig_a)
    eng_b = OpenHFLinkEngine("W7AW", rig_b)

    tnc_a = WinlinkTncShim(eng_a, host="127.0.0.1", ctrl_port=0, data_port=0, vara_version="4.9.9")
    tnc_b = WinlinkTncShim(eng_b, host="127.0.0.1", ctrl_port=0, data_port=0)
    tnc_a.start()
    tnc_b.start()
    eng_a.start()
    eng_b.start()

    try:
        ca = socket.create_connection(("127.0.0.1", tnc_a.bound_ctrl_port), timeout=2.0)
        ca.settimeout(0.25)
        cb = socket.create_connection(("127.0.0.1", tnc_b.bound_ctrl_port), timeout=2.0)
        cb.settimeout(0.25)
        ba = bytearray()
        bb = bytearray()

        ca.sendall(b"VERSION\r")
        ev_a = _read_lines_until(ca, ba, 2.0, lambda l: any(x.startswith("VERSION ") for x in l))
        assert "VERSION VARA HF 4.9.9 (open-hf-2800)" in ev_a, ev_a

        cb.sendall(b"VERSION\rLISTEN CQ\r")
        ev_b = _read_lines_until(cb, bb, 2.0, lambda l: "OK" in l)
        assert "VERSION VARA HF 4.9.3 (open-hf-2800)" in ev_b, ev_b

        ca.sendall(b"CQFRAME NT7S-B 500\r")
        ev_tx = _read_lines_until(ca, ba, 2.0, lambda l: "OK" in l)
        assert "OK" in ev_tx, ev_tx

        ev_rx = _read_lines_until(cb, bb, 8.0, lambda l: "CQFRAME NT7S-B 500" in l)
        assert "CQFRAME NT7S-B 500" in ev_rx, ev_rx
        assert any(x.startswith("SN ") for x in ev_rx), ev_rx

        # Another station's callsign is refused on TX, and a CQFRAME naming a callsign other than the
        # sender is never shown to VarAC (sent straight through the engine to bypass the TX check).
        ca.sendall(b"CQFRAME K1ABC 500\r")
        assert "WRONG" in _read_lines_until(ca, ba, 2.0, lambda l: "WRONG" in l)
        eng_a.send_datagram("CQ", b"CQFRAME K1ABC 500", stream_id=0, ack_req=False)
        ev_spoof = _read_lines_until(cb, bb, 4.0, lambda l: any(x.startswith("CQFRAME K1ABC") for x in l))
        assert not any(x.startswith("CQFRAME K1ABC") for x in ev_spoof), ev_spoof

        # LISTEN OFF suppresses CQFRAME notifications
        cb.sendall(b"LISTEN OFF\r")
        _read_lines_until(cb, bb, 2.0, lambda l: "OK" in l)
        ca.sendall(b"CQFRAME NT7S 2300\r")
        _read_lines_until(ca, ba, 2.0, lambda l: "OK" in l)
        ev_off = _read_lines_until(cb, bb, 0.8, lambda l: any(x.startswith("CQFRAME ") for x in l))
        assert not any(x.startswith("CQFRAME ") for x in ev_off), ev_off

        ca.close()
        cb.close()
    finally:
        tnc_a.stop()
        tnc_b.stop()
        eng_a.stop()
        eng_b.stop()


if __name__ == "__main__":
    test_version_formatter_and_cqframe_parsers()
    test_two_station_cqframe_tx_rx_and_version_override()
    print("test_issue67_varac_tnc: PASS")
