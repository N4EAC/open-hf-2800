#!/usr/bin/env python3
"""Regression and feature tests for v0.4.0-beta.9 (#34, #39 UX & bands).

Covers:
  1. Raised-cosine audio CW ID generator (FCC § 97.119(b)(1) <=20 WPM clamp, SSID strip, tone accuracy)
  2. LinkEngine CW ID triggers: EOT on local disconnect, EOT on peer disconnect (only if we TX'd),
     periodic 10-min expiry, no CW ID on abort, and opt-out fallback to digital ID_FRAME
  3. Daemon JSON API: ABORT, SET_CW_ID, and ID_NOW (cw=True)
  4. Full 160m-6m QSY band presets (incl. US 60m Ch 1-5), ADIF band mapping, and Part 97 60m/6m audit (#34)
"""

from __future__ import annotations

import sys
import time
from pathlib import Path
import numpy as np

ROOT = Path(__file__).resolve().parents[2]
for sub in ("modem", "bench", "sim"):
    p = str(ROOT / sub)
    if p not in sys.path:
        sys.path.insert(0, p)

from open_hf_l2.api_server import L2ApiClient, L2ApiServer
from open_hf_l2.cw_id import CW_ID_MAX_WPM, cw_callsign_text, generate_cw_audio
from open_hf_l2.link_engine import OpenHFLinkEngine
from open_hf_l2.qso import freq_hz_to_band
from open_hf_l2.regulatory import evaluate_tx_policy, in_6m_cw_only_segment, in_us_60m_channel
from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub, parse_freq_input_hz


def _wait_until(pred, timeout: float = 8.0, step: float = 0.03) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if pred():
            return True
        time.sleep(step)
    return bool(pred())


def test_cw_id_generator_waveform_and_part97_limits() -> None:
    assert cw_callsign_text("NT7S-1") == "DE NT7S"
    assert cw_callsign_text("w7/nt7s-15") == "DE W7/NT7S"
    assert cw_callsign_text("K5CG", prefix="") == "K5CG"

    # Clamping above 20 WPM must yield identical duration to 20 WPM (§ 97.119(b)(1))
    wav_20 = generate_cw_audio("DE NT7S", fs_hz=48000.0, tone_hz=750.0, wpm=CW_ID_MAX_WPM)
    wav_35 = generate_cw_audio("DE NT7S", fs_hz=48000.0, tone_hz=750.0, wpm=35.0)
    assert len(wav_20) == len(wav_35), "CW ID speed must clamp at <= 20 WPM"
    assert np.max(np.abs(wav_20)) <= 0.40 and np.max(np.abs(wav_20)) >= 0.30

    # Verify dominant FFT frequency matches requested 750 Hz tone within 2 Hz
    spec = np.abs(np.fft.rfft(wav_20))
    freqs = np.fft.rfftfreq(len(wav_20), d=1.0 / 48000.0)
    peak_hz = float(freqs[int(np.argmax(spec))])
    assert abs(peak_hz - 750.0) < 2.0, f"Expected ~750 Hz tone, got {peak_hz:.2f} Hz"
    print(f"  [PASS] CW ID generator: DE NT7S {len(wav_20)/48000.0:.2f}s, peak={peak_hz:.1f} Hz, clamped <=20 WPM")


