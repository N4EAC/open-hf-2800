"""Regression tests for GitHub issue #62 (shared-radio interlock, idle ID, dead-peer retries, Winlink hangup)."""

from __future__ import annotations

import socket
import sys
import time
from pathlib import Path

import numpy as np

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from open_hf_l2.callsign import CallsignAddress
from open_hf_l2.frames import FrameType, L2Frame, pack_l2_frame
from open_hf_l2.link_engine import LinkBusyError, OpenHFLinkEngine
from open_hf_l2.phy_bridge import HARQRxResult
from open_hf_l2.rig_io import HFChannelConditions, RxBurstPacket, SimHFChannelHub
from open_hf_l2.winlink_shim import WinlinkTncShim


def _make_rx_ok() -> HARQRxResult:
    return HARQRxResult(
        detected=True,
        header_ok=True,
        payload_ok=True,
        header=None,
        payload=b"",
        rv=0,
        harq_combined=False,
        harq_rv_count=1,
        next_rv_needed=0,
        total_cfo_hz=0.0,
        sro_ppm=0.0,
        est_snr_db=20.0,
        evm_db=-18.0,
    )


def _make_pkt(samples: np.ndarray | None = None, carrier_hz: float = 1500.0) -> RxBurstPacket:
    arr = np.zeros(0, dtype=np.complex128) if samples is None else samples
    return RxBurstPacket(samples=arr, is_baseband=True, fs_hz=19200.0, timestamp=time.monotonic(), carrier_hz=carrier_hz)


def _wait_until(pred, timeout: float = 5.0, step: float = 0.02) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if pred():
            return True
        time.sleep(step)
    return bool(pred())


def _recv_lines_until(sock: socket.socket, pred, timeout: float = 3.0) -> list[str]:
    buf = bytearray()
    lines: list[str] = []
    deadline = time.monotonic() + timeout
    sock.settimeout(0.1)
    while time.monotonic() < deadline:
        try:
            chunk = sock.recv(1024)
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
                    lines.append(line)
            if pred(lines):
                return lines
        except socket.timeout:
            if pred(lines):
                return lines
    return lines


def test_periodic_id_does_not_fire_while_idle_or_after_abort() -> None:
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=22.0, tr_turnaround_sec=0.01))
    rig = hub.register("KG9NI-1")
    eng = OpenHFLinkEngine("KG9NI-1", rig, id_interval_sec=0.05, cw_id_enabled=False)

    # Even with overdue tx_since_last_id while IDLE, _run_tick must not queue or send ID_FRAME.
    eng.id_tracker.record_tx(now=time.monotonic() - 600.0, included_explicit_id=False)
    eng._run_tick()
    assert eng.frames_tx == 0
    assert not eng._pending_control_tx

    # Active CONNECTED session DOES send periodic ID_FRAME.
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("K5DAT-7")
        eng.session_id = 0x1234
    eng._run_tick()
    assert eng.frames_tx == 1

    # Un-ID'd traffic followed by abort() clears pending ID debt and stays strictly silent.
    eng.id_tracker.record_tx(now=time.monotonic() - 600.0, included_explicit_id=False)
    eng.abort()
    assert eng.state == "IDLE"
    assert not eng.id_tracker.id_due_eot()
    assert eng._last_disconnected_session is None
    eng._run_tick()
    assert eng.frames_tx == 1


