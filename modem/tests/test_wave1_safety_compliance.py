"""Wave 1 verification tests: Mode-independent busy detector (#5), --narrow-only lock & --unattended (#7), VOICE/DATA policy (#12)."""

from __future__ import annotations

import queue
import socket
import sys
import threading
import time
from pathlib import Path
import numpy as np

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "modem", _REPO_ROOT / "bench", _REPO_ROOT / "sim"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_bench.audio_io import AUDIO_FS_HZ
from open_hf_l2.cli import cli_daemon
from open_hf_l2.frames import StreamID
from open_hf_l2.link_engine import OpenHFLinkEngine
from open_hf_l2.regulatory import (
    evaluate_tx_policy,
    in_acds_narrow_subband,
    in_acds_wide_subband,
    in_auto_beacon_subband,
    in_hf_data_no_phone_segment,
    in_hf_phone_no_data_segment,
)
from open_hf_l2.rig_io import (
    BaseRigBackend,
    ChannelBusyDetector,
    HFChannelConditions,
    MultiSlotBurstDetector,
    RxBurstPacket,
    SimHFChannelHub,
    StreamingBurstDetector,
)
from open_hf_l2.winlink_shim import WinlinkTncShim


def _push_chunked(det, samples: np.ndarray, chunk_n: int = 2400) -> bool:
    for i in range(0, len(samples), chunk_n):
        det.push(samples[i : i + chunk_n])
    return bool(det.is_busy)