def test_cw_id_disconnect_periodic_and_opt_out() -> None:
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=22.0, tr_turnaround_sec=0.02))
    ba = hub.register("K5CG")
    bb = hub.register("K5MMI")
    ea = OpenHFLinkEngine("K5CG", ba, initial_gear="G2", ack_timeout_sec=1.5, cw_id_enabled=True)
    eb = OpenHFLinkEngine("K5MMI", bb, initial_gear="G2", ack_timeout_sec=1.5, cw_id_enabled=True)
    ea.start()
    eb.start()
    try:
        ea.connect("K5MMI")
        assert _wait_until(lambda: ea.state == "CONNECTED" and eb.state == "CONNECTED", timeout=8.0)
        assert ba.cw_id_count == 0 and bb.cw_id_count == 0, "CW ID must not fire on connect"

        # Exchange one chat message so both stations have TX activity in the QSO
        ea.send_stream_data(1, b"Hello K5MMI\n")
        assert _wait_until(lambda: ea.get_status()["stream_tx_acked"].get("1", 0) >= 12, timeout=8.0)
        assert ba.cw_id_count == 0 and bb.cw_id_count == 0, "CW ID must not fire mid-QSO"

        # Local disconnect on A: A sends DISCONNECT + CW ID; B receives DISCONNECT and sends EOT CW ID
        ea.disconnect()
        assert _wait_until(
            lambda: ea.state == "IDLE" and eb.state == "IDLE" and ba.cw_id_count == 1 and bb.cw_id_count == 1,
            timeout=8.0,
        ), f"Expected 1 CW ID on each station after disconnect, got A={ba.cw_id_count} B={bb.cw_id_count}"
        assert ea.cw_id_tx_count == 1 and eb.cw_id_tx_count == 1
        assert ba.last_cw_audio is not None and len(ba.last_cw_audio) > 48000
    finally:
        ea.stop()
        eb.stop()

    # Periodic max-ID timer must NOT fire while IDLE (issue #62), and MUST fire during an active link
    hub2 = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=22.0, tr_turnaround_sec=0.01))
    b1 = hub2.register("NT7S-1")
    e1 = OpenHFLinkEngine("NT7S-1", b1, id_interval_sec=0.25, cw_id_enabled=True)
    e1.start()
    try:
        # While IDLE, stale tx_since_last_id must never autonomously key the transmitter
        e1.id_tracker.record_tx(now=time.monotonic() - 1.0, included_explicit_id=False)
        time.sleep(0.35)
        assert b1.cw_id_count == 0 and e1.cw_id_tx_count == 0, "Periodic CW ID must not fire while IDLE"

        # Once a link is active (CONNECTED), periodic CW ID triggers cleanly
        with e1._lock:
            e1.state = "CONNECTED"
            e1.peer_addr = e1.local_addr
        assert _wait_until(lambda: b1.cw_id_count == 1 and e1.cw_id_tx_count == 1, timeout=3.0)
        assert not e1.id_tracker.tx_since_last_id, "CW ID must credit id_tracker"
    finally:
        e1.stop()

    # Opt-out (cw_id_enabled=False) sends zero CW IDs and uses digital ID_FRAME while CONNECTED
    hub3 = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=22.0, tr_turnaround_sec=0.01))
    b2 = hub3.register("NT7S-2")
    e2 = OpenHFLinkEngine("NT7S-2", b2, id_interval_sec=0.25, cw_id_enabled=False)
    e2.start()
    try:
        e2.id_tracker.record_tx(now=time.monotonic() - 1.0, included_explicit_id=False)
        time.sleep(0.35)
        assert e2.frames_tx == 0, "Periodic ID_FRAME must not fire while IDLE"
        with e2._lock:
            e2.state = "CONNECTED"
            e2.peer_addr = e2.local_addr
        assert _wait_until(lambda: e2.frames_tx >= 1, timeout=3.0)
        assert b2.cw_id_count == 0 and e2.cw_id_tx_count == 0
    finally:
        e2.stop()
    print("  [PASS] CW ID triggers cleanly on disconnect/peer-disconnect/periodic expiry and honors opt-out")


def test_api_abort_set_cw_id_and_cw_id_now() -> None:
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=20.0, tr_turnaround_sec=0.01))
    b_tx = hub.register("NT7S")
    eng = OpenHFLinkEngine("NT7S", b_tx, ack_timeout_sec=5.0, cw_id_enabled=True)
    api = L2ApiServer(eng, host="127.0.0.1", port=0)
    api.start()
    cli = L2ApiClient("127.0.0.1", api.bound_port)
    eng.start()
    try:
        # Hold channel busy while starting CONNECT + queued CQ so abort clears both cleanly
        b_tx.forced_rx_active = True
        eng.connect("K5CG")
        cli.send_dgram("CQ", b"CQ CQ TEST", gear="G2")
        assert eng.state == "CONNECTING"

        resp_ab = cli.abort()
        assert resp_ab["ok"] and resp_ab["cmd"] == "ABORT"
        st = cli.get_status()
        assert st["state"] == "IDLE"
        assert st["last_disconnect_reason"] == "aborted"
        assert st["pending_dgrams"] == 0
        assert b_tx.cw_id_count == 0, "ABORT must not trigger CW ID"

        # SET_CW_ID toggles live
        r_off = cli.set_cw_id(False)
        assert r_off["ok"] and r_off["cw_id_enabled"] is False
        assert cli.get_status()["cw_id_enabled"] is False
        r_on = cli.set_cw_id(True)
        assert r_on["ok"] and r_on["cw_id_enabled"] is True

        # ID_NOW with cw=True fires immediate CW ID
        b_tx.forced_rx_active = False
        r_id = cli.send_cmd({"cmd": "ID_NOW", "text": "", "cw": True})
        assert r_id["ok"]
        assert _wait_until(lambda: b_tx.cw_id_count == 1, timeout=3.0)
    finally:
        cli.close()
        eng.stop()
        api.stop()
    print("  [PASS] API ABORT, SET_CW_ID, and ID_NOW(cw=True)")