def test_disconnect_holds_idle_until_eot_id_finishes() -> None:
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=22.0, tr_turnaround_sec=0.01))
    rig = hub.register("KG9NI-1")
    eng = OpenHFLinkEngine("KG9NI-1", rig, cw_id_enabled=False)
    states: list[str] = []
    eng.on_state_change = lambda st, _peer: states.append(st)

    # 1. Peer DISCONNECT with un-ID'd TX holds DISCONNECTING until EOT ID_FRAME transmits.
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("K5DAT-7")
        eng.session_id = 0x4321
        eng._session_had_tx = True
        eng.id_tracker.record_tx(now=time.monotonic(), included_explicit_id=False)

    disc = L2Frame(
        ftype=FrameType.DISCONNECT,
        src=CallsignAddress.parse("K5DAT-7"),
        dst=CallsignAddress.parse("KG9NI-1"),
        seq=1,
        session_id=0x4321,
    )
    tx_disc = eng.phy.encode_harq_burst(pack_l2_frame(disc), gear_id="G1", callsign="K5DAT-7", seq_num=1, rv=0)
    eng._handle_rx_packet(_make_pkt(tx_disc.baseband_iq, 1500.0))
    assert eng.state == "DISCONNECTING"
    assert states == ["DISCONNECTING"]
    assert eng.frames_tx == 0

    eng._run_tick()
    assert eng.frames_tx == 1
    assert eng.state == "IDLE"
    assert states == ["DISCONNECTING", "IDLE"]

    # 2. Local disconnect with CW ID enabled stays DISCONNECTING until CW ID completes or is disabled.
    states.clear()
    eng.set_cw_id_enabled(True)
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("K5DAT-7")
        eng.session_id = 0x5678
        eng._session_had_tx = True
    eng.disconnect()
    eng._run_tick()  # sends DISCONNECT, queues CW ID
    assert eng.state == "DISCONNECTING"
    assert states == []
    eng._run_tick()  # sends EOT CW ID, then transitions to IDLE
    assert eng.cw_id_tx_count == 1
    assert eng.state == "IDLE"
    assert states == ["IDLE"]

    # 3. Disabling CW ID while waiting in DISCONNECTING transitions cleanly to IDLE.
    states.clear()
    eng.set_cw_id_enabled(True)
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("K5DAT-7")
        eng.session_id = 0x7777
        eng._session_had_tx = True
    eng.disconnect()
    eng._run_tick()
    assert eng.state == "DISCONNECTING"
    eng.set_cw_id_enabled(False)
    assert eng.state == "IDLE"
    assert states == ["IDLE"]


def test_dead_peer_timeout_caps_retries_and_jumps_to_g0() -> None:
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=22.0, tr_turnaround_sec=0.0))
    rig = hub.register("K5DAT-7")
    eng = OpenHFLinkEngine(
        "K5DAT-7",
        rig,
        narrow_only=True,
        initial_gear="N3",
        min_gear="G0",
        max_gear="N3",
        control_gear="N1",
        ack_timeout_sec=0.01,
        max_harq_attempts=5,
        max_link_timeouts=3,
        cw_id_enabled=False,
    )
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("KG9NI-1")
        eng.session_id = 0x9999
        eng.connect_originator = "local"
        eng.acm.reset_to("N3")

    eng.open_stream(5, name="winlink-b2f", compressible=False)
    eng.send_stream_data(5, b"*** Disconnected from BBS\r\n", compressible=False)

    gears_tried: list[str] = []
    states_seen: list[str] = []
    session_tx: int | None = None
    for _ in range(30):
        if not states_seen or states_seen[-1] != eng.state:
            states_seen.append(eng.state)
        if eng.state != "CONNECTED" and session_tx is None:
            session_tx = eng.frames_tx
        if eng.state == "IDLE":
            break
        if eng._in_flight is not None:
            gears_tried.append(eng._in_flight.gear_id)
            eng._in_flight.last_tx_time = 0.0
        eng._run_tick()

    assert eng.state == "IDLE"
    assert eng.last_disconnect_reason == "timeout"
    assert session_tx is not None and session_tx <= 9, f"Expected <=9 bursts on vanished N3 peer (not 20!), got {session_tx}"
    assert "G0" in gears_tried, f"Expected final cycle to probe G0, tried {gears_tried}"
    # § 97.119(a): the un-ID'd session DATA is followed by exactly one EOT ID_FRAME, sent while DISCONNECTING.
    assert eng.frames_tx == session_tx + 1, "a timed-out session must send its end-of-communication ID"
    assert eng.id_tracker.id_count == 1
    assert "DISCONNECTING" in states_seen, f"timeout must hold DISCONNECTING until the EOT ID is sent: {states_seen}"
    assert not eng.id_tracker.id_due_eot()


def test_dead_peer_with_one_link_timeout_still_tries_the_survival_floor() -> None:
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=22.0, tr_turnaround_sec=0.0))
    rig = hub.register("K5DAT-7")
    eng = OpenHFLinkEngine(
        "K5DAT-7",
        rig,
        narrow_only=True,
        initial_gear="N3",
        min_gear="G0",
        max_gear="N3",
        control_gear="N1",
        ack_timeout_sec=0.01,
        max_harq_attempts=3,
        max_link_timeouts=1,
        cw_id_enabled=False,
    )
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("KG9NI-1")
        eng.session_id = 0x9998
        eng.connect_originator = "local"
        eng.acm.reset_to("N3")
    eng.open_stream(5, name="winlink-b2f", compressible=False)
    eng.send_stream_data(5, b"*** Disconnected\r\n", compressible=False)
    gears_tried: list[str] = []
    for _ in range(30):
        if eng.state != "CONNECTED":
            break
        if eng._in_flight is not None:
            gears_tried.append(eng._in_flight.gear_id)
            eng._in_flight.last_tx_time = 0.0
        eng._run_tick()
    assert eng.state != "CONNECTED"
    assert "G0" in gears_tried, f"--max-link-timeouts 1 must still try the survival floor: {gears_tried}"


