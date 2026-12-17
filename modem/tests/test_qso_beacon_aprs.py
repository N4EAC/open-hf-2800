"""Comprehensive verification tests for open-hf-2800 QSO/POTA/Contest, N1-N3 Narrow, Micro-Beacons, APRS & UTF-8."""

from __future__ import annotations

import codecs
from pathlib import Path
import sys
import tempfile
import time
import numpy as np

_MODEM_DIR = Path(__file__).resolve().parents[1]
_REPO_ROOT = _MODEM_DIR.parent
for _p in (_MODEM_DIR, _REPO_ROOT / "sim", _REPO_ROOT / "bench"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_sim.channels import apply_watterson_channel, generate_noise, pep_noise_variance_per_sample
from open_hf_sim.config import CHANNEL_PRESETS, QRNConfig
from open_hf_bench.audio_io import AUDIO_FS_HZ, BASEBAND_FS_HZ
from open_hf_bench.framing import (
    BeaconCaps,
    BeaconInfo,
    BurstHeader,
    pack_header,
    unpack_header,
)
from open_hf_l2.acm import ACMController, NARROW_GEAR_LADDER, recommend_narrow_gear_for_snr
from open_hf_l2.api_server import L2ApiClient, L2ApiServer
from open_hf_l2.callsign import CallsignAddress, pack_callsign_6b, unpack_callsign_6b
from open_hf_l2.frames import FrameType, L2Frame, StreamID, make_flags, pack_l2_frame, unpack_l2_frame
from open_hf_l2.link_engine import OpenHFLinkEngine
from open_hf_l2.phy_bridge import HARQPhyModem
from open_hf_l2.qso import (
    QsoMessage,
    append_adif_log,
    format_adif_record,
    format_aprs_tnc2,
    format_qso_human,
    gear_1cw_user_bytes,
    pack_qso_cbor,
    unpack_qso_cbor,
)
from open_hf_l2.qso_cli import QsoSessionState
from open_hf_l2.rig_io import HFChannelConditions, MultiSlotBurstDetector, SimHFChannelHub


def test_n1_n2_n3_narrow_gears_and_narrow_acm() -> None:
    phy = HARQPhyModem()
    for gid in ("N1", "N2", "N3"):
        msg = f"POTA US-1234 599 OR 73 🌲 ({gid})".encode("utf-8")
        tx = phy.encode_harq_burst(msg, gear_id=gid, callsign="NT7S", seq_num=42, rv=0, carrier_hz=1150.0)
        assert tx.header.narrow_mode is True
        assert tx.header.gear_id == gid
        assert tx.spectrum.obw_99_hz < 500.0, f"{gid} OBW {tx.spectrum.obw_99_hz:.1f} Hz exceeded 500 Hz!"

        pad = np.zeros(int(0.25 * AUDIO_FS_HZ), dtype=np.float64)
        rx = phy.decode_harq_usb_audio(np.concatenate([pad, tx.usb_audio, pad]), carrier_hz=1150.0, mode="narrow")
        assert rx.detected and rx.header_ok and rx.payload_ok, f"{gid} decode failed!"
        assert rx.header is not None and rx.header.gear_id == gid
        assert rx.payload == msg

    # Verify narrow-only ACM ladder (calibrated on narrow 400-baud est_snr_db scale) & compact binary SACK
    acm = ACMController(initial_gear="G0", narrow_only=True)
    assert acm.current_gear.gear_id == "G0"
    assert recommend_narrow_gear_for_snr(-5.0) == "G0"
    assert recommend_narrow_gear_for_snr(4.0) == "G0"
    assert recommend_narrow_gear_for_snr(7.0) == "N1"
    assert recommend_narrow_gear_for_snr(12.0) == "N2"
    assert recommend_narrow_gear_for_snr(16.0) == "N3"

    sack = L2Frame(
        ftype=FrameType.SACK,
        src=CallsignAddress.parse("NT7S"),
        dst=CallsignAddress.parse("W7AW"),
        seq=7,
        meta={"ack_seq": 5, "ok": True, "next_rv": 0, "snr": 9.5, "evm": -14.2, "rec_gear": "N2"},
    )
    raw = pack_l2_frame(sack)
    assert len(raw) == 32  # Exact 32-byte L2 v2 compact binary SACK (1 single G2/N1 codeword!)
    dec = unpack_l2_frame(raw)
    assert dec.is_narrow is True
    assert dec.meta["rec_gear"] == "N2"
    assert dec.meta["ack_seq"] == 5
    print("  [PASS] N1/N2/N3 500 Hz gears (<500 Hz OBW), narrow ACM, and 32B FLAG_NARROW SACK")


def test_header_only_micro_beacon_and_channel_metrics() -> None:
    phy = HARQPhyModem()
    caps = int(BeaconCaps.QRP | BeaconCaps.POTA | BeaconCaps.IGATE | BeaconCaps.SPOTTER)

    # 1. 4-char & 6-char BurstHeader roundtrip
    for grid in ("CN85", "CN85kc", ""):
        hdr = BurstHeader(
            gear_id="G0",
            narrow_mode=True,
            n_payload_blocks=0,
            payload_len=0,
            callsign="NT7S/P",
            seq_num=19,
            is_beacon=True,
            beacon=BeaconInfo(grid=grid, pwr_dbm=37, caps=caps, beacon_seq=19),
        )
        hdr2, ok = unpack_header(pack_header(hdr))
        assert ok and hdr2 is not None and hdr2.is_beacon and hdr2.beacon is not None
        assert hdr2.beacon.grid == grid
        assert hdr2.beacon.pwr_dbm == 37
        assert hdr2.beacon.caps == caps
        assert hdr2.beacon.beacon_seq == 19

    # 2. Full modulated 500 Hz G0 micro-beacon (~3.1 s in L1 v2) + Wide micro-beacon (~0.44 s)
    tx_n = phy.encode_beacon(callsign="NT7S", grid="CN85kc", pwr_dbm=37, caps=caps, seq_num=7, narrow_mode=True)
    assert 2.8 <= tx_n.duration_sec <= 3.4, f"Unexpected Narrow beacon duration: {tx_n.duration_sec:.2f}s"
    assert tx_n.spectrum.obw_99_hz < 500.0

    pad_bb = np.zeros(2400, dtype=np.complex128)
    rx_awgn = phy.decode_harq_baseband(np.concatenate([pad_bb, tx_n.baseband_iq, pad_bb]), mode="narrow")
    assert rx_awgn.detected and rx_awgn.header_ok and rx_awgn.payload_ok
    assert rx_awgn.header is not None and rx_awgn.header.is_beacon and rx_awgn.header.beacon is not None
    assert rx_awgn.header.beacon.grid == "CN85kc"
    assert rx_awgn.header.beacon.pwr_dbm == 37
    assert rx_awgn.header.beacon.caps == caps
    assert rx_awgn.doppler_coherence > 0.95

    # Compare RMS delay spread on AWGN vs 2-path Watterson multipath on Wide beacon
    tx_w = phy.encode_beacon(callsign="NT7S", grid="CN85", pwr_dbm=50, caps=int(BeaconCaps.WIDE), seq_num=8, narrow_mode=False)
    assert 0.35 <= tx_w.duration_sec <= 0.55, f"Unexpected Wide beacon duration: {tx_w.duration_sec:.2f}s"
    sig_w = np.concatenate([pad_bb, tx_w.baseband_iq, pad_bb])
    rx_w_awgn = phy.decode_harq_baseband(sig_w, mode="wide")
    # Median of several fades: in any single one, the second path may be too weak to count
    spreads_mp = []
    for seed in range(9):
        sig_mp = apply_watterson_channel(sig_w, BASEBAND_FS_HZ, CHANNEL_PRESETS["moderate"], np.random.default_rng(seed)).y
        rx_w_mp = phy.decode_harq_baseband(sig_mp, mode="wide")
        assert rx_w_mp.payload_ok
        spreads_mp.append(rx_w_mp.delay_spread_ms)
    spread_mp = float(np.median(spreads_mp))
    assert rx_w_awgn.payload_ok
    assert spread_mp > rx_w_awgn.delay_spread_ms + 0.15, (
        f"Expected higher multipath delay spread: mp={spread_mp:.3f}ms vs awgn={rx_w_awgn.delay_spread_ms:.3f}ms"
    )
    print(
        f"  [PASS] Header-Only Micro-Beacons (Narrow={tx_n.duration_sec:.2f}s, Wide={tx_w.duration_sec:.2f}s) "
        f"& UW delay spread (AWGN={rx_w_awgn.delay_spread_ms:.2f}ms vs MP={spread_mp:.2f}ms)"
    )


def test_multi_slot_500hz_simultaneous_rx() -> None:
    phy = HARQPhyModem()
    msg_a = b"W7AW CN87 599 WA"
    msg_b = "K6XYZ 599 CA 🌲".encode("utf-8")

    # Two hunters call AT THE EXACT SAME TIME on two 500 Hz audio slots (600 Hz and 1700 Hz)!
    tx_a = phy.encode_harq_burst(msg_a, gear_id="N2", callsign="W7AW", seq_num=1, carrier_hz=600.0, peak_dbfs=-6.0)
    tx_b = phy.encode_harq_burst(msg_b, gear_id="N2", callsign="K6XYZ", seq_num=2, carrier_hz=1700.0, peak_dbfs=-6.0)

    max_len = max(len(tx_a.usb_audio), len(tx_b.usb_audio))
    lead = int(0.30 * AUDIO_FS_HZ)
    tail = int(0.60 * AUDIO_FS_HZ)
    mix = np.zeros(lead + max_len + tail, dtype=np.float64)
    mix[lead : lead + len(tx_a.usb_audio)] += tx_a.usb_audio
    mix[lead : lead + len(tx_b.usb_audio)] += tx_b.usb_audio

    det = MultiSlotBurstDetector(fs_audio=AUDIO_FS_HZ, narrow_slots_hz=(600.0, 1150.0, 1700.0, 2250.0), enable_wide=False)
    pkts = []
    step = int(0.05 * AUDIO_FS_HZ)
    for off in range(0, len(mix), step):
        pkts.extend(det.push(mix[off : off + step]))

    decoded: dict[float, tuple[str, bytes]] = {}
    for pkt in pkts:
        rx = phy.decode_harq_usb_audio(pkt.samples, fs_audio=pkt.fs_hz, carrier_hz=pkt.carrier_hz, mode=pkt.mode_hint)
        if rx.header_ok and rx.payload_ok and rx.header is not None:
            decoded[round(pkt.carrier_hz, 0)] = (rx.header.callsign, rx.payload)

    assert decoded.get(600.0) == ("W7AW", msg_a), f"Slot 600 Hz missing/mismatch: {decoded}"
    assert decoded.get(1700.0) == ("K6XYZ", msg_b), f"Slot 1700 Hz missing/mismatch: {decoded}"

    # Also verify rapid sequential slot-hopping across all 4 slots (600->1150->2250->1700->600 Hz)
    # with ZERO adjacent-slot false triggers or 5.5s detector lockups!
    det_hop = MultiSlotBurstDetector(fs_audio=AUDIO_FS_HZ, narrow_slots_hz=(600.0, 1150.0, 1700.0, 2250.0), enable_wide=True)
    rng = np.random.default_rng(77)
    for seq_i, slot_hz in enumerate((600.0, 1150.0, 2250.0, 1700.0, 600.0), 1):
        tx_bcn = phy.encode_beacon(callsign="NT7S", grid="CN85kc", pwr_dbm=37, caps=3, seq_num=seq_i, narrow_mode=True, carrier_hz=slot_hz)
        pad_s = np.zeros(int(0.45 * AUDIO_FS_HZ), dtype=np.float64)
        seg_a = np.concatenate([pad_s, tx_bcn.usb_audio, pad_s]) + rng.normal(0.0, 0.01, len(tx_bcn.usb_audio) + 2 * int(0.45 * AUDIO_FS_HZ))
        hop_pkts = []
        for off in range(0, len(seg_a), step):
            hop_pkts.extend(det_hop.push(seg_a[off : off + step]))
        assert len(hop_pkts) == 1, f"Slot hop @{slot_hz:.0f}Hz expected 1 pkt (0 false triggers), got {len(hop_pkts)}"
        rx_b = phy.decode_harq_usb_audio(hop_pkts[0].samples, fs_audio=hop_pkts[0].fs_hz, carrier_hz=hop_pkts[0].carrier_hz, mode=hop_pkts[0].mode_hint)
        assert rx_b.header_ok and rx_b.payload_ok and rx_b.header is not None and rx_b.header.beacon is not None
        assert rx_b.header.beacon.beacon_seq == seq_i and round(hop_pkts[0].carrier_hz, 0) == slot_hz

    # Regression: RX beacon @2250Hz -> TX reset() -> RX N2 DGRAM @2250Hz must stay 100% coordinate-synced!
    det_hop.reset()
    tx_post = phy.encode_harq_burst(b"testing", gear_id="N2", callsign="NT7S", seq_num=9, rv=0, carrier_hz=2250.0 - 11.1)
    pad_s = np.zeros(int(0.50 * AUDIO_FS_HZ), dtype=np.float64)
    seg_post = np.concatenate([pad_s, tx_post.usb_audio, pad_s]) + rng.normal(0.0, 0.01, len(tx_post.usb_audio) + 2 * int(0.50 * AUDIO_FS_HZ))
    post_pkts = []
    for off in range(0, len(seg_post), step):
        post_pkts.extend(det_hop.push(seg_post[off : off + step]))
    assert len(post_pkts) == 1, f"Post-reset @2250Hz expected 1 pkt, got {len(post_pkts)}"
    rx_post = phy.decode_harq_usb_audio(post_pkts[0].samples, fs_audio=post_pkts[0].fs_hz, carrier_hz=post_pkts[0].carrier_hz, mode=post_pkts[0].mode_hint)
    assert rx_post.header_ok and rx_post.payload_ok and rx_post.payload == b"testing"

    print("  [PASS] Multi-Slot 500 Hz Simultaneous RX + 5-Hop + Post-TX-Reset Zero-Leakage Slot-Hopping!")


def test_connectionless_chase_harq_repeat() -> None:
    phy_tx = HARQPhyModem()
    phy_rx = HARQPhyModem()

    payload = pack_l2_frame(
        L2Frame(
            ftype=FrameType.DGRAM,
            src=CallsignAddress.parse("NT7S"),
            dst=CallsignAddress.parse("W7AW"),
            seq=77,
            stream_id=int(StreamID.RAW_CQ),
            flags=make_flags(eot_id=True),
            payload=b"599 OR US-1234",
        )
    )
    tx0 = phy_tx.encode_harq_burst(payload, gear_id="G3", callsign="NT7S", seq_num=77, rv=0)
    tx3 = phy_tx.encode_harq_burst(payload, gear_id="G3", callsign="NT7S", seq_num=77, rv=3)

    # Corrupt RV0 at low SNR so RV0 alone fails CRC-32 (but header decodes and soft LLRs are buffered),
    # then send Chase RV3 (same seq=77) at the same low SNR so RV0+RV3 soft-combine (+3 dB) and PASS!
    rng = np.random.default_rng(2026)
    pad = np.zeros(1600, dtype=np.complex128)
    s0 = np.concatenate([pad, tx0.baseband_iq, pad])
    s3 = np.concatenate([pad, tx3.baseband_iq, pad])

    # Search a low-SNR point right in the Chase combining window (header OK, RV0 fails, RV0+RV3 passes)
    combined_passed = False
    for snr_try in (4.5, 5.5, 6.5, 7.5):
        phy_rx = HARQPhyModem()
        sigma2 = pep_noise_variance_per_sample(snr_try, fs_hz=BASEBAND_FS_HZ, ref_noise_bw_hz=2500.0)
        n0, _ = generate_noise(len(s0), sigma2, QRNConfig("awgn", enabled=False), rng)
        n3, _ = generate_noise(len(s3), sigma2, QRNConfig("awgn", enabled=False), rng)
        r0 = phy_rx.decode_harq_baseband(s0 + n0, mode="wide")
        if r0.header_ok and not r0.payload_ok:
            r3 = phy_rx.decode_harq_baseband(s3 + n3, mode="wide")
            if r3.payload_ok and r3.harq_combined and r3.harq_rv_count == 2:
                assert r3.payload == payload
                combined_passed = True
                print(f"  [PASS] Connectionless Chase RV0+RV3 soft-combining rescued G3 DGRAM at {snr_try:+.1f} dB!")
                break
    assert combined_passed, "Connectionless Chase RV0+RV3 did not demonstrate soft-combining recovery"


def test_monitor_lbt_cancel_anycast_ack_dedup_and_api() -> None:
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=20.0, cfo_hz=5.0, sro_ppm=0.0))
    b_tx = hub.register("NT7S-7")
    b_ig = hub.register("W7AW-10")
    b_sp = hub.register("K6XYZ")
    b_tx.set_manual_freq_hz(14_065_000.0)
    b_ig.set_manual_freq_hz(14_065_000.0)
    b_sp.set_manual_freq_hz(14_065_000.0)

    e_tx = OpenHFLinkEngine("NT7S-7", b_tx, initial_gear="G2")
    e_ig = OpenHFLinkEngine("W7AW-10", b_ig, initial_gear="G2", auto_ack_anycast_dgrams=True)
    e_sp = OpenHFLinkEngine("K6XYZ", b_sp, initial_gear="G2", monitor_dgrams=False)

    ig_dgrams: list[dict] = []
    sp_dgrams: list[dict] = []
    tx_acks: list[dict] = []
    sp_spots: list[dict] = []
    sp_beacons: list[dict] = []

    e_ig.on_dgram_rx_meta = lambda m: ig_dgrams.append(m)
    e_sp.on_dgram_rx_meta = lambda m: sp_dgrams.append(m)
    e_tx.on_dgram_ack = lambda a: tx_acks.append(a)
    e_sp.on_spot_rx = lambda s: sp_spots.append(s)
    e_sp.on_beacon_rx = lambda b: sp_beacons.append(b)

    api = L2ApiServer(e_tx, host="127.0.0.1", port=0)
    api.start()
    cli = L2ApiClient("127.0.0.1", api.bound_port)

    e_tx.start()
    e_ig.start()
    e_sp.start()
    try:
        # 1. Named anycast addressing check
        for name in ("CQ", "APRS", "IGATE", "#PNWNET"):
            a = CallsignAddress.parse(name)
            assert a.broadcast is True
            assert unpack_callsign_6b(pack_callsign_6b(a)) == a

        # 2. LBT holdoff + DGRAM_CANCEL check
        b_tx.forced_rx_active = True
        r_q = cli.send_dgram("CQ", b"ABORT ME", gear="G2")
        assert r_q["ok"] and r_q["seq"] > 0
        time.sleep(0.15)
        assert e_tx.frames_tx == 0, "LBT failed: DGRAM transmitted while is_rx_active() was True!"
        r_c = cli.cancel_dgrams()
        assert r_c["ok"] and r_c["cancelled"] == 1
        b_tx.forced_rx_active = False

        # 3. APRS anycast to 'IGATE' with FLAG_ACK_REQ -> stateless 1-shot SACK + dedup on Chase retry!
        aprs_info = b":SOTA     :14.062 CW W7O/WV-001{12"
        r1 = cli.send_dgram("IGATE", aprs_info, gear="N2", stream_id=int(StreamID.APRS), ack_req=True)
        aprs_seq = r1["seq"]
        deadline = time.monotonic() + 15.0
        while (not ig_dgrams or not tx_acks) and time.monotonic() < deadline:
            time.sleep(0.05)
        assert len(ig_dgrams) == 1
        assert ig_dgrams[0]["stream_id"] == int(StreamID.APRS)
        assert ig_dgrams[0]["dst"] == "IGATE"
        tnc2 = format_aprs_tnc2(ig_dgrams[0]["src"], ig_dgrams[0]["payload"], igate_call="W7AW-10")
        assert tnc2 == "NT7S-7>APOHF1,qAR,W7AW-10::SOTA     :14.062 CW W7O/WV-001{12"
        assert len(tx_acks) == 1 and tx_acks[0]["ack_seq"] == aprs_seq and tx_acks[0]["ok"] is True

        # Re-send SAME seq with rv=3 (Chase retry) -> iGate must deduplicate app delivery (len stays 1)!
        ig_rx_before = e_ig.frames_rx
        cli.send_dgram("IGATE", aprs_info, gear="N2", stream_id=int(StreamID.APRS), seq=aprs_seq, rv=3, ack_req=True)
        deadline = time.monotonic() + 15.0
        while e_ig.frames_rx <= ig_rx_before and time.monotonic() < deadline:
            time.sleep(0.05)
        assert e_ig.frames_rx > ig_rx_before, "iGate never received Chase retry burst"
        assert len(ig_dgrams) == 1, f"Dedup failed: got {len(ig_dgrams)} deliveries for duplicate seq!"

        # 4. Promiscuous monitor toggle: directed NT7S-7 -> W7AW-10 hidden when monitor=False, visible when True
        sp_before = len(sp_dgrams)
        sp_spots_before = len(sp_spots)
        ig_before = len(ig_dgrams)
        cli.send_dgram("W7AW-10", b"PRIVATE EXCH 1", gear="G2", stream_id=int(StreamID.RAW_CQ))
        deadline = time.monotonic() + 15.0
        while (len(ig_dgrams) == ig_before or len(sp_spots) <= sp_spots_before) and time.monotonic() < deadline:
            time.sleep(0.05)
        assert len(ig_dgrams) == ig_before + 1, "Target station never received PRIVATE EXCH 1"
        assert len(sp_spots) > sp_spots_before, "Monitor station never processed PRIVATE EXCH 1"
        assert len(sp_dgrams) == sp_before, "Non-monitor station should not receive unicast DGRAM for another peer"

        e_sp.set_monitor_dgrams(True)
        cli.send_dgram("W7AW-10", "599 OR 🌲".encode("utf-8"), gear="G2", stream_id=int(StreamID.RAW_CQ))
        deadline = time.monotonic() + 15.0

        def _monitored() -> list[dict]:
            return [m for m in sp_dgrams[sp_before:] if m["payload"] == "599 OR 🌲".encode("utf-8")]

        while not _monitored() and time.monotonic() < deadline:
            time.sleep(0.05)
        # The engine emits SPOT_RX before it applies the monitor filter, so the receive thread for
        # PRIVATE EXCH 1 can still be between those two steps when monitor turns on above; that late
        # delivery is legitimate. Wait for the message sent after enabling monitor instead of
        # assuming it is the only (or last) one.
        got = _monitored()
        assert len(got) == 1, f"monitor station did not deliver the exchange exactly once: {sp_dgrams[sp_before:]}"
        assert got[0]["dst"] == "W7AW-10"
        assert got[0]["addressed_to_us"] is False

        # 5. L1 Header-Only Micro-Beacon via API -> BEACON_RX + SPOT_RX + Heard List!
        r_b = cli.send_beacon(grid="CN85kc", pwr_dbm=37, caps=int(BeaconCaps.QRP | BeaconCaps.POTA), narrow=True)
        assert r_b["ok"]
        deadline = time.monotonic() + 15.0
        while not sp_beacons and time.monotonic() < deadline:
            time.sleep(0.05)
        assert len(sp_beacons) == 1
        assert sp_beacons[0]["tx_grid"] == "CN85kc"
        assert sp_beacons[0]["tx_pwr_dbm"] == 37
        assert sp_beacons[0]["rf_freq_hz"] is not None and sp_beacons[0]["rf_freq_hz"] > 14_065_000.0
        assert any(s["ftype"] == "BEACON" for s in sp_spots)
        heard = e_sp.get_heard()
        assert any(h["callsign"] == "NT7S-7" and h["grid"] == "CN85kc" for h in heard)

        print("  [PASS] LBT, DGRAM_CANCEL, Anycast IGATE + 1-shot SACK + dedup, Monitor mode, Micro-Beacon & SPOT_RX")
    finally:
        cli.close()
        e_tx.stop()
        e_ig.stop()
        e_sp.stop()
        api.stop()