def _apply_agc(samples: np.ndarray, fs: int, target_rms: float = 0.01, release_sec: float = 0.30) -> np.ndarray:
    """Simple receiver AGC model with fast attack and exponential release (ducks noise after strong bursts)."""
    out = np.empty_like(samples)
    env = target_rms
    a_att = 1.0 - np.exp(-1.0 / (0.005 * fs))
    a_rel = 1.0 - np.exp(-1.0 / (release_sec * fs))
    # Process in 1 ms blocks for speed
    step = max(1, fs // 1000)
    for i in range(0, len(samples), step):
        blk = samples[i : i + step]
        rms = float(np.sqrt(np.mean(blk ** 2))) + 1e-9
        if rms > env:
            env += (1.0 - (1.0 - a_att) ** len(blk)) * (rms - env)
        else:
            env += (1.0 - (1.0 - a_rel) ** len(blk)) * (rms - env)
        gain = min(1.0, target_rms / max(env, target_rms))
        out[i : i + step] = blk * gain
    return out


def test_busy_detector_non_protocol_signals() -> None:
    """Issue #5: CW, FT8, +3 dB & 15 s +10 dB wideband, startup band-limited signal, 120 s plain noise, QRN, mute, AGC duck, birdie."""
    rng = np.random.default_rng(12345)
    fs = int(AUDIO_FS_HZ)
    noise_sigma = 0.01

    # 1. 120 seconds of plain band noise -> ZERO false triggers!
    det = ChannelBusyDetector(fs_audio=fs)
    false_hits = 0
    for _ in range(120):
        chunk_1s = rng.normal(0.0, noise_sigma, size=fs)
        if _push_chunked(det, chunk_1s):
            false_hits += 1
    assert false_hits == 0, f"Plain 120s band noise falsely triggered BUSY {false_hits} times"
    assert det.noise_floor_db is not None
    base_floor = det.noise_floor_db

    # 2. 100 ms of muted audio after TX MUST NOT pull noise floor down or stick BUSY!
    det.reset_transient()
    _push_chunked(det, np.zeros(int(0.10 * fs), dtype=np.float64))
    assert not _push_chunked(det, rng.normal(0.0, noise_sigma, size=int(1.0 * fs))), "100 ms post-TX mute stuck BUSY on!"
    assert abs(det.noise_floor_db - base_floor) < 1.5, f"Mute dragged noise floor: {base_floor:.2f} -> {det.noise_floor_db:.2f}"

    # 3. +25 dB non-peer burst with slow AGC (1.5 s release, NO peer decode!): must clear cleanly, NOT jam for 60 s!
    t_b = np.arange(int(1.0 * fs)) / float(fs)
    strong_burst = rng.normal(0.0, noise_sigma, size=int(15.0 * fs))
    strong_burst[: len(t_b)] += 0.25 * np.sin(2.0 * np.pi * 1500.0 * t_b)
    agc_audio = _apply_agc(strong_burst, fs=fs, target_rms=noise_sigma, release_sec=1.50)
    assert _push_chunked(det, agc_audio[: len(t_b)]), "Strong +25 dB non-peer burst should be busy"
    busy_after_agc = 0
    for sec in range(1, 15):
        is_b = _push_chunked(det, agc_audio[sec * fs : (sec + 1) * fs])
        if sec >= 4 and is_b:
            busy_after_agc += 1
    assert busy_after_agc == 0, f"Slow AGC (1.5s) jammed BUSY for {busy_after_agc}s after burst ended!"

    # 4. Synthetic CW carrier (700 Hz, 15 WPM) -> triggers BUSY, then clears after hang
    t = np.arange(int(1.0 * fs)) / float(fs)
    cw_env = ((np.floor(t / 0.12) % 2) == 0).astype(np.float64)
    cw_sig = rng.normal(0.0, noise_sigma, size=len(t)) + 0.05 * cw_env * np.sin(2.0 * np.pi * 700.0 * t)
    assert _push_chunked(det, cw_sig), "Synthetic CW failed to trigger BUSY"
    # fix10: the clear hold is 1.5 s (was 0.5 s), so allow the hold plus the same 0.7 s of slack as before.
    assert not _push_chunked(det, rng.normal(0.0, noise_sigma, size=int((det.hang_sec + 0.7) * fs))), (
        "BUSY failed to clear after CW stopped"
    )

    # 5. Synthetic FT8-like 8-FSK (50 Hz wide around 1200 Hz) -> triggers BUSY!
    tones = 1200.0 + 6.25 * rng.integers(0, 8, size=10)
    ft8_phase = np.zeros(int(1.0 * fs), dtype=np.float64)
    sym_n = int(0.16 * fs)
    ph = 0.0
    for idx, f_hz in enumerate(tones):
        lo = idx * sym_n
        hi = min(len(ft8_phase), lo + sym_n)
        if lo >= len(ft8_phase):
            break
        n_s = hi - lo
        ft8_phase[lo:hi] = ph + 2.0 * np.pi * f_hz * (np.arange(n_s) / float(fs))
        ph = float(ft8_phase[hi - 1])
    ft8_sig = rng.normal(0.0, noise_sigma, size=len(ft8_phase)) + 0.04 * np.sin(ft8_phase)
    assert _push_chunked(det, ft8_sig), "Synthetic FT8-like signal failed to trigger BUSY"
    assert not _push_chunked(det, rng.normal(0.0, noise_sigma, size=int((det.hang_sec + 0.7) * fs)))

    # 6. Noise steps (+3 dB, +6 dB, +10 dB) and 4 dB peak-to-peak slow drift over 30 s!
    # +3 dB step -> never busy
    det_s3 = ChannelBusyDetector(fs_audio=fs)
    _push_chunked(det_s3, rng.normal(0.0, noise_sigma, size=int(5.0 * fs)))
    busy_s3 = sum(1 for _ in range(20) if _push_chunked(det_s3, rng.normal(0.0, noise_sigma * (10 ** (3.0 / 20.0)), size=fs)))
    assert busy_s3 == 0, f"+3 dB noise step falsely read busy for {busy_s3}s"

    # 4 dB p-p drift over 30 s -> never busy
    det_drift = ChannelBusyDetector(fs_audio=fs)
    _push_chunked(det_drift, rng.normal(0.0, noise_sigma, size=int(5.0 * fs)))
    busy_drift = 0
    for sec in range(30):
        gain_db = 2.0 * np.sin(2.0 * np.pi * sec / 30.0)  # 4 dB peak-to-peak
        if _push_chunked(det_drift, rng.normal(0.0, noise_sigma * (10 ** (gain_db / 20.0)), size=fs)):
            busy_drift += 1
    assert busy_drift == 0, f"4 dB p-p noise drift read busy for {busy_drift}/30 s"

    # +6 dB and +10 dB noise steps -> adapt and clear within <= 40 s (not minutes!)
    for step_db in (6.0, 10.0):
        det_step = ChannelBusyDetector(fs_audio=fs)
        _push_chunked(det_step, rng.normal(0.0, noise_sigma, size=int(10.0 * fs)))
        scale = 10 ** (step_db / 20.0)
        cleared_at = None
        for sec in range(45):
            is_b = _push_chunked(det_step, rng.normal(0.0, noise_sigma * scale, size=fs))
            if sec >= 5 and not is_b:
                cleared_at = sec
                break
        assert cleared_at is not None and cleared_at <= 40, f"+{step_db} dB noise step did not adapt within 40s (cleared_at={cleared_at})"

    # 7. Real +10 dB wideband signal stays BUSY across a full 15 s transmission!
    det_wb = ChannelBusyDetector(fs_audio=fs)
    _push_chunked(det_wb, rng.normal(0.0, noise_sigma, size=int(35.0 * fs)))
    for sec in range(15):
        wb_10db = rng.normal(0.0, noise_sigma * np.sqrt(10.0), size=fs)
        assert _push_chunked(det_wb, wb_10db), f"Continuous +10 dB wideband signal dropped out at t={sec + 1}s!"
    assert not _push_chunked(det_wb, rng.normal(0.0, noise_sigma, size=int((det_wb.hang_sec + 0.7) * fs)))

    # 8. Single brief 15 ms QRN lightning impulse should NOT falsely trigger BUSY
    qrn_burst = rng.normal(0.0, noise_sigma, size=int(0.6 * fs))
    qrn_burst[10000 : 10000 + int(0.015 * fs)] += rng.normal(0.0, 0.5, size=int(0.015 * fs))
    assert not _push_chunked(det, qrn_burst), "Brief 15 ms QRN spike falsely triggered BUSY"

    # 9. Steady single-tone birdies — BOTH moderate (~12 dB subband) and strong (~25 dB): adapt cleanly!
    for bird_amp, label in ((0.008, "12 dB moderate"), (0.08, "strong")):
        det_bird = ChannelBusyDetector(fs_audio=fs)
        _push_chunked(det_bird, rng.normal(0.0, noise_sigma, size=int(2.0 * fs)))
        busy_after_25s = 0
        for sec in range(45):
            ts = (np.arange(fs) + sec * fs) / float(fs)
            b_chunk = rng.normal(0.0, noise_sigma, size=fs) + bird_amp * np.sin(2.0 * np.pi * 1000.0 * ts)
            is_b = _push_chunked(det_bird, b_chunk)
            if sec >= 25 and is_b:
                busy_after_25s += 1
        assert busy_after_25s == 0, f"{label} birdie stayed BUSY for {busy_after_25s}s past 25s adaptation!"
        # And a CW signal on another freq STILL triggers BUSY while birdie is notched!
        ts = np.arange(fs) / float(fs)
        cw_with_birdie = (
            rng.normal(0.0, noise_sigma, size=fs)
            + bird_amp * np.sin(2.0 * np.pi * 1000.0 * ts)
            + 0.05 * ((np.floor(ts / 0.12) % 2) == 0) * np.sin(2.0 * np.pi * 1800.0 * ts)
        )
        assert _push_chunked(det_bird, cw_with_birdie), f"CW missed while {label} birdie was notched!"

    # 10. 500 Hz RX filter (1250–1750 Hz) with ONLY noise -> stays CLEAR (never permanently busy!),
    #     and STILL detects CW inside the 500 Hz passband!
    det_500 = ChannelBusyDetector(fs_audio=fs)
    def _bp500(x: np.ndarray) -> np.ndarray:
        sp = np.fft.rfft(x)
        fr = np.fft.rfftfreq(len(x), d=1.0 / fs)
        sp[(fr < 1250.0) | (fr > 1750.0)] = 0.0
        return np.fft.irfft(sp, n=len(x))
    busy_500_noise = 0
    for sec in range(15):
        n500 = _bp500(rng.normal(0.0, 0.03, size=fs))
        if _push_chunked(det_500, n500):
            busy_500_noise += 1
    assert busy_500_noise == 0, f"500 Hz RX filter with plain noise falsely read BUSY for {busy_500_noise}/15 s!"
    ts = np.arange(fs) / float(fs)
    cw_in_500 = _bp500(rng.normal(0.0, 0.03, size=fs)) + 0.05 * ((np.floor(ts / 0.12) % 2) == 0) * np.sin(2.0 * np.pi * 1500.0 * ts)
    assert _push_chunked(det_500, cw_in_500), "CW inside 500 Hz RX filter was missed!"

    # 11. StreamingBurstDetector & MultiSlotBurstDetector expose busy & clear_busy_hang cleanly
    sdet = StreamingBurstDetector(fs_audio=fs)
    mdet = MultiSlotBurstDetector(fs_audio=fs, narrow_slots_hz=(600.0, 1150.0, 1700.0, 2250.0))
    for d in (sdet, mdet):
        _push_chunked(d, rng.normal(0.0, noise_sigma, size=int(0.6 * fs)))
        assert not d.is_channel_busy
        _push_chunked(d, cw_sig)
        assert d.is_channel_busy and d.is_busy
        d.clear_busy_hang()
        assert not d.is_channel_busy
        d.reset()
        assert d.busy_detector is not None and d.busy_detector.noise_floor_db is not None
    print("[PASS] Issue #5: ChannelBusyDetector passed 120s noise, mute, AGC duck, birdie, +3dB/15s WB, startup & QRN tests")


class _AudioStreamingRigBackend(BaseRigBackend):
    """In-memory 48 kHz streaming audio rig backend driving the REAL StreamingBurstDetector + ChannelBusyDetector."""

    def __init__(self, callsign: str, noise_sigma: float = 0.005) -> None:
        self.callsign = callsign
        self.noise_sigma = noise_sigma
        self.peer: _AudioStreamingRigBackend | None = None
        self._detector = StreamingBurstDetector(fs_audio=AUDIO_FS_HZ, scan_interval_sec=0.15)
        self._rx_q: queue.Queue[RxBurstPacket] = queue.Queue()
        self._rng = np.random.default_rng(9001 + abs(hash(callsign)) % 1000)
        self._lock = threading.Lock()
        self._closed = False
        self.peer_turnaround_delays: list[float] = []
        self._last_peer_rx_ts: float = 0.0
        # Prime noise floor with 0.5 s quiet noise
        self._feed_audio(self._rng.normal(0.0, self.noise_sigma, size=int(0.5 * AUDIO_FS_HZ)))
        self._bg_thread = threading.Thread(target=self._noise_pump, daemon=True)
        self._bg_thread.start()

    def _feed_audio(self, samples: np.ndarray) -> None:
        chunk_n = int(0.05 * AUDIO_FS_HZ)
        with self._lock:
            for i in range(0, len(samples), chunk_n):
                pkts = self._detector.push(samples[i : i + chunk_n])
                for p in pkts:
                    self._rx_q.put(p)

    def _noise_pump(self) -> None:
        chunk_n = int(0.05 * AUDIO_FS_HZ)
        while not self._closed:
            time.sleep(0.025)
            self._feed_audio(self._rng.normal(0.0, self.noise_sigma, size=chunk_n))

    def is_channel_busy(self) -> bool:
        return bool(self._detector.is_channel_busy)

    def is_rx_active(self) -> bool:
        return bool(self._detector._active or self._detector.is_channel_busy)

    def notify_peer_frame_decoded(self) -> None:
        with self._lock:
            self._detector.clear_busy_hang()
        self._last_peer_rx_ts = time.monotonic()

    def transmit(self, baseband_iq: np.ndarray, usb_audio: np.ndarray) -> None:
        if self._last_peer_rx_ts > 0.0:
            self.peer_turnaround_delays.append(time.monotonic() - self._last_peer_rx_ts)
            self._last_peer_rx_ts = 0.0
        with self._lock:
            self._detector.reset()
        if self.peer is not None:
            pad = np.zeros(int(0.12 * AUDIO_FS_HZ), dtype=np.float64)
            sig = np.concatenate([pad, usb_audio * 0.4, pad])
            noisy = sig + self._rng.normal(0.0, self.noise_sigma, size=len(sig))
            self.peer._feed_audio(noisy)

    def receive(self, timeout_sec: float = 0.25) -> RxBurstPacket | None:
        try:
            return self._rx_q.get(timeout=timeout_sec)
        except queue.Empty:
            return None

    def close(self) -> None:
        self._closed = True


def test_real_detector_arq_turnaround_and_busy_dead_peer() -> None:
    """Issue #5: ARQ over real StreamingBurstDetector+ChannelBusyDetector has no 0.5s hang tax, and busy channel doesn't hide dead peer."""
    # 1. Real audio ARQ turnaround check
    ra = _AudioStreamingRigBackend("W1AAA")
    rb = _AudioStreamingRigBackend("W2BBB")
    ra.peer, rb.peer = rb, ra
    ea = OpenHFLinkEngine("W1AAA", ra, ack_timeout_sec=3.0)
    eb = OpenHFLinkEngine("W2BBB", rb, ack_timeout_sec=3.0)
    rx_data = bytearray()
    eb.on_stream_data = lambda sid, off, data, fin: rx_data.extend(data)
    ea.start()
    eb.start()
    try:
        ea.connect("W2BBB")
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and (ea.state != "CONNECTED" or eb.state != "CONNECTED"):
            time.sleep(0.05)
        assert ea.state == "CONNECTED" and eb.state == "CONNECTED"
        ea.send_stream_data(1, b"Fast ARQ turnaround test over real ChannelBusyDetector! " * 6)
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and len(rx_data) < 56 * 6:
            time.sleep(0.05)
        assert len(rx_data) == 56 * 6, f"Expected all bytes delivered, got {len(rx_data)}"
        # Turnaround after peer frame decoded should be well under the 0.5s busy hang timer!
        assert ra.peer_turnaround_delays, "Expected recorded peer turnarounds"
        med_turn = float(np.median(ra.peer_turnaround_delays))
        assert med_turn < 0.35, f"Peer turnaround slowed by busy hang timer: median={med_turn:.3f}s"
    finally:
        ea.stop()
        eb.stop()
        ra.close()
        rb.close()

    # 2. Healthy idle session sending while channel is briefly busy MUST NOT disconnect!
    hub_idle = SimHFChannelHub(HFChannelConditions(snr_db=22.0))
    ia = hub_idle.register("W1AAA")
    ib = hub_idle.register("W2BBB")
    eia = OpenHFLinkEngine("W1AAA", ia, ack_timeout_sec=0.8, max_link_timeouts=2)
    eib = OpenHFLinkEngine("W2BBB", ib, ack_timeout_sec=0.8, max_link_timeouts=2)
    rx_idle = bytearray()
    eib.on_stream_data = lambda sid, off, data, fin: rx_idle.extend(data)
    eia.start()
    eib.start()
    try:
        eia.connect("W2BBB")
        deadline = time.monotonic() + 6.0
        while time.monotonic() < deadline and (eia.state != "CONNECTED" or eib.state != "CONNECTED"):
            time.sleep(0.05)
        assert eia.state == "CONNECTED"
        # Simulate a healthy session that sat idle for 60 s, then channel is briefly busy while user sends!
        eia._last_peer_rx_mono = time.monotonic() - 60.0
        ia.forced_rx_active = True
        eia.send_stream_data(1, b"idle session message during brief busy")
        time.sleep(0.5)
        assert eia.state == "CONNECTED", "Healthy idle session was dropped immediately on brief busy!"
        ia.forced_rx_active = False
        deadline = time.monotonic() + 6.0
        while time.monotonic() < deadline and len(rx_idle) < len(b"idle session message during brief busy"):
            time.sleep(0.05)
        assert bytes(rx_idle) == b"idle session message during brief busy"
    finally:
        eia.stop()
        eib.stop()

    # 3. Busy channel MUST NOT hide a dead peer!
    hub = SimHFChannelHub(HFChannelConditions(snr_db=22.0))
    sa = hub.register("W1AAA")
    sb = hub.register("W2BBB")
    ea2 = OpenHFLinkEngine("W1AAA", sa, ack_timeout_sec=0.8, max_link_timeouts=2)
    eb2 = OpenHFLinkEngine("W2BBB", sb, ack_timeout_sec=0.8, max_link_timeouts=2)
    ea2.start()
    eb2.start()
    try:
        ea2.connect("W2BBB")
        deadline = time.monotonic() + 6.0
        while time.monotonic() < deadline and ea2.state != "CONNECTED":
            time.sleep(0.05)
        assert ea2.state == "CONNECTED"
        # Peer disappears AND channel stays continuously busy!
        eb2.stop()
        sa.forced_rx_active = True
        ea2.send_stream_data(1, b"hello dead peer on busy channel")
        deadline = time.monotonic() + 6.0
        while time.monotonic() < deadline and ea2.state == "CONNECTED":
            time.sleep(0.1)
        assert ea2.state in ("DISCONNECTING", "IDLE"), f"Dead peer was hidden by busy channel (still {ea2.state})!"
        # Issue #62: the session's end-of-communication ID (§ 97.119) waits for a clear channel while
        # DISCONNECTING; once the channel clears it goes out and the engine reaches IDLE.
        sa.forced_rx_active = False
        deadline = time.monotonic() + 6.0
        while time.monotonic() < deadline and ea2.state != "IDLE":
            time.sleep(0.1)
        assert ea2.state == "IDLE", f"EOT ID never completed after the channel cleared (still {ea2.state})"
    finally:
        ea2.stop()
        eb2.stop()
    print(f"[PASS] Issue #5: Real detector ARQ turnaround clean (median={med_turn:.3f}s) & dead-peer watchdog fires while busy")


def test_regulatory_bandplan_and_policy() -> None:
    """Issues #7 & #12: Part 97 subbands, unknown-freq VOICE block, and phone-segment DATA block."""
    # § 97.221(b) wide ACDS segments
    assert in_acds_wide_subband(14_105_000.0, 1500.0, "G4")
    assert not in_acds_wide_subband(14_074_000.0, 1500.0, "G4")
    assert not in_acds_wide_subband(14_098_500.0, 1500.0, "G4")  # straddles 14.100 IBP exclusion
    assert in_acds_narrow_subband(14_074_000.0, 1500.0, "N1")

    # § 97.203(d) auto beacon subband (28.200–28.300 MHz only on HF)
    assert in_auto_beacon_subband(28_220_000.0, 1500.0, "G0")
    assert not in_auto_beacon_subband(14_105_000.0, 1500.0, "G0")

    # § 97.305(c) VOICE vs DATA subband separation
    assert in_hf_data_no_phone_segment(14_074_000.0, 1500.0, "G2")
    assert in_hf_data_no_phone_segment(10_136_000.0, 1500.0, "N1")
    assert not in_hf_data_no_phone_segment(14_236_000.0, 1500.0, "G2")
    assert not in_hf_data_no_phone_segment(1_900_000.0, 1500.0, "G2")  # 160m all-mode
    assert in_hf_phone_no_data_segment(14_236_000.0, 1500.0, "G4")
    assert not in_hf_phone_no_data_segment(14_074_000.0, 1500.0, "G4")

    # Gap #12.1: VOICE with unknown frequency MUST be refused even in attended mode!
    d_voice_unk = evaluate_tx_policy(
        unattended=False, narrow_locked=False, dial_hz=None, has_live_cat=False,
        gear_id="G2", carrier_hz=1500.0, tx_kind="dgram", stream_id=int(StreamID.VOICE),
    )
    assert not d_voice_unk.allowed, "VOICE with unknown frequency must be blocked"

    # Gap #12.2: Attended wide G4 DATA in phone segment (14.236 MHz) MUST be refused!
    d_data_phone = evaluate_tx_policy(
        unattended=False, narrow_locked=False, dial_hz=14_236_000.0, has_live_cat=True,
        gear_id="G4", carrier_hz=1500.0, tx_kind="data", stream_id=int(StreamID.FILE),
    )
    assert not d_data_phone.allowed, "DATA in HF phone-only segment (14.236 MHz) must be blocked"

    # VOICE in known phone segment (14.236 MHz) in attended mode IS allowed; a data-mode station ID there is NOT (§ 97.305(c))
    d_voice_phone = evaluate_tx_policy(
        unattended=False, narrow_locked=False, dial_hz=14_236_000.0, has_live_cat=True,
        gear_id="G2", carrier_hz=1500.0, tx_kind="dgram", stream_id=int(StreamID.VOICE),
    )
    assert d_voice_phone.allowed
    d_id_phone = evaluate_tx_policy(
        unattended=False, narrow_locked=False, dial_hz=14_236_000.0, has_live_cat=True,
        gear_id="G1", carrier_hz=1500.0, tx_kind="id_frame",
    )
    assert not d_id_phone.allowed, "Data-mode station ID must be blocked in phone segments (§ 97.305(c))"

    # Unknown CAT freq in --unattended refuses ALL TX
    d_unk = evaluate_tx_policy(
        unattended=True, narrow_locked=False, dial_hz=None, has_live_cat=False,
        gear_id="N1", carrier_hz=1500.0, tx_kind="conn_ack", is_interrogation_reply=True,
    )
    assert not d_unk.allowed
    print("[PASS] Issues #7 & #12: Part 97 subbands, unknown-freq VOICE block & phone-segment DATA block verified")


def test_narrow_lock_unattended_edge_cases_and_calibrate() -> None:
    """Issues #7 & #12 end-to-end: TNC lock, CAT dropout zero-loss DATA resume, ID backoff, non-sticky narrow QSY, --calibrate-tx."""
    # 1. --narrow-only hard lock resists Winlink TNC BW2300 / BW2750
    hub = SimHFChannelHub(HFChannelConditions(snr_db=22.0))
    rig_a = hub.register("W1AAA")
    eng_locked = OpenHFLinkEngine("W1AAA", rig_a, narrow_only=True)
    tnc = WinlinkTncShim(eng_locked, host="127.0.0.1", ctrl_port=0, data_port=0)
    tnc.start()
    try:
        ctrl = socket.create_connection(("127.0.0.1", tnc.bound_ctrl_port), timeout=2.0)
        ctrl.settimeout(2.0)
        ctrl.sendall(b"BW2750\rBW2300\r")
        resp = b""
        deadline = time.monotonic() + 2.0
        while time.monotonic() < deadline and resp.count(b"\r") < 2:
            resp += ctrl.recv(256)
        assert resp == b"WRONG\rWRONG\r" and eng_locked.narrow_only is True and tnc.bw_mode == 500
        ctrl.close()
    finally:
        tnc.stop()

    # 2. Temporary CAT dropout mid-transfer MUST NOT silently lose DATA (#7.1) + ID backoff (#7.2)
    hub_cat = SimHFChannelHub(HFChannelConditions(snr_db=22.0))
    ra = hub_cat.register("W1AAA")
    rb = hub_cat.register("W2BBB")
    ra.simulated_cat_freq_hz = 14_105_000.0  # § 97.221(b) wide ACDS
    rb.simulated_cat_freq_hz = 14_105_000.0
    ea = OpenHFLinkEngine("W1AAA", ra, ack_timeout_sec=2.0, unattended=True, id_interval_sec=0.5)
    eb = OpenHFLinkEngine("W2BBB", rb, ack_timeout_sec=2.0, unattended=True)
    received = bytearray()
    eb.on_stream_data = lambda sid, off, data, fin: received.extend(data)
    ea.start()
    eb.start()
    try:
        ea.connect("W2BBB")
        deadline = time.monotonic() + 6.0
        while time.monotonic() < deadline and (ea.state != "CONNECTED" or eb.state != "CONNECTED"):
            time.sleep(0.05)
        assert ea.state == "CONNECTED"
        payload = bytes((i % 251) for i in range(4000))
        ea.send_stream_data(2, payload, compressible=False)
        # Wait until at least one chunk is delivered, then drop CAT frequency for 1.5 s!
        deadline = time.monotonic() + 6.0
        while time.monotonic() < deadline and len(received) == 0:
            time.sleep(0.05)
        blocks_before = ea.regulatory_blocks
        ra.simulated_cat_freq_hz = None  # CAT lost mid-transfer!
        time.sleep(1.5)
        blocks_during = ea.regulatory_blocks - blocks_before
        # Verify ID_FRAME / DATA retry did NOT spam 20x/sec (30+ blocks in 1.5 s)
        assert blocks_during <= 8, f"Blocked ID/DATA spammed {blocks_during} blocks in 1.5 s!"
        ra.simulated_cat_freq_hz = 14_105_000.0  # CAT restored!
        deadline = time.monotonic() + 12.0
        while time.monotonic() < deadline and len(received) < len(payload):
            time.sleep(0.1)
        assert bytes(received) == payload, f"CAT dropout lost DATA! Expected {len(payload)} B, got {len(received)} B"
    finally:
        ea.stop()
        eb.stop()

    # 3. Non-sticky narrow mode after answering on 14.074 MHz and QSYing to 14.105 MHz (#7.3)
    hub_qsy = SimHFChannelHub(HFChannelConditions(snr_db=22.0))
    rc_narrow = hub_qsy.register("W1AAA")
    ru = hub_qsy.register("W2BBB")
    ru.simulated_cat_freq_hz = 14_074_000.0  # Outside § 97.221(b) -> must force 500 Hz narrow temporarily
    caller = OpenHFLinkEngine("W1AAA", rc_narrow, ack_timeout_sec=2.0, narrow_only=True)
    unatt = OpenHFLinkEngine("W2BBB", ru, ack_timeout_sec=2.0, unattended=True)
    caller.start()
    unatt.start()
    try:
        caller.connect("W2BBB")
        deadline = time.monotonic() + 8.0
        while time.monotonic() < deadline and (caller.state != "CONNECTED" or unatt.state != "CONNECTED"):
            time.sleep(0.05)
        assert unatt.state == "CONNECTED" and unatt.narrow_only is True
        caller.disconnect()
        deadline = time.monotonic() + 6.0
        while time.monotonic() < deadline and unatt.state != "IDLE":
            time.sleep(0.05)
        assert unatt.state == "IDLE" and unatt.narrow_only is False, "Temporary narrow mode stuck after disconnect!"

        # Move to 14.105 MHz (§ 97.221(b) wide ACDS) and accept a WIDE call!
        ru.simulated_cat_freq_hz = 14_105_000.0
        caller.stop()
        rc_wide = hub_qsy.register("W3CCC")
        caller_wide = OpenHFLinkEngine("W3CCC", rc_wide, ack_timeout_sec=2.0, narrow_only=False)
        caller_wide.start()
        try:
            caller_wide.connect("W2BBB")
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline and (caller_wide.state != "CONNECTED" or unatt.state != "CONNECTED"):
                time.sleep(0.05)
            assert unatt.state == "CONNECTED" and unatt.narrow_only is False, (
                "Unattended station stayed stuck in narrow mode after QSY to 14.105 MHz!"
            )
            assert unatt.control_gear == "G1"
        finally:
            caller_wide.stop()
    finally:
        caller.stop()
        unatt.stop()

    # 4. --calibrate-tx refuses --unattended and refuses phone-segment frequency (#7.4)
    rc_unatt = cli_daemon(["--callsign", "W1AAA", "--backend", "udp", "--udp-bind", "127.0.0.1:0", "--udp-peer", "127.0.0.1:9999", "--calibrate-tx", "--unattended"])
    assert rc_unatt == 2, f"--calibrate-tx --unattended should be refused (got rc={rc_unatt})"
    rc_phone = cli_daemon(["--callsign", "W1AAA", "--backend", "udp", "--udp-bind", "127.0.0.1:0", "--udp-peer", "127.0.0.1:9999", "--calibrate-tx", "--freq-hz", "14236000"])
    assert rc_phone == 2, f"--calibrate-tx in phone segment should be refused (got rc={rc_phone})"
    print("[PASS] Issues #7 & #12: CAT-dropout zero-loss DATA, ID backoff, non-sticky narrow QSY & --calibrate-tx verified")


def test_operator_busy_override() -> None:
    """Operator override: attended only, still waits for our own protocol's bursts, never used by scheduled beacons."""
    hub = SimHFChannelHub(HFChannelConditions(snr_db=22.0))
    rig = hub.register("W1AAA")
    rig.forced_rx_active = True  # detector reports a busy channel throughout
    eng = OpenHFLinkEngine("W1AAA", rig)
    eng.start()
    try:
        eng.send_datagram("CQ", b"hello", gear_id="G2")
        time.sleep(0.5)
        assert eng.frames_tx == 0, "Busy channel must hold TX by default"

        # A burst of our own protocol still holds TX with the override on
        rig.is_burst_active = lambda: True
        assert eng.set_ignore_busy(True) and eng.get_status()["ignore_busy"] is True
        time.sleep(0.5)
        assert eng.frames_tx == 0, "Override must not transmit over an incoming burst"
        rig.is_burst_active = lambda: False
        deadline = time.monotonic() + 3.0
        while time.monotonic() < deadline and eng.frames_tx == 0:
            time.sleep(0.05)
        assert eng.frames_tx == 1, "Override should let the queued datagram go out"

        # Scheduled beacons keep waiting for a clear channel
        eng.configure_beacon(grid="CN85kc", interval_sec=1.0)
        time.sleep(2.5)
        assert eng.frames_tx == 1, "Scheduled beacon used the operator's override"
        rig.forced_rx_active = False
        deadline = time.monotonic() + 4.0
        while time.monotonic() < deadline and eng.frames_tx == 1:
            time.sleep(0.05)
        assert eng.frames_tx >= 2, "Scheduled beacon should go out once the channel clears"
    finally:
        eng.stop()

    # Never available unattended
    unatt = OpenHFLinkEngine("W2BBB", hub.register("W2BBB"), unattended=True, ignore_busy=True)
    assert unatt.ignore_busy is False and unatt.set_ignore_busy(True) is False and unatt.ignore_busy is False
    assert cli_daemon(["--callsign", "W1AAA", "--unattended", "--ignore-busy"]) == 2
    print("[PASS] Busy override: attended only, respects incoming bursts, not used by scheduled beacons")


if __name__ == "__main__":
    test_busy_detector_non_protocol_signals()
    test_real_detector_arq_turnaround_and_busy_dead_peer()
    test_regulatory_bandplan_and_policy()
    test_narrow_lock_unattended_edge_cases_and_calibrate()
    test_operator_busy_override()
    print("\nALL WAVE 1 SAFETY & COMPLIANCE TESTS PASSED!")