def test_listen_off_and_winlink_ctrl_hangup_and_cwid() -> None:
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=22.0, tr_turnaround_sec=0.01))
    rig = hub.register("KG9NI-1")
    eng = OpenHFLinkEngine("KG9NI-1", rig, ack_timeout_sec=5.0, cw_id_enabled=True)
    eng.configure_beacon("EN52jw", pwr_dbm=40, interval_sec=0.01, narrow_mode=True)
    with eng._lock:
        eng._beacon_cfg["next_tx_mono"] = time.monotonic() - 10.0
        eng._last_disconnected_session = ("K5DAT-7", 0x2222, time.monotonic())

    # LISTEN OFF suppresses stale-DATA DISCONNECT reply and periodic auto-beacons.
    eng.set_accept_inbound_connects(False)
    stale = L2Frame(
        ftype=FrameType.DATA,
        src=CallsignAddress.parse("K5DAT-7"),
        dst=CallsignAddress.parse("KG9NI-1"),
        seq=4050,
        session_id=0x2222,
    )
    with eng._lock:
        eng._maybe_reply_stale_disconnect_locked(stale, _make_rx_ok(), _make_pkt())
        assert not eng._pending_control_tx
    eng._run_tick()
    assert eng.frames_tx == 0

    # LISTEN OFF must also suppress stateless PING / ACK_REQ datagram auto-ACK replies.
    from open_hf_l2.frames import make_flags
    ping = L2Frame(
        ftype=FrameType.DGRAM,
        src=CallsignAddress.parse("K5DAT-7"),
        dst=CallsignAddress.parse("KG9NI-1"),
        seq=500,
        stream_id=0,
        flags=make_flags(ack_req=True),
        payload=b"PING",
    )
    tx_ping = eng.phy.encode_harq_burst(pack_l2_frame(ping), gear_id="G1", callsign="K5DAT-7", seq_num=500, rv=0)
    eng._handle_rx_packet(_make_pkt(tx_ping.baseband_iq, 1500.0))
    assert not eng._pending_control_tx, "LISTEN OFF must suppress PING / ACK_REQ auto-replies"

    # LISTEN ON allows stale-DATA DISCONNECT reply for graceful disconnects.
    eng.set_accept_inbound_connects(True)
    with eng._lock:
        eng._maybe_reply_stale_disconnect_locked(stale, _make_rx_ok(), _make_pkt())
        assert len(eng._pending_control_tx) == 1
        assert eng._pending_control_tx[0].frame.ftype == FrameType.DISCONNECT
        eng._pending_control_tx.clear()

    # Winlink CWID command + control-socket hangup abort
    tnc = WinlinkTncShim(eng, host="127.0.0.1", ctrl_port=0, data_port=0)
    tnc.start()
    try:
        assert tnc._exec_tnc_command("CWID OFF")[0] == "OK"
        assert eng.cw_id_enabled is False
        assert tnc._exec_tnc_command("CWID ON")[0] == "OK"
        assert eng.cw_id_enabled is True
        assert tnc._exec_tnc_command("CWID BOGUS")[0] == "WRONG"

        ctrl = socket.create_connection(("127.0.0.1", tnc.bound_ctrl_port), timeout=2.0)
        ctrl.sendall(b"CONNECT KG9NI-1 K5DAT-7\r")
        resp_lines = _recv_lines_until(ctrl, lambda ls: "OK" in ls, timeout=2.0)
        assert "OK" in resp_lines
        assert _wait_until(lambda: eng.state == "CONNECTING", timeout=2.0)
        # Close control TCP socket without sending ABORT -> engine must abort back to IDLE
        ctrl.close()
        assert _wait_until(lambda: eng.state == "IDLE", timeout=2.0)

        # Transient read-only STATUS probe must NOT abort a native non-Winlink session
        eng.connect("W7AW")
        assert eng.state == "CONNECTING"
        probe = socket.create_connection(("127.0.0.1", tnc.bound_ctrl_port), timeout=2.0)
        probe.sendall(b"STATUS\r")
        assert any(l.startswith("STATUS ") for l in _recv_lines_until(probe, lambda ls: any(x.startswith("STATUS ") for x in ls)))
        probe.close()
        time.sleep(0.15)
        assert eng.state == "CONNECTING"

        # Data a TNC client writes into a session it did not set up does not make that session its
        # own: hanging up afterwards must not abort the operator's session.
        c2 = socket.create_connection(("127.0.0.1", tnc.bound_ctrl_port), timeout=2.0)
        c2.sendall(b"STATUS\r")
        assert any(l.startswith("STATUS ") for l in _recv_lines_until(c2, lambda ls: any(x.startswith("STATUS ") for x in ls)))
        d = socket.create_connection(("127.0.0.1", tnc.bound_data_port), timeout=2.0)
        d.sendall(b"hello")
        time.sleep(0.15)
        d.close()
        c2.close()
        time.sleep(0.2)
        assert eng.state == "CONNECTING", "a client that only wrote data must not abort a GUI session"

        # Malformed CONNECT returns WRONG and does not leak Winlink ownership or crash ctrl thread.
        c_bad = socket.create_connection(("127.0.0.1", tnc.bound_ctrl_port), timeout=2.0)
        c_bad.sendall(b"CONNECT KG9NI-1 BAD!!CALL\r")
        assert "WRONG" in _recv_lines_until(c_bad, lambda ls: "WRONG" in ls)
        c_bad.close()
        time.sleep(0.15)
        assert eng.state == "CONNECTING", "invalid CONNECT must not claim ownership or abort native session"

        # A valid CONNECT while the operator's session is up is refused: no silent takeover (the old peer
        # would repeat DATA with no DISCONNECT) and no ownership on hangup. Mirrors Rust step 6b.
        c6 = socket.create_connection(("127.0.0.1", tnc.bound_ctrl_port), timeout=2.0)
        c6.sendall(b"CONNECT KG9NI-1 K5DAT-7\r")
        r6 = _recv_lines_until(c6, lambda ls: "WRONG" in ls or "OK" in ls)
        assert "WRONG" in r6, f"CONNECT during a live session must be refused, got {r6}"
        c6.close()
        time.sleep(0.15)
        assert eng.state == "CONNECTING" and eng.peer_addr is not None and eng.peer_addr.format() == "W7AW"
        try:
            eng.connect("K5DAT-7")
            raise AssertionError("engine connect() must refuse while a session is up")
        except LinkBusyError:
            pass
        eng.abort()

        # Host sends DISCONNECT then hangs up while the DISCONNECT is still queued: teardown must finish
        # (peer told, EOT ID sent) instead of being aborted. Mirrors Rust step 8.
        c7 = socket.create_connection(("127.0.0.1", tnc.bound_ctrl_port), timeout=2.0)
        c7.sendall(b"CONNECT KG9NI-1 K5DAT-7\r")
        assert "OK" in _recv_lines_until(c7, lambda ls: "OK" in ls)
        assert _wait_until(lambda: eng.state == "CONNECTING", timeout=2.0)
        c7.sendall(b"DISCONNECT\r")
        assert _wait_until(lambda: eng.state == "DISCONNECTING", timeout=2.0)
        c7.close()
        time.sleep(0.2)
        assert eng.state == "DISCONNECTING", "hanging up during DISCONNECTING must not ABORT the teardown"
        assert any(c.frame.ftype == FrameType.DISCONNECT for c in eng._pending_control_tx), \
            "the queued DISCONNECT must survive the host hanging up"
        eng.abort()

        # LISTEN OFF must not outlive the client that sent it (it also pauses beacons, SACKs, relays).
        status_flags: list[bool] = []
        prev_cb = eng.on_status_update
        eng.on_status_update = lambda st: (status_flags.append(bool(st.get("accept_inbound_connects", True))), prev_cb(st) if prev_cb else None)
        c3 = socket.create_connection(("127.0.0.1", tnc.bound_ctrl_port), timeout=2.0)
        c3.sendall(b"LISTEN OFF\r")
        assert "OK" in _recv_lines_until(c3, lambda ls: "OK" in ls)
        assert eng.accept_inbound_connects is False
        assert eng.get_status()["accept_inbound_connects"] is False
        assert False in status_flags, "LISTEN OFF must push an immediate status update"
        c3.close()
        assert _wait_until(lambda: eng.accept_inbound_connects and eng.get_status()["accept_inbound_connects"] is True, timeout=2.0), \
            "LISTEN OFF must be cleared when the last TNC control client disconnects"
        assert status_flags[-1] is True, "restoring LISTEN ON on client hangup must push a status update"

        # Outbound CONNECT timeout with CW ID enabled transitions CONNECTING -> DISCONNECTING -> IDLE
        # and must still emit CANCELPENDING followed by DISCONNECTED.
        hub_to = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=22.0, tr_turnaround_sec=0.01))
        rig_to = hub_to.register("KG9NI-2")
        eng_to = OpenHFLinkEngine(
            "KG9NI-2", rig_to, ack_timeout_sec=0.05, max_harq_attempts=1, max_link_timeouts=1, cw_id_enabled=True
        )
        tnc_to = WinlinkTncShim(eng_to, host="127.0.0.1", ctrl_port=0, data_port=0)
        tnc_to.start()
        eng_to.start()
        try:
            c5 = socket.create_connection(("127.0.0.1", tnc_to.bound_ctrl_port), timeout=2.0)
            c5.sendall(b"CONNECT KG9NI-2 K5DAT-7\r")
            ev5 = _recv_lines_until(c5, lambda ls: "DISCONNECTED" in ls, timeout=6.0)
            assert "PENDING" in ev5, f"expected PENDING, got {ev5}"
            assert "CANCELPENDING" in ev5, f"expected CANCELPENDING across DISCONNECTING CW ID, got {ev5}"
            assert "DISCONNECTED" in ev5, f"expected DISCONNECTED, got {ev5}"
            c5.close()
        finally:
            tnc_to.stop()
            eng_to.stop()
    finally:
        tnc.stop()
        eng.abort()