def test_qso_codec_session_adif_and_split_utf8() -> None:
    # 1. Structured StreamID.QSO CBOR fits in 1 codeword at G6 (<=32 B) or 2 CW at N2; 2-field EXCH fits 1 CW at N2 (<=20 B)
    m_exch = QsoMessage(stage="EXCH", exchange="599 OR", snr_db=12)
    assert len(pack_qso_cbor(m_exch)) <= gear_1cw_user_bytes("N2")
    m_tunext = QsoMessage(stage="TUNEXT", tu_call="W1AW", exchange="599 OR", ref="US-1234", snr_db=12)
    raw = pack_qso_cbor(m_tunext)
    assert len(raw) <= gear_1cw_user_bytes("G6") + 4
    m_dec = unpack_qso_cbor(raw)
    assert m_dec == m_tunext
    assert "TU W1AW" in format_qso_human(m_dec, dst="K7XYZ")

    # 2. QsoSessionState handles both Stream 0 raw UTF-8/emoji and Stream 10 structured callers + ADIF
    with tempfile.TemporaryDirectory() as td:
        adif_file = Path(td) / "pota.adi"
        sess = QsoSessionState(
            my_call="NT7S",
            profile="pota",
            my_ref="US-1234",
            my_exch="599 OR",
            my_grid="CN85kc",
            gear="N2",
            adif_path=adif_file,
        )
        sess.dial_freq_hz = 14_065_000.0

        import base64
        line1, q1 = sess.ingest_dgram_event(
            {
                "src": "W7AW",
                "dst": "NT7S",
                "addressed_to_us": True,
                "stream_id": int(StreamID.RAW_CQ),
                "snr_db": 11.4,
                "carrier_hz": 1150.0,
                "gear": "N2",
                "data_b64": base64.b64encode("599 WA 🌲".encode("utf-8")).decode("ascii"),
            }
        )
        assert q1 and "CALLING YOU" in line1 and "🌲" in line1
        assert len(sess.callers) == 1

        adif_p = sess.log_qso_adif(sess.callers[0])
        text = adif_p.read_text(encoding="utf-8")
        assert "<CALL:4>W7AW" in text
        assert "<MY_SIG:4>POTA" in text
        assert "<MY_SIG_INFO:7>US-1234" in text
        assert "<SUBMODE:6>OHF500" in text
        assert "<BAND:3>20m" in text
        assert "<EOR>" in text

    # 3. Incremental UTF-8 decoder handles a 4-byte emoji split across two STREAM_DATA chunks
    full_str = "Great POTA QSO! 73 📡🌲👍"
    full_bytes = full_str.encode("utf-8")
    # Split right inside the 4-byte '📡' emoji
    split_idx = full_bytes.index("📡".encode("utf-8")) + 2
    dec = codecs.getincrementaldecoder("utf-8")("replace")
    out = dec.decode(full_bytes[:split_idx], final=False) + dec.decode(full_bytes[split_idx:], final=True)
    assert out == full_str
    print("  [PASS] StreamID.QSO CBOR, QsoSessionState POTA ADIF log, and split-chunk UTF-8/emoji decoding")


def test_ohf_qso_defaults_to_rugged_n1() -> None:
    """PR #79: ohf-qso's default rapid-QSO gear matches ohf-gui / ohf-tui narrow CQ (N1, not N2)."""
    from open_hf_l2.qso_cli import DEFAULT_QSO_GEAR, build_qso_parser

    assert DEFAULT_QSO_GEAR == "N1"
    assert build_qso_parser().parse_args([]).gear == "N1"
    assert QsoSessionState(my_call="NT7S").gear == "N1"
    print("  [PASS] ohf-qso defaults to N1")


def main() -> None:
    print("=== Running open-hf-2800 QSO / N1-N3 / Micro-Beacon / APRS / UTF-8 Test Suite ===")
    test_n1_n2_n3_narrow_gears_and_narrow_acm()
    test_header_only_micro_beacon_and_channel_metrics()
    test_multi_slot_500hz_simultaneous_rx()
    test_connectionless_chase_harq_repeat()
    test_monitor_lbt_cancel_anycast_ack_dedup_and_api()
    test_qso_codec_session_adif_and_split_utf8()
    test_ohf_qso_defaults_to_rugged_n1()
    print("=== ALL NEW FEATURE TESTS PASSED ===")


if __name__ == "__main__":
    main()