def test_160m_to_6m_qsy_presets_adif_and_part97_60m_6m() -> None:
    expected_presets = {
        "160m": (1_845_000.0, "160m"),
        "80m": (3_581_000.0, "80m"),
        "60m": (5_357_000.0, "60m"),
        "60m1": (5_330_500.0, "60m"),
        "60mch2": (5_346_500.0, "60m"),
        "60m3": (5_357_000.0, "60m"),
        "60mch4": (5_371_500.0, "60m"),
        "60m5": (5_403_500.0, "60m"),
        "40m": (7_088_000.0, "40m"),
        "30m": (10_145_000.0, "30m"),
        "20m": (14_145_000.0, "20m"),
        "17m": (18_095_000.0, "17m"),
        "15m": (21_165_000.0, "15m"),
        "12m": (24_908_000.0, "12m"),
        "10m": (28_110_000.0, "10m"),
        "6m": (50_330_000.0, "6m"),
    }
    for token, (hz, band) in expected_presets.items():
        got = parse_freq_input_hz(token)
        assert got == hz, f"{token}: expected {hz}, got {got}"
        assert freq_hz_to_band(got) == band, f"{token} ({got} Hz): expected band {band}"

    # All 5 US 60m USB dial presets center our 1500 Hz carrier inside the 2.8 kHz FCC channels
    for ch_dial in (5_330_500.0, 5_346_500.0, 5_357_000.0, 5_371_500.0, 5_403_500.0):
        assert in_us_60m_channel(ch_dial, 1500.0, "G1")
        dec = evaluate_tx_policy(
            unattended=False,
            narrow_locked=False,
            dial_hz=ch_dial,
            has_live_cat=True,
            gear_id="G2",
            carrier_hz=1500.0,
            tx_kind="dgram",
        )
        assert dec.allowed, f"60m preset {ch_dial} should be allowed: {dec.reason}"

    # Off-channel 60m frequency must be blocked (§ 97.303(h))
    dec_60_bad = evaluate_tx_policy(
        unattended=False,
        narrow_locked=False,
        dial_hz=5_340_000.0,
        has_live_cat=True,
        gear_id="G2",
        carrier_hz=1500.0,
        tx_kind="dgram",
    )
    assert not dec_60_bad.allowed and "60m" in dec_60_bad.reason

    # 6m CW-only segment (50.000-50.100 MHz) must block data, while 50.320 MHz is allowed (§ 97.305(c))
    assert in_6m_cw_only_segment(50_050_000.0, 1500.0, "G2")
    dec_6_cw = evaluate_tx_policy(
        unattended=False,
        narrow_locked=False,
        dial_hz=50_050_000.0,
        has_live_cat=True,
        gear_id="G2",
        carrier_hz=1500.0,
        tx_kind="dgram",
    )
    assert not dec_6_cw.allowed and "CW-only" in dec_6_cw.reason

    dec_6_ok = evaluate_tx_policy(
        unattended=False,
        narrow_locked=False,
        dial_hz=50_320_000.0,
        has_live_cat=True,
        gear_id="G4",
        carrier_hz=1500.0,
        tx_kind="dgram",
    )
    assert dec_6_ok.allowed
    print("  [PASS] 160m-6m QSY presets, ADIF mapping, and Part 97 60m/6m checks")


def main() -> None:
    print("=== Running open-hf-2800 beta.9 UX, CW ID & 160m-6m Band Test Suite ===")
    test_cw_id_generator_waveform_and_part97_limits()
    test_cw_id_disconnect_periodic_and_opt_out()
    test_api_abort_set_cw_id_and_cw_id_now()
    test_160m_to_6m_qsy_presets_adif_and_part97_60m_6m()
    print("=== ALL BETA.9 TESTS PASSED ===")


if __name__ == "__main__":
    main()