def test_simultaneous_duplicate_disconnect_manual_cw_and_unattended_connect_wedge() -> None:
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=22.0, tr_turnaround_sec=0.01))
    rig = hub.register("KG9NI-1")
    eng = OpenHFLinkEngine("KG9NI-1", rig, cw_id_enabled=False)
    states: list[str] = []
    eng.on_state_change = lambda st, _peer: states.append(st)

    # 1. Simultaneous disconnect + leftover session_bound SACK -> zero post-IDLE TX leak.
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("K5DAT-7")
        eng.session_id = 0x1111
        eng._session_had_tx = True
        eng.id_tracker.record_tx(now=time.monotonic(), included_explicit_id=False)
        sack = L2Frame(ftype=FrameType.SACK, src=eng.local_addr, dst=eng.peer_addr, seq=9, session_id=0x1111)
        eng._queue_control_tx(sack, "G1", 1500.0, session_bound=True)
    eng.disconnect()
    eng.disconnect()  # duplicate disconnect while DISCONNECTING is a no-op
    assert len(eng._pending_control_tx) == 1

    disc = L2Frame(
        ftype=FrameType.DISCONNECT,
        src=CallsignAddress.parse("K5DAT-7"),
        dst=CallsignAddress.parse("KG9NI-1"),
        seq=1,
        session_id=0x1111,
    )
    tx_disc = eng.phy.encode_harq_burst(pack_l2_frame(disc), gear_id="G1", callsign="K5DAT-7", seq_num=1, rv=0)
    eng._handle_rx_packet(_make_pkt(tx_disc.baseband_iq, 1500.0))
    assert eng.state == "DISCONNECTING"
    assert len(eng._pending_control_tx) == 1 and eng._pending_control_tx[0].frame.ftype == FrameType.ID_FRAME

    # Duplicate disconnect() with peer_addr==None must stay DISCONNECTING.
    eng.disconnect()
    assert eng.state == "DISCONNECTING"

    eng._run_tick()
    assert eng.state == "IDLE"
    assert eng.frames_tx == 1
    assert not eng._pending_control_tx
    eng._run_tick()
    assert eng.frames_tx == 1

    # 2. Manual send_cw_id_now() during DISCONNECTING CW hold inherits ends_disconnect (no wedge).
    states.clear()
    eng.set_cw_id_enabled(True)
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("K5DAT-7")
        eng.session_id = 0x2222
        eng._session_had_tx = True
    eng.disconnect()
    eng._run_tick()  # sends DISCONNECT, queues disconnect CW ID
    assert eng.state == "DISCONNECTING"
    eng.send_cw_id_now("DE KG9NI-1")
    assert eng._pending_cw_id is not None and eng._pending_cw_id[4] is True
    eng._run_tick()
    assert eng.state == "IDLE"
    assert states == ["IDLE"]

    # 3. abort() after disconnect() clears _last_disconnected_session.
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("K5DAT-7")
        eng.session_id = 0x3333
    eng.disconnect()
    assert eng._last_disconnected_session is not None
    eng.abort()
    assert eng._last_disconnected_session is None

    # 4. Rejected unattended inbound CONNECT during DISCONNECTING must not wipe EOT ID_FRAME,
    #    and remote-originated EOT ID_FRAME keeps is_interrogation_reply=True.
    hub_u = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=22.0, tr_turnaround_sec=0.01))
    rig_u = hub_u.register("KG9NI-1")
    eng_u = OpenHFLinkEngine("KG9NI-1", rig_u, unattended=True, cw_id_enabled=False)
    with eng_u._lock:
        eng_u.state = "CONNECTED"
        eng_u.peer_addr = CallsignAddress.parse("K5DAT-7")
        eng_u.session_id = 0x4444
        eng_u.connect_originator = "remote"
        eng_u._session_had_tx = True
        eng_u.id_tracker.record_tx(now=time.monotonic(), included_explicit_id=False)
    disc_u = L2Frame(
        ftype=FrameType.DISCONNECT,
        src=CallsignAddress.parse("K5DAT-7"),
        dst=CallsignAddress.parse("KG9NI-1"),
        seq=2,
        session_id=0x4444,
    )
    tx_disc_u = eng_u.phy.encode_harq_burst(pack_l2_frame(disc_u), gear_id="G1", callsign="K5DAT-7", seq_num=2, rv=0)
    eng_u._handle_rx_packet(_make_pkt(tx_disc_u.baseband_iq, 1500.0))
    assert eng_u.state == "DISCONNECTING"
    assert len(eng_u._pending_control_tx) == 1 and eng_u._pending_control_tx[0].is_interrogation_reply is True

    conn_u = L2Frame(
        ftype=FrameType.CONNECT,
        src=CallsignAddress.parse("W7AW"),
        dst=CallsignAddress.parse("KG9NI-1"),
        seq=77,
        session_id=0x5555,
    )
    tx_conn_u = eng_u.phy.encode_harq_burst(pack_l2_frame(conn_u), gear_id="G1", callsign="W7AW", seq_num=77, rv=0)
    eng_u._handle_rx_packet(_make_pkt(tx_conn_u.baseband_iq, 1500.0))
    assert eng_u.state == "DISCONNECTING"
    assert len(eng_u._pending_control_tx) == 1, "rejected unattended CONNECT must not wipe queued EOT ID_FRAME"


def test_connected_session_bypasses_passive_busy_and_dead_peer_busy_skips_delayed_eot() -> None:
    """VARA HF / PACTOR LBT semantics + no delayed EOT ID_FRAME after dead_peer_busy_timeout (#62)."""
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=22.0, tr_turnaround_sec=0.01))
    be = hub.register("KG9NI-1")
    # KG9NI's #62 contacts were 500 Hz narrow sessions (N1 control gear).
    eng = OpenHFLinkEngine(
        "KG9NI-1",
        be,
        cw_id_enabled=False,
        ack_timeout_sec=6.0,
        max_link_timeouts=3,
        narrow_only=True,
    )

    # 1. Connected DATA transmits despite passive passband BUSY (not an active OHF burst).
    with eng._lock:
        eng.session_carrier_hz = 1700.0
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("K5DAT-7")
        eng.session_id = 0x1111
        eng._last_peer_rx_mono = time.monotonic()
    eng.open_stream(1, "winlink-b2f", compressible=False)
    eng.send_stream_data(1, b"73 de KG9NI\r")

    be.forced_rx_active = True
    be.forced_burst_active = False
    eng._run_tick()
    assert eng.frames_tx == 1, "Connected DATA must transmit despite passive passband BUSY"
    assert eng._busy_tx_wait_since == 0.0, "passive BUSY must not arm dead_peer_busy_timeout while CONNECTED"

    # 2. Connected DATA defers when an active incoming OHF burst is in progress.
    with eng._lock:
        eng._in_flight = None
    eng.send_stream_data(1, b"more")
    be.forced_burst_active = True
    eng._run_tick()
    assert eng.frames_tx == 1, "Connected DATA must defer while an active OHF burst is in progress"

    # 3. dead_peer_busy_timeout drops directly to IDLE with zero delayed EOT ID_FRAME / CW ID.
    with eng._lock:
        eng._session_had_tx = True
        eng.id_tracker.record_tx(now=time.monotonic(), included_explicit_id=False)
        eng._busy_tx_wait_since = time.monotonic() - 37.0
    eng._run_tick()
    assert eng.state == "IDLE", f"expected IDLE on dead_peer_busy_timeout, got {eng.state}"
    assert eng._pending_control_tx == [], "dead_peer_busy_timeout must not queue delayed EOT ID_FRAME"
    assert eng._pending_cw_id is None
    assert eng.frames_tx == 1

    # 4. Outbound CONNECT (not yet connected) STILL obeys full passive BUSY.
    be.forced_burst_active = False
    be.forced_rx_active = True
    eng.connect("K5DAT-7")
    eng._run_tick()
    assert eng.frames_tx == 1, "Outbound CONNECT must still obey passive passband BUSY"
    assert eng._busy_tx_wait_since > 0.0
    with eng._lock:
        eng._busy_tx_wait_since = time.monotonic() - 37.0
    eng._run_tick()
    assert eng.state == "IDLE" and eng._pending_control_tx == []

    # 5. Connected disconnect() and remote handle_disconnect() send DISCONNECT / EOT ID immediately
    #    despite passive passband BUSY.
    tx_before = eng.frames_tx
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("K5DAT-7")
        eng.session_id = 0x2222
        eng._session_had_tx = True
        eng.id_tracker.record_tx(now=time.monotonic(), included_explicit_id=False)
    eng.disconnect()
    assert eng.state == "DISCONNECTING"
    eng._run_tick()
    assert eng.frames_tx == tx_before + 1, "Connected disconnect() must send DISCONNECT despite passive BUSY"
    assert eng.state == "IDLE"

    tx_before_eot = eng.frames_tx
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("K5DAT-7")
        eng.session_id = 0x3333
        eng._session_had_tx = True
        eng.id_tracker.record_tx(now=time.monotonic(), included_explicit_id=False)
    disc_rx = L2Frame(
        ftype=FrameType.DISCONNECT,
        src=CallsignAddress.parse("K5DAT-7"),
        dst=CallsignAddress.parse("KG9NI-1"),
        seq=9,
        session_id=0x3333,
    )
    tx_disc = eng.phy.encode_harq_burst(pack_l2_frame(disc_rx), gear_id="G1", callsign="K5DAT-7", seq_num=9, rv=0)
    eng._handle_rx_packet(_make_pkt(tx_disc.baseband_iq, 1500.0))
    assert eng.state == "DISCONNECTING"
    eng._run_tick()
    assert eng.frames_tx == tx_before_eot + 1, "Remote DISCONNECT EOT ID must send immediately despite passive BUSY"
    assert eng.state == "IDLE"


def _connected_engine(narrow: bool) -> tuple[OpenHFLinkEngine, object]:
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=22.0, tr_turnaround_sec=0.01))
    be = hub.register("KG9NI-1")
    eng = OpenHFLinkEngine(
        "KG9NI-1", be, cw_id_enabled=False, ack_timeout_sec=6.0, max_link_timeouts=3, narrow_only=narrow
    )
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("K5DAT-7")
        eng.session_id = 0x4444
        eng.session_carrier_hz = 1700.0 if narrow else 1500.0
        eng._last_peer_rx_mono = time.monotonic()
    eng.open_stream(1, "winlink-b2f", compressible=False)
    return eng, be


def test_connected_session_defers_only_to_bursts_on_its_own_slot() -> None:
    """#62: a QSO on another narrow slot of the shared passband must not hold our session."""
    # Narrow session on S3 (1700 Hz) while another QSO runs on S1 (600 Hz).
    eng, be = _connected_engine(True)
    be.forced_burst_active = True
    be.forced_burst_span = (600.0, True)
    eng.send_stream_data(1, b"73 de KG9NI\r")
    eng._run_tick()
    assert eng.frames_tx == 1, "a burst on another narrow slot must not hold our DATA"
    assert eng._busy_tx_wait_since == 0.0, "a burst on another slot must not arm dead_peer_busy_timeout"
    with eng._lock:
        eng._in_flight = None
    eng.disconnect()
    eng._run_tick()
    assert eng.frames_tx == 2, "teardown DISCONNECT must not wait for another slot's burst"

    # A burst on our own slot (with a little CFO) still holds DATA.
    eng, be = _connected_engine(True)
    be.forced_burst_active = True
    be.forced_burst_span = (1710.0, True)
    eng.send_stream_data(1, b"more")
    eng._run_tick()
    assert eng.frames_tx == 0, "a burst on our own slot must hold DATA"
    be.forced_burst_active = False
    be.forced_burst_span = None
    eng._run_tick()
    assert eng.frames_tx == 1

    # A Wide session fills the passband: passband BUSY is in-band, so DATA keeps full LBT, and a
    # narrow burst anywhere in the passband overlaps it.
    eng, be = _connected_engine(False)
    be.forced_rx_active = True
    eng.send_stream_data(1, b"wide")
    eng._run_tick()
    assert eng.frames_tx == 0, "Wide CONNECTED DATA must still obey passband BUSY"
    be.forced_rx_active = False
    be.forced_burst_active = True
    be.forced_burst_span = (600.0, True)
    eng._run_tick()
    assert eng.frames_tx == 0, "a narrow burst inside a Wide session's band must hold it"
    be.forced_burst_active = False
    be.forced_burst_span = None
    eng._run_tick()
    assert eng.frames_tx == 1

    # Remote DISCONNECT on a non-1500 Hz narrow slot (S1, 600 Hz): EOT ID_FRAME must check burst
    # overlap against its own 600 Hz slot, not the default 1500 Hz carrier.
    eng, be = _connected_engine(True)
    with eng._lock:
        eng.session_carrier_hz = 600.0
        eng._session_had_tx = True
        eng.id_tracker.record_tx(now=time.monotonic(), included_explicit_id=False)
    disc_rx = L2Frame(
        ftype=FrameType.DISCONNECT,
        src=CallsignAddress.parse("K5DAT-7"),
        dst=CallsignAddress.parse("KG9NI-1"),
        seq=12,
        session_id=0x4444,
    )
    tx_disc = eng.phy.encode_harq_burst(pack_l2_frame(disc_rx), gear_id="N1", callsign="K5DAT-7", seq_num=12, rv=0)
    eng._handle_rx_packet(_make_pkt(tx_disc.baseband_iq, 600.0))
    assert eng.state == "DISCONNECTING"
    be.forced_burst_active = True
    be.forced_burst_span = (600.0, True)
    eng._run_tick()
    assert eng.frames_tx == 0, "a burst on our 600 Hz slot must hold the 600 Hz EOT ID"
    assert eng.state == "DISCONNECTING"
    be.forced_burst_span = (1500.0, True)
    eng._run_tick()
    assert eng.frames_tx == 1, "a burst on 1500 Hz must not hold a 600 Hz EOT ID"
    assert eng.state == "IDLE"


def test_dead_peer_busy_timeout_traces_skipped_eot_id() -> None:
    """#62: skipping an owed § 97.119 EOT ID after dead_peer_busy_timeout leaves an audit trace."""
    eng, be = _connected_engine(True)
    traces: list[str] = []
    eng.on_trace = traces.append
    with eng._lock:
        eng._session_had_tx = True
        eng.id_tracker.record_tx(now=time.monotonic(), included_explicit_id=False)
    eng.send_stream_data(1, b"x")
    be.forced_burst_active = True
    be.forced_burst_span = (1700.0, True)
    eng._run_tick()
    with eng._lock:
        eng._busy_tx_wait_since = time.monotonic() - 37.0
    eng._run_tick()
    assert eng.state == "IDLE"
    assert any("EOT station ID skipped" in m for m in traces), traces


if __name__ == "__main__":
    test_periodic_id_does_not_fire_while_idle_or_after_abort()
    test_disconnect_holds_idle_until_eot_id_finishes()
    test_dead_peer_timeout_caps_retries_and_jumps_to_g0()
    test_dead_peer_with_one_link_timeout_still_tries_the_survival_floor()
    test_listen_off_and_winlink_ctrl_hangup_and_cwid()
    test_simultaneous_duplicate_disconnect_manual_cw_and_unattended_connect_wedge()
    test_connected_session_bypasses_passive_busy_and_dead_peer_busy_skips_delayed_eot()
    test_connected_session_defers_only_to_bursts_on_its_own_slot()
    test_dead_peer_busy_timeout_traces_skipped_eot_id()
    print("[PASS] test_issue62_shared_radio")
