"""Pluggable Cross-Platform Audio + Universal PTT Rig Backends for open-hf-2800 Phase 3.

Supports four interchangeable audio/RF backends:
  1. SimHFChannelHub / SimRigBackend: In-memory half-duplex HF RF medium with dynamic
     ITU-R Watterson fading, SNR profiles, Middleton Class A QRN, CFO, SRO, and T/R delay.
  2. UdpAudioBackend: Real-time 48 kHz burst transport over UDP for local/LAN two-daemon tests.
  3. SoundDeviceBackend: Cross-platform (Windows WASAPI/MME, Linux PipeWire/ALSA, macOS CoreAudio)
     live 48 kHz audio via `python-sounddevice` (PortAudio) + continuous ZC preamble RX detector.
  4. PipeWireCivBackend: Zero-pip-dep Linux PipeWire (`paplay`/`parecord`) + ZC preamble RX detector.

Universal PTT Drivers (Windows, Linux, macOS):
  - RigctldPtt: Hamlib `rigctld` TCP (250+ rigs)
  - FlrigPtt:   FLRIG XML-RPC TCP (`localhost:12345`, zero external deps)
  - SerialPtt:  Hardware RTS / DTR serial pin keying via `pyserial` (Digirig, SCU-17, Yaesu/Kenwood)
  - CivPtt:     Direct Icom CI-V serial PTT (pure-stdlib Linux `termios` OR cross-platform `pyserial`)
  - VoxPtt:     No-op driver for SignaLink USB / DATA-VOX interfaces
"""

from __future__ import annotations

from collections import deque
from dataclasses import dataclass
import atexit
import collections
import math
import warnings
import os
from pathlib import Path
import queue
import re
import select
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable
import wave
import xmlrpc.client
import numpy as np

try:
    import fcntl
    import termios
    _HAS_TERMIOS = True
except ImportError:  # Windows
    fcntl = None  # type: ignore[assignment]
    termios = None  # type: ignore[assignment]
    _HAS_TERMIOS = False

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "sim", _REPO_ROOT / "bench"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_sim.channels import apply_watterson_channel, generate_noise, pep_noise_variance_per_sample  # noqa: E402
from open_hf_sim.config import CHANNEL_PRESETS, QRNConfig  # noqa: E402
from open_hf_bench.audio_io import AUDIO_FS_HZ, BASEBAND_FS_HZ, USB_CARRIER_HZ, usb_audio_to_baseband  # noqa: E402
from open_hf_bench.framing import bits_to_bytes, unpack_header  # noqa: E402
from open_hf_bench.impairments import apply_cfo_and_sro  # noqa: E402
from open_hf_bench.modem import BenchModem, _sample_symbols_fractional  # noqa: E402
from open_hf_bench.sync import (  # noqa: E402
    _fast_matched_filter_bb,
    acquire_preamble,
    refine_earliest_path_from_uws,
    track_fine_cfo_and_sro_from_uws,
)


DEFAULT_NARROW_SLOTS_HZ: tuple[float, ...] = (600.0, 1150.0, 1700.0, 2250.0)


#: fix11: reset_busy_baseline() default ("band not given") and the key used off the amateur bands.
_BAND_UNCHANGED = object()
UNKNOWN_BAND = "?"


@dataclass
class RxBurstPacket:
    """One captured burst delivered by a RigBackend to the L2 receiver."""

    samples: np.ndarray  # Complex128 baseband (19.2 kHz) OR float64 real USB audio (48 kHz)
    is_baseband: bool
    fs_hz: float
    timestamp: float
    carrier_hz: float = USB_CARRIER_HZ
    mode_hint: str = "auto"  # 'auto', 'wide', or 'narrow'
    header_precheck_ok: bool = True


BAND_CALLING_FREQS_HZ: dict[str, float] = {
    "160m": 1_845_000.0,
    "80m": 3_581_000.0,  # fix11: docs/08 section 6 (was 3.585, inside the Winlink ACDS segment)
    "60m": 5_357_000.0,       # US 60m Ch 3 USB dial (center 5358.5 kHz)
    "60m1": 5_330_500.0,      # US 60m Ch 1 USB dial (center 5332.0 kHz)
    "60mch1": 5_330_500.0,
    "60m2": 5_346_500.0,      # US 60m Ch 2 USB dial (center 5348.0 kHz)
    "60mch2": 5_346_500.0,
    "60m3": 5_357_000.0,      # US 60m Ch 3 USB dial (center 5358.5 kHz)
    "60mch3": 5_357_000.0,
    "60m4": 5_371_500.0,      # US 60m Ch 4 USB dial (center 5373.0 kHz)
    "60mch4": 5_371_500.0,
    "60m5": 5_403_500.0,      # US 60m Ch 5 USB dial (center 5405.0 kHz)
    "60mch5": 5_403_500.0,
    "40m": 7_088_000.0,
    "30m": 10_145_000.0,  # PR 91: unified Narrow+OHFD 30 m calling dial (matches Rust ohf-rig)
    "20m": 14_145_000.0,
    "17m": 18_095_000.0,
    "15m": 21_165_000.0,
    "12m": 24_908_000.0,
    "10m": 28_110_000.0,
    "6m": 50_330_000.0,
}


def parse_freq_input_hz(text: str) -> float:
    """Parse an operator QSY frequency string into Hz.

    Accepts band presets (e.g. ``40m``, ``20m``), explicit units (``14.145MHz``,
    ``14145kHz``, ``14145000Hz``), or bare numbers using standard ham convention:
      - ``< 1500`` -> MHz (e.g. ``14.145`` -> 14,145,000 Hz)
      - ``1500 .. < 1_500_000`` -> kHz (e.g. ``14145`` -> 14,145,000 Hz)
      - ``>= 1_500_000`` -> Hz (e.g. ``14145000`` -> 14,145,000 Hz)
    """
    raw = str(text or "").strip().lower().replace(",", "").replace(" ", "")
    if not raw:
        raise ValueError("Empty frequency")
    if raw in BAND_CALLING_FREQS_HZ:
        return BAND_CALLING_FREQS_HZ[raw]
    scale: float | None = None
    num_s = raw
    for suffix, mult in (("mhz", 1e6), ("khz", 1e3), ("hz", 1.0)):
        if num_s.endswith(suffix):
            num_s = num_s[: -len(suffix)]
            scale = mult
            break
    try:
        val = float(num_s)
    except ValueError as exc:
        raise ValueError(f"Invalid frequency: {text!r}") from exc
    if not math.isfinite(val) or val <= 0.0:
        raise ValueError(f"Invalid frequency: {text!r}")
    if scale is not None:
        hz = val * scale
    elif val < 1_500.0:
        hz = val * 1e6
    elif val < 1_500_000.0:
        hz = val * 1e3
    else:
        hz = val
    if hz < 100_000.0 or hz > 1_500_000_000.0:
        raise ValueError(f"Frequency {hz / 1e6:.4f} MHz is outside valid 0.1-1500 MHz range")
    return float(hz)


# Half occupied bandwidths used to tell a burst on our own session slot from one on another slot
# (shared with Rust `backend.rs`, #62). Adjacent default narrow slots (550 Hz apart) never overlap.
NARROW_BURST_HALF_BW_HZ = 250.0
WIDE_BURST_HALF_BW_HZ = 1250.0


def burst_overlaps_session(burst_hz: float, burst_narrow: bool, session_hz: float, session_narrow: bool) -> bool:
    """True if a burst centered on `burst_hz` overlaps a session centered on `session_hz`."""

    def half(narrow: bool) -> float:
        return NARROW_BURST_HALF_BW_HZ if narrow else WIDE_BURST_HALF_BW_HZ

    return abs(float(burst_hz) - float(session_hz)) < half(burst_narrow) + half(session_narrow)


# Attenuated upstream rail clipping (PR #92 review). Same rules as Rust `ohf_rig::rail_clip`:
# a hard clip piles every over-range sample onto each polarity's peak, so the rail holds several
# times more samples than the equally wide band just below it. Windows dominated by a few steady
# tones are skipped: a quantized tone whose period is a whole number of samples (1500 Hz at 48 kHz)
# has too few distinct values to judge, so a clipped pure tone is not reported either.
RAIL_CLIP_MIN_SAMPLES = 256
RAIL_CLIP_MIN_PEAK = 0.005
RAIL_CLIP_MIN_RAIL_SAMPLES = 20
RAIL_CLIP_MIN_RATIO = 2.5
RAIL_CLIP_TONAL_SKIP = 0.95
_LSB_16 = 1.0 / 32768.0


def _tonal_fraction(x: np.ndarray) -> float:
    """Share of the window's energy in its 4 strongest spectral peaks (each +/-3 bins, Hann window)."""
    n = len(x)
    w = 0.5 - 0.5 * np.cos(2.0 * np.pi * np.arange(n) / (n - 1))
    p = np.abs(np.fft.rfft((x - np.mean(x)) * w)) ** 2
    total = float(np.sum(p))
    if not np.isfinite(total) or total <= 0.0:
        return 0.0
    top = 0.0
    for _ in range(4):
        k = int(np.argmax(p))
        lo, hi = max(0, k - 3), min(len(p), k + 4)
        top += float(np.sum(p[lo:hi]))
        p[lo:hi] = 0.0
    return top / total


def detect_upstream_rail_clipping(samples: np.ndarray) -> dict[str, Any]:
    """Detect digital rail clipping even when a later volume control attenuated it below 0.95.

    Run it on the device's capture before any sample-rate conversion (resampling rings around flat tops).
    """
    rep: dict[str, Any] = {
        "clipped": False,
        "skipped_tonal": False,
        "rail_peak": 0.0,
        "rail_samples": 0,
        "near_rail_samples": 0,
        "density_ratio": 0.0,
        "tonal_fraction": 0.0,
    }
    x = np.asarray(samples, dtype=np.float64)
    if len(x) < RAIL_CLIP_MIN_SAMPLES:
        return rep
    x = np.where(np.isfinite(x), x, 0.0)
    pos = max(0.0, float(np.max(x)))
    neg = max(0.0, float(-np.min(x)))
    pk = max(pos, neg)
    rep["rail_peak"] = pk
    if pk < RAIL_CLIP_MIN_PEAK:
        return rep
    rep["tonal_fraction"] = _tonal_fraction(x)
    if rep["tonal_fraction"] >= RAIL_CLIP_TONAL_SKIP:
        rep["skipped_tonal"] = True
        return rep
    rms = float(np.sqrt(np.mean(x * x)))
    eps = min(0.5 * _LSB_16, 1e-3 * pk)
    width = max(0.05 * rms, 3.0 * _LSB_16)
    rail = band = 0
    for sign, top in ((1.0, pos), (-1.0, neg)):
        if top < 0.5 * pk:
            continue
        a = sign * x
        at = a >= top - eps
        rail += int(np.count_nonzero(at))
        band += int(np.count_nonzero(~at & (a >= top - eps - width)))
    rep["rail_samples"] = rail
    rep["near_rail_samples"] = band
    # Normalize the wider near-rail band back to a 1-LSB bin so it compares apples-to-apples with
    # the rail bin (without this, M9IAN's real ~2.3σ clipping at 0.0252 with an 18-21 LSB band
    # scored 0.47-0.97x and missed all 5/5 failed-burst WAVs).
    eff_bins = max(width / _LSB_16, 1.0)
    band_per_lsb = band / eff_bins
    rep["density_ratio"] = rail / max(band_per_lsb, 1.0)
    rep["clipped"] = rail >= RAIL_CLIP_MIN_RAIL_SAMPLES and rep["density_ratio"] >= RAIL_CLIP_MIN_RATIO
    return rep


class BaseRigBackend:
    """Abstract half-duplex radio/audio backend."""

    _manual_freq_hz: float | None = None
    _tx_inhibited_flag: bool = False
    _tx_stopped: bool = False
    _last_tx_aborted: bool = False
    _last_tx_keyed: bool = False
    tx_gain: float = 1.0
    _simple_tx_active: threading.Event | None = None
    _simple_tx_abort: threading.Event | None = None
    on_audio_tap: Callable[[np.ndarray, bool], None] | None = None

    def is_tx_active(self) -> bool:
        ev = self._simple_tx_active
        return bool(ev is not None and ev.is_set())

    def set_tx_gain(self, gain: float) -> float:
        """Update digital TX output gain live (clamped to 0.05..1.00; non-finite values ignored)."""
        try:
            g = float(gain)
        except (TypeError, ValueError):
            return float(self.tx_gain)
        if not math.isfinite(g):
            return float(self.tx_gain)
        self.tx_gain = max(0.05, min(1.0, g))
        return float(self.tx_gain)

    def get_tx_timeout_sec(self) -> float:
        """Maximum single-transmission duration enforced by the hardware PTT watchdog."""
        ptt = getattr(self, "ptt", None)
        if ptt is not None and hasattr(ptt, "max_tx_sec"):
            return max(1.0, float(ptt.max_tx_sec))
        return 25.0

    def test_ptt(self, duration_ms: int = 500) -> bool:
        return False

    def transmit(self, baseband_iq: np.ndarray, usb_audio: np.ndarray) -> None:
        raise NotImplementedError

    def transmit_cw(self, usb_audio: np.ndarray) -> bool:
        """Transmit an audio-only CW ID waveform (48 kHz mono float64). Returns True if completed."""
        self.transmit(np.empty(0, dtype=np.complex128), usb_audio)
        return not bool(getattr(self, "was_tx_aborted", lambda: False)())

    def transmit_continuous(self, loop_audio: np.ndarray, *, max_sec: float = 15.0) -> dict[str, Any]:
        """Loop `loop_audio` continuously with live `self.tx_gain` scaling until `abort_tx()` or `max_sec`."""
        base = np.asarray(loop_audio, dtype=np.float32).reshape(-1)
        if base.size == 0:
            raise ValueError("loop_audio must not be empty")
        if self._simple_tx_active is None:
            self._simple_tx_active = threading.Event()
        if self._simple_tx_abort is None:
            self._simple_tx_abort = threading.Event()
        if not self._begin_simple_tx():
            return {"keyed": False, "aborted": True, "elapsed_sec": 0.0, "timed_out": False}
        self._simple_tx_abort.clear()
        self._simple_tx_active.set()
        limit = max(0.2, float(max_sec))
        block = 1024
        pos = 0
        prev_gain = float(self.tx_gain)
        t0 = time.monotonic()
        timed_out = False
        try:
            while not self._simple_tx_abort.is_set() and not self._tx_stopped and not getattr(self, "_closed", False):
                elapsed = time.monotonic() - t0
                if elapsed >= limit:
                    timed_out = True
                    break
                rem_samples = block
                if pos + rem_samples <= base.size:
                    raw = base[pos : pos + rem_samples]
                    pos = (pos + rem_samples) % base.size
                else:
                    first = base[pos:]
                    need = rem_samples - first.size
                    reps = (need + base.size - 1) // base.size
                    tail = np.tile(base, reps)[:need]
                    raw = np.concatenate([first, tail])
                    pos = need % base.size
                target_gain = float(self.tx_gain)
                ramp = np.linspace(prev_gain, target_gain, raw.size, dtype=np.float32)
                prev_gain = target_gain
                out = np.clip(raw * ramp, -0.99, 0.99)
                if self.on_audio_tap is not None:
                    try:
                        self.on_audio_tap(out, True)
                    except Exception:
                        pass
                dt = min(block / AUDIO_FS_HZ, max(0.0, limit - (time.monotonic() - t0)))
                if dt > 0.0:
                    self._simple_tx_abort.wait(dt)
            aborted = bool(self._simple_tx_abort.is_set() or self._tx_stopped or getattr(self, "_closed", False))
            if aborted:
                self._last_tx_aborted = True
            return {
                "keyed": True,
                "aborted": aborted,
                "elapsed_sec": round(time.monotonic() - t0, 3),
                "timed_out": timed_out,
            }
        finally:
            self._simple_tx_active.clear()

    def set_tx_inhibit(self, enabled: bool) -> None:
        """Inhibit any new PTT key-up while operator TX Hold is engaged."""
        self._tx_inhibited_flag = bool(enabled)

    def was_tx_aborted(self) -> bool:
        """True if the most recent `transmit()` was inhibited or aborted before completion."""
        return bool(self._last_tx_aborted)

    def was_tx_keyed(self) -> bool:
        """True if the most recent `transmit()` actually keyed PTT (RF may have gone out, even if aborted)."""
        return bool(self._last_tx_keyed)

    def stop_tx(self) -> None:
        """Modem stop/shutdown: inhibit any later key-up and abort a burst in progress."""
        self._tx_stopped = True
        self.abort_tx()

    def clear_tx_stop(self) -> None:
        """Modem (re)start: lift the stop latch set by `stop_tx()` so an in-process restart can transmit."""
        self._tx_stopped = False
        self._last_tx_aborted = False

    def reset_busy_baseline(self, band: str | None | object = _BAND_UNCHANGED) -> None:
        """QSY / band / mode change: make the channel-busy detector relearn its adaptive baselines.

        fix11: ``band`` names the band the dial is now on; the detector parks the old band's learned noise
        model and restores the new band's if it has one. ``band=None`` means "not on a known amateur band"
        (no memory is used there); leaving it out keeps the current band.
        """
        det = getattr(getattr(self, "_detector", None), "busy_detector", None)
        rb = getattr(det, "request_band_context", None)
        if band is not _BAND_UNCHANGED and callable(rb):
            rb(UNKNOWN_BAND if band is None else str(band))
        req = getattr(det, "request_adaptive_reset", None)
        if callable(req):
            req()

    def _begin_simple_tx(self) -> bool:
        """For backends without PTT hardware: honor TX Hold / Stop and reset the per-burst abort flags."""
        if self._tx_inhibited_flag or self._tx_stopped or getattr(self, "_closed", False):
            self._last_tx_aborted = True
            self._last_tx_keyed = False
            return False
        self._last_tx_aborted = False
        self._last_tx_keyed = True
        return True

    def abort_tx(self) -> None:
        """Stop a burst in progress and drop PTT as soon as the backend allows (operator TX Hold)."""
        self._last_tx_aborted = True
        if self._simple_tx_abort is not None:
            self._simple_tx_abort.set()
        return None

    def receive(self, timeout_sec: float = 0.25) -> RxBurstPacket | None:
        raise NotImplementedError

    def is_rx_active(self) -> bool:
        """True if an incoming RF burst OR non-protocol HF channel activity is detected (LBT & BUSY)."""
        return self.is_channel_busy()

    def is_burst_active(self) -> bool:
        """True only while a burst of this protocol is arriving (still honored when the operator overrides BUSY)."""
        return False

    def is_burst_active_near(self, carrier_hz: float, narrow: bool) -> bool:
        """True if a burst overlapping a session on `carrier_hz` (narrow slot or Wide) is arriving (#62).

        Backends that cannot tell where a burst sits fall back to `is_burst_active()` (conservative)."""
        return self.is_burst_active()

    def is_channel_busy(self) -> bool:
        """True if mode-independent RF channel energy/tonal activity is detected in the SSB passband."""
        return False

    def notify_peer_frame_decoded(self) -> None:
        """Clear busy hang timer after decoding a frame from the active session peer (avoids ARQ turnaround lag)."""
        pass

    def rx_turnaround_guard_sec(self) -> float:
        """Minimum RX-to-TX turnaround guard after burst capture before keying TX (0.0 on sim/UDP)."""
        return 0.0

    def post_sack_yield_sec(self) -> float:
        """Half-duplex yield after SACKing a mid-transfer burst or NACK before starting outbound DATA."""
        return 0.0

    def has_live_cat_freq(self) -> bool:
        """True if dial frequency comes from live transceiver CAT (required by --unattended mode)."""
        return False

    def set_manual_freq_hz(self, freq_hz: float | None) -> None:
        self._manual_freq_hz = float(freq_hz) if (freq_hz is not None and freq_hz > 0) else None

    def set_dial_freq_hz(self, freq_hz: float) -> tuple[bool, str]:
        """Tune transceiver dial frequency via CAT when available, else update manual frequency.

        Returns `(ok, detail)` where `detail` is `"cat"`, `"manual"`, or an error reason.
        """
        f = float(freq_hz)
        if not math.isfinite(f) or f < 100_000.0 or f > 1_500_000_000.0:
            return False, f"Frequency {freq_hz} Hz is outside valid 0.1-1500 MHz range"
        self._manual_freq_hz = f
        return True, "manual"

    def get_dial_freq_hz(self) -> float | None:
        """Return transceiver dial frequency in Hz (from CAT if available, else manual fallback)."""
        return self._manual_freq_hz

    def cat_status(self) -> dict[str, Any]:
        """CAT health for LINK_STATUS: `cat_live` is None when the PTT driver has no CAT."""
        return {"cat_live": None, "cat_rig_model": None, "cat_rig_name": None}

    def rx_health(self) -> dict[str, Any]:
        """RX audio/CPU buffering health for LINK_STATUS (drops, queued 50 ms blocks, shed 50 ms blocks)."""
        return {
            "rx_audio_drops": 0,
            "rx_queue_depth": 0,
            "rx_scans_shed": 0,
            "rx_scans_shed_recent": 0,
        }

    def get_narrow_slots_hz(self) -> list[float]:
        """Return active multi-slot 500 Hz RX center frequencies, or [] for single-carrier 1500 Hz mode."""
        return []

    def set_narrow_slots_hz(self, slots_hz: list[float] | tuple[float, ...]) -> list[float] | None:
        """Reconfigure active multi-slot 500 Hz RX center frequencies live, or return None if unsupported."""
        _ = slots_hz
        return None

    def probe_rx_level(self, duration_sec: float = 0.5) -> tuple[float, float] | None:
        """Sample live RX audio for `duration_sec` and return (peak, rms), or None if not a live audio backend."""
        return None

    def probe_rx_audio(self, duration_sec: float = 0.5) -> dict[str, Any] | None:
        """Like `probe_rx_level`, plus `rail_clip` (upstream rail-clipping report, or None)."""
        lv = self.probe_rx_level(duration_sec)
        if lv is None:
            return None
        return {"peak": lv[0], "rms": lv[1], "rail_clip": None}

    def close(self) -> None:
        pass


# ---------------------------------------------------------------------------
# Mode-Independent HF Channel-Busy Detector (CW / FT8 / SSB / Wideband LBT)
# ---------------------------------------------------------------------------


class _StatBaseline:
    """Rolling noise baseline for one detector statistic (the tonal or the peak excess, in dB).

    On a quiet channel these statistics are maxima over ~30 sub-bands, so their level and spread depend on
    the receiver audio: FFT size, averaging, and how "lumpy" the noise is (a Flex DAX floor on a dummy load
    tripped the old fixed +9 / +8 dB thresholds most of the time; white noise sits near +6 / +2 dB).

    The baseline is `p50 + k * (p50 - p10)`: only the lower half of the distribution sets the spread, so
    traffic present less than about half the window (default 240 s) cannot drag it up. `k` is calibrated
    on white and lumpy Gaussian noise at FFT sizes 1024-4096 so the baseline lands at or above the
    per-hop 99th percentile (tonal, k = 2.6) or 99.9th percentile (peak, k = 4.3, the 0.2 s mean is
    strongly correlated hop to hop, so one exceedance tends to last the 5-of-7 vote).
    """

    def __init__(self, maxlen: int, min_samples: int, k_spread: float, tail_pct: float = 99.0) -> None:
        self._ring = np.zeros(max(16, int(maxlen)), dtype=np.float32)
        self._n = 0
        self._pos = 0
        self.min_samples = max(8, int(min_samples))
        self.k_spread = float(k_spread)
        self.tail_pct = float(min(max(tail_pct, 50.0), 100.0))
        self.baseline_db: float | None = None
        self.p50_db: float | None = None
        self.spread_db: float | None = None
        # fix10: the measured upper tail (default 99th percentile) of the learned noise-only values.
        self.tail_db: float | None = None

    @property
    def count(self) -> int:
        return self._n

    def add(self, v: float) -> None:
        if not math.isfinite(v):
            return
        self._ring[self._pos] = v
        self._pos = (self._pos + 1) % len(self._ring)
        if self._n < len(self._ring):
            self._n += 1

    def recompute(self) -> float | None:
        if self._n < self.min_samples:
            self.baseline_db = None
            return None
        p10, p50, tail = (float(v) for v in np.percentile(self._ring[: self._n], [10.0, 50.0, self.tail_pct]))
        spread = max(p50 - p10, 0.05)
        self.baseline_db = p50 + self.k_spread * spread
        self.p50_db = p50
        self.spread_db = spread
        self.tail_db = tail
        return self.baseline_db

    def reset(self) -> None:
        self._n = 0
        self._pos = 0
        self.baseline_db = None
        self.p50_db = None
        self.spread_db = None
        self.tail_db = None


class ChannelBusyDetector:
    """Mode-independent SSB passband channel-busy detector for LBT & Winlink BUSY.

    Deliberate Rust/Python difference: Rust `ohf-modemd` excludes the OHFD beacon sub-band
    (ohfd_center +/-120 Hz) from BUSY in Narrow mode (`effective_busy_exclude_band`, ohf-l2). The
    Python reference has no OHFD receiver, so it always monitors the whole passband.

    Detects non-protocol HF activity (CW, FT8/WSJT, RTTY, PSK, SSB voice, VARA, wideband data)
    across any receiver filter width (500 Hz narrow through 2.8 kHz wide) using an adaptive
    per-subband rolling percentile baseline:
      1. Automatic active-passband discovery from the per-subband floor (`>= peak - 15 dB`) so a
         500 Hz or tilted SSB RX filter never reads as permanently busy on band noise.
      2. Narrowband signals (CW/FT8/RTTY/PSK/PACTOR/SSB) are caught two ways: a sub-band rising +9 dB above
         its own learned floor, or standing +8 dB above the passband median right now (0.2 s mean). The second
         check catches signals already on frequency at startup and keeps long overs from being forgotten.
         Steady single tones are notched after ~15-30 s (longer than a 12.6 s FT8 transmission), and any other
         peak present more than 90% of the time for 4 minutes is treated as local noise.
      3. Wideband in-band power rise (`+6.0 dB`) above a 35 s rolling 30th-percentile floor ignores
         small noise steps (+3 dB) and slow drift (4 dB p-p), detects real wideband transmissions
         for ~10–25 s (then treats them as noise: level alone cannot tell the two apart), and adapts cleanly to +6/+10 dB band/preamp changes within ~30 s.
      4. Ignores digital silence / codec mutes (`< -95 dBFS`) and freezes floor updates for 2.5 s
         after strong bursts or falling edges so slow AGC (1–2 s release) never jams BUSY.
      5. 5-of-7 hop persistence rejects <20 ms QRN impulses, 0.5 s hang bridges CW/SSB gaps, and
         `clear_busy_hang()` releases immediately after a decoded frame from the active session peer.
      6. Adaptive tonal / peak thresholds (fix6): on plain receiver noise the tonal and peak statistics are
         maxima over many sub-bands and naturally sit near the old fixed +9 / +8 dB thresholds on some rigs
         (Flex DAX on a dummy load read BUSY forever). Each statistic's noise distribution is learned over a
         240 s window from hops whose in-band power is within 3 dB of the floor AND that show no localized
         signal (the tonal or peak maximum staying in one place, see `_signal_evidence`), fitted robustly (see
         `_StatBaseline`). fix10: the threshold is the lower of `learned baseline + adapt_margin_db` and the
         measured `adapt_tail_pct` (99th) percentile of the learned noise + `adapt_tail_margin_db`, plus the
         sensitivity offset, clamped to [min, ceiling]. The ceiling is the lower of `fixed default + max_rise_db`
         (10 dB) and `learned noise median + max_over_median_db` (8 dB), but never below the fixed default. So a
         signal 8 dB over the typical noise maximum, or 10 dB over the fixed default, always trips BUSY, however
         the baseline was learned. (fix6-fix9 capped at fixed + 3 dB, which sat inside the noise on Andrew's
         Flex DAX floor, tonal noise median +10.4 dB, and BUSY chattered about once a second.) Until
         `adapt_min_sec` (30 s) of quiet hops spread over `adapt_spread_sec` (60 s) is learned, the fixed
         thresholds apply. A QSY of >= 100 Hz or a mode change (`request_adaptive_reset`) drops the learned
         baselines and starts over.
      7. Signal-evidence trip (fix10): a hop whose tonal or peak maximum has stayed in one place (see
         `_signal_evidence`) and is at least at the fixed default threshold counts as hot even under a higher
         learned threshold, so weak steady CW / FT8 / RTTY / PSK keeps reading BUSY on a lumpy floor.
      8. Dwell and clear hold (fix10): BUSY asserts once the 5-of-7 vote has been met for `assert_dwell_sec`
         (0.17 s, a leaky hop count so the gaps between CW elements or FSK tones do not restart it), or at once
         on a hop at least `strong_margin_db` over a threshold, and releases `hang_sec` (1.5 s) after the last
         hot vote, so isolated noise maxima do not toggle it and short gaps inside a real transmission do not
         open a TX window.
      9. fix11 self-optimising noise model, for any band / time of day / gain:
         - Guardrails both ways: a learned tonal/peak threshold never drops below the fixed default (not
           trigger-happy on a clean floor) and never floats above the fix10 ceiling; a modest steady signal
           (+6-8 dB) under a high learned threshold is caught by the slow branch below.
         - Hold on lapse: once learned, a busy channel that starves the spread test (back-to-back FT8) keeps
           the learned thresholds instead of falling back to the fixed ones; only a QSY / mode reset clears them.
         - Per-band memory: a QSY parks the band's learned noise statistics and a QSY back restores them.
         - Slow per-frequency contrast (`slow_*`): ~0.3 s average per ~16 Hz bin minus the higher one-sided
           neighbour median, with its own threshold learned from noise-only hops (median + 7 MAD, clamped to
           5..14 dB), crash-frozen averaging, bins standing out > 90% of `background_sec` treated as background
           (spurs), and a 0.1 s confirmation so it releases promptly.
         - Impulsive static (`static_crest_db`, 80 m at night): when the 5 ms block-energy crest over the last
           0.5 s is >= 8 dB (receiver noise / FT8 / OFDM ~4-5 dB), the wideband branch, and the tonal/peak branch
           on hops where the whole passband is up, do not vote. Signal evidence and the slow branch still do.
         All statistics are power ratios, so decisions do not depend on absolute level (preamp, DAX gain).
    """

    def __init__(
        self,
        fs_audio: float = AUDIO_FS_HZ,
        n_fft: int = 2048,
        f_lo_hz: float = 300.0,
        f_hi_hz: float = 2700.0,
        subband_bins: int = 3,
        wideband_thresh_db: float = 6.0,
        # fix11 slow per-frequency contrast branch (weak steady signals that never lift one-hop maxima).
        slow_contrast: bool = True,
        slow_avg_sec: float = 0.3,
        slow_min_db: float = 5.0,
        slow_max_db: float = 14.0,
        slow_k_mad: float = 7.0,
        slow_dwell_sec: float = 0.1,
        slow_confirm_db: float = 3.0,
        static_crest_db: float = 8.0,
        tonal_thresh_db: float = 9.0,
        startup_tonal_thresh_db: float = 10.5,
        peak_thresh_db: float = 8.0,
        min_signal_db: float = -95.0,
        hang_sec: float = 1.50,
        floor_window_sec: float = 35.0,
        birdie_adapt_sec: float = 15.0,
        stopband_db: float = 25.0,
        background_sec: float = 240.0,
        agc_settle_sec: float = 2.50,
        threshold_offset_db: float = 0.0,
        votes_needed: int = 5,
        votes_window: int = 7,
        adaptive: bool = True,
        adapt_margin_db: float = 0.5,
        adapt_min_sec: float = 30.0,
        adapt_spread_sec: float = 60.0,
        adapt_window_sec: float = 240.0,
        tonal_k_spread: float = 2.6,
        peak_k_spread: float = 4.3,
        tonal_min_db: float = 6.0,
        peak_min_db: float = 4.0,
        max_rise_db: float = 10.0,
        evidence_sec: float = 2.0,
        evidence_share: float = 0.5,
        evidence_below_base_db: float = 2.0,
        evidence_holdoff_sec: float = 4.0,
        adapt_tail_pct: float = 99.0,
        adapt_tail_margin_db: float = 1.5,
        hold_learned_on_lapse: bool = True,
        max_over_median_db: float = 8.0,
        evidence_trip: bool = True,
        assert_dwell_sec: float = 0.17,
        strong_margin_db: float = 3.0,
    ) -> None:
        self.fs_audio = float(fs_audio)
        self.votes_window = max(1, int(votes_window))
        self.votes_needed = max(1, min(int(votes_needed), self.votes_window))
        self.threshold_offset_db = float(threshold_offset_db)
        self.n_fft = int(n_fft)
        self.hop = max(256, self.n_fft // 2)
        self.hop_sec = self.hop / self.fs_audio
        self.wideband_thresh_db = float(wideband_thresh_db)
        self.tonal_thresh_db = float(tonal_thresh_db)
        self.startup_tonal_thresh_db = float(startup_tonal_thresh_db)
        self.peak_thresh_db = float(peak_thresh_db)
        if self.threshold_offset_db:
            self.wideband_thresh_db += self.threshold_offset_db
            self.tonal_thresh_db += self.threshold_offset_db
            self.peak_thresh_db += self.threshold_offset_db
            self.startup_tonal_thresh_db += self.threshold_offset_db
        # Fixed (configured + offset) thresholds; used until the adaptive baselines have learned enough.
        self.tonal_base_db = self.tonal_thresh_db
        self.peak_base_db = self.peak_thresh_db
        self.adaptive = bool(adaptive)
        self.adapt_margin_db = float(adapt_margin_db)
        self.tonal_min_db = float(tonal_min_db) + self.threshold_offset_db
        self.peak_min_db = float(peak_min_db) + self.threshold_offset_db
        # Ceiling: a learned threshold never sits more than `max_rise_db` above the fixed default, nor more
        # than `max_over_median_db` above the learned noise median (but never below the fixed default), so a
        # signal that clears either always trips BUSY, however the baseline was learned.
        self.max_rise_db = max(0.0, float(max_rise_db))
        self.max_over_median_db = max(0.0, float(max_over_median_db))
        self.adapt_tail_margin_db = float(adapt_tail_margin_db)
        self.hold_learned_on_lapse = bool(hold_learned_on_lapse)
        self.evidence_trip = bool(evidence_trip)
        self.assert_dwell_sec = max(0.0, float(assert_dwell_sec))
        self.strong_margin_db = float(strong_margin_db)
        # Leaky count of hops with the vote met: +1 per hot hop, -1 per cold hop, so a dip between CW elements
        # or FSK tones does not restart the dwell, while sparse noise maxima never build it up.
        self._dwell_hops = int(round(self.assert_dwell_sec / self.hop_sec))
        self._hot_run: int = 0
        self._frame_strong: bool = False
        self.tonal_max_db = self.tonal_base_db + self.max_rise_db
        self.peak_max_db = self.peak_base_db + self.max_rise_db
        self.min_signal_db = float(min_signal_db)
        self.hang_sec = float(hang_sec)
        self.stopband_db = float(stopband_db)
        self.background_len = max(10, int(round(background_sec)))
        self._hops_per_sec = max(1, int(round(1.0 / self.hop_sec)))
        self.max_floor_hops = max(64, int(round(floor_window_sec / self.hop_sec)))
        self.birdie_hops = max(20, int(round(birdie_adapt_sec / self.hop_sec)))
        self.agc_settle_sec = float(agc_settle_sec)
        _adapt_min = max(16, int(round(adapt_min_sec / self.hop_sec)))
        _adapt_len = max(_adapt_min, int(round(adapt_window_sec / self.hop_sec)))
        self._tonal_stat = _StatBaseline(_adapt_len, _adapt_min, tonal_k_spread, adapt_tail_pct)
        self._peak_stat = _StatBaseline(_adapt_len, _adapt_min, peak_k_spread, adapt_tail_pct)
        self.adapt_ready = False
        # Learning must be spread out in time: admitted hops must fall in this many distinct 5 s slots.
        self.adapt_window_sec = float(adapt_window_sec)
        self._adapt_slot_sec = 5.0
        self.adapt_min_slots = max(1, int(math.ceil(float(adapt_spread_sec) / self._adapt_slot_sec)))
        self._adapt_slots: dict[int, int] = {}
        # Sub-band signal evidence: the tonal or peak maximum sitting in the same place (+-1 sub-band) for
        # `evidence_share` of the last `evidence_sec`, above (fixed default - evidence_below_base_db).
        # Noise maxima wander over ~30 sub-bands; CW, FT8, PSK, RTTY stay put. Hops with evidence, and
        # `evidence_holdoff_sec` after it (CW gaps, FT8's 2.4 s pause), are never learned as noise.
        self._evid_len = max(8, int(round(float(evidence_sec) / self.hop_sec)))
        self.evidence_share = float(evidence_share)
        self.evidence_below_base_db = float(evidence_below_base_db)
        self.evidence_holdoff_sec = float(evidence_holdoff_sec)
        self._evid_peak: list[int] = []  # sub-band index of the peak maximum when above the level, else -99
        self._evid_tonal: list[int] = []
        self._evid_until: float = -1e9
        self.last_signal_evidence: bool = False
        self.last_evidence_hit: bool = False  # this hop only (no holdoff), for the evidence trip
        self._adaptive_reset_pending = False
        self._band_memory: dict[str, dict] = {}
        self._band_key: str | None = None
        self._pending_band: str | None = None
        self._initial_band: str | None = None
        self.band_restored = False
        self._pending_sensitivity: tuple[float, int, int] | None = None
        self._adapt_ever_ready = False
        self.adapt_held = False

        self._window = np.hanning(self.n_fft).astype(np.float64)
        self._win_norm = float(np.sum(self._window ** 2)) * float(self.n_fft)
        freqs = np.fft.rfftfreq(self.n_fft, d=1.0 / self.fs_audio)
        mask = (freqs >= f_lo_hz) & (freqs <= f_hi_hz)
        idxs = np.where(mask)[0]
        self._subband_bins = max(1, int(subband_bins))
        usable = (len(idxs) // self._subband_bins) * self._subband_bins
        self._band_idxs = idxs[:usable]
        self._n_subbands = usable // self._subband_bins

        self._buf = np.zeros(0, dtype=np.float64)
        self._samples_seen: int = 0
        self._hop_count: int = 0
        # Circular ring buffer of per-subband linear powers (max_floor_hops x n_subbands)
        self._sub_hist = np.empty((self.max_floor_hops, self._n_subbands), dtype=np.float32)
        self._hist_len: int = 0
        self._hist_pos: int = 0
        self._sub_floor_db: np.ndarray | None = None
        self._active_mask: np.ndarray = np.ones(self._n_subbands, dtype=bool)
        self._noise_floor_db: float | None = None
        self._prev_raw_total_db: float | None = None
        self._agc_settle_until: float = 0.0
        self._was_strong_until: float = 0.0
        self._sub_ema_db = np.full(self._n_subbands, -120.0, dtype=np.float64)
        self._sub_ema_init = False
        self._sub_const_hops = np.zeros(self._n_subbands, dtype=np.int32)
        # Slow background shape: one per-second mean of (sub-band dB - passband median dB) per row
        self._shape_acc = np.zeros(self._n_subbands, dtype=np.float64)
        self._shape_acc_n: int = 0
        self._shape_hist: list[np.ndarray] = []
        self._background_db = np.zeros(self._n_subbands, dtype=np.float64)
        self._birdie = np.zeros(self._n_subbands, dtype=bool)
        self._recent_pwr: list[np.ndarray] = []
        self.slow_contrast = bool(slow_contrast)
        self.slow_avg_sec = float(slow_avg_sec)
        self.slow_min_db = float(slow_min_db)
        self.slow_max_db = float(slow_max_db)
        self.slow_dwell_sec = float(slow_dwell_sec)
        self.slow_confirm_db = float(slow_confirm_db)
        self.static_crest_db = float(static_crest_db)
        self._blk_hist: list[float] = []
        self.last_crest_db = 0.0
        self.last_static = False
        self._slow_ema: np.ndarray | None = None
        self._slow_prev_frame: np.ndarray | None = None
        self._slow_nb: np.ndarray | None = None
        self._slow_nb_len = 0
        self._slow_bins = np.zeros(0, dtype=int)
        self._slow_tot_hist: list[float] = []
        self._slow_after_impulse = False
        self._slow_bin_sub: np.ndarray | None = None
        self._slow_short: list[np.ndarray] = []
        self.slow_confirm_contrast_db = 0.0
        self._slow_win = np.hanning(self.n_fft + self.hop).astype(np.float64)
        self._slow_hops = 0
        self._slow_stat = _StatBaseline(maxlen=_adapt_len, min_samples=_adapt_min, k_spread=2.0, tail_pct=99.0)
        self.slow_contrast_db = 0.0
        self.slow_thresh_db = self.slow_min_db
        self.slow_k_mad = float(slow_k_mad)
        self._slow_med: float | None = None
        self._slow_mad = 0.5
        self._slow_bg_ema: np.ndarray | None = None
        self._slow_bg_sec = float(background_sec)
        self._slow_run = 0.0
        self.last_slow_busy = False
        self._votes: list[bool] = []
        self._last_busy_sec: float = -1e9
        self._busy: bool = False
        self.last_total_db: float = -120.0
        self.last_branch: str = ""
        self.last_branch_margins: dict[str, float] = {}
        self.last_tonal_db: float = 0.0
        self.last_peak_db: float = 0.0
        self.last_inputs: dict[str, Any] = {}
        self.last_assert_inputs: dict[str, Any] = {}
        self.last_release_inputs: dict[str, Any] = {}
        self._last_hot_inputs: dict[str, Any] = {}
        self._period: dict[str, Any] = self._new_period()
        self._period_lock = threading.Lock()
        self.band_memory_max_age_sec = 2 * 3600.0
        self.impulsive_hang_sec = 0.4
        self.wide_impulse_crest_db = 6.0
        self._last_nonimp_hot_sec = -1e9
        self._busy_since_sec = 0.0
        self.last_sustained = False
        self.static_sustain_sec = 0.05
        self.static_sustain_db = 6.0
        self.static_sustain_frac = 1.0
        self.static_broadband_frac = 0.85
        self._last_wide_busy = False
        self._last_tonal_busy = False

    @property
    def is_busy(self) -> bool:
        return bool(self._busy)

    @property
    def noise_floor_db(self) -> float | None:
        return self._noise_floor_db

    def clear_busy_hang(self) -> None:
        """Immediately release busy hang timer (e.g. after decoding a frame from our session peer)."""
        now_s = self._samples_seen / self.fs_audio
        self._recent_pwr.clear()
        self._votes.clear()
        self._busy = False
        self._last_busy_sec = -1e9
        self._hot_run = 0
        self._agc_settle_until = max(self._agc_settle_until, now_s + self.agc_settle_sec)

    def reset_transient(self) -> None:
        """Clear transient audio buffer/votes across our own TX without losing tracked noise floor."""
        now_s = self._samples_seen / self.fs_audio
        self._buf = np.zeros(0, dtype=np.float64)
        self._recent_pwr.clear()
        self._votes.clear()
        self._busy = False
        self._last_busy_sec = -1e9
        self._hot_run = 0
        self._prev_raw_total_db = None
        self._agc_settle_until = max(self._agc_settle_until, now_s + self.agc_settle_sec)

    def reset(self) -> None:
        """Full reset including tracked noise floor and birdie tracker."""
        self.reset_transient()
        self._samples_seen = 0
        self._hop_count = 0
        self._hist_len = 0
        self._hist_pos = 0
        self._sub_floor_db = None
        self._active_mask = np.ones(self._n_subbands, dtype=bool)
        self._noise_floor_db = None
        self._agc_settle_until = 0.0
        self._was_strong_until = 0.0
        self._sub_ema_db.fill(-120.0)
        self._sub_ema_init = False
        self._sub_const_hops.fill(0)
        self._birdie.fill(False)
        self._shape_acc.fill(0.0)
        self._shape_acc_n = 0
        self._shape_hist.clear()
        self._background_db.fill(0.0)
        self._reset_adaptive_now()

    def request_sensitivity(self, offset_db: float, votes_needed: int, votes_window: int) -> None:
        """fix11: change the sensitivity offset / hop vote on the running detector at the next hop (thread-safe).

        The adaptive learning is KEPT. The learned tonal/peak noise statistics (percentiles of the noise-only
        hops) do not depend on the offset; the offset only shifts the thresholds computed from them, and the
        fixed bases, minima, ceilings, evidence floor and the wideband threshold all move by the same delta.
        So the new thresholds are exactly what a detector started with this preset would use once it had learned
        the same noise, without the ~30-60 s fallback to the fixed thresholds a relearn would cause.
        """
        offset_db = float(offset_db)
        if not math.isfinite(offset_db):
            offset_db = 0.0
        window = max(1, int(votes_window))
        self._pending_sensitivity = (offset_db, max(1, min(int(votes_needed), window)), window)

    def _apply_sensitivity_now(self) -> None:
        pending, self._pending_sensitivity = self._pending_sensitivity, None
        if pending is None:
            return
        offset_db, votes_needed, votes_window = pending
        delta = offset_db - self.threshold_offset_db
        self.threshold_offset_db = offset_db
        self.votes_needed = votes_needed
        self.votes_window = votes_window
        while len(self._votes) > self.votes_window:
            self._votes.pop(0)
        if delta == 0.0:
            return
        self.wideband_thresh_db += delta
        self.startup_tonal_thresh_db += delta
        self.tonal_base_db += delta
        self.peak_base_db += delta
        self.tonal_min_db += delta
        self.peak_min_db += delta
        self.tonal_max_db += delta
        self.peak_max_db += delta
        if self.adaptive and self.adapt_ready:
            # Refit from the kept noise statistics, with the new offset.
            self.tonal_thresh_db = self._fit_threshold(self._tonal_stat, self.tonal_base_db, self.tonal_min_db, self.tonal_max_db)
            self.peak_thresh_db = self._fit_threshold(self._peak_stat, self.peak_base_db, self.peak_min_db, self.peak_max_db)
        else:
            self.tonal_thresh_db = self.tonal_base_db
            self.peak_thresh_db = self.peak_base_db

    def request_adaptive_reset(self) -> None:
        """QSY / band / mode change: drop the learned tonal/peak baselines at the next hop (thread-safe).

        The detector falls back to the fixed thresholds until it has relearned the new channel's noise.
        """
        self._adaptive_reset_pending = True

    # ------------------------------------------------------------------
    # fix11: per-band memory of the learned noise model. A QSY away from a band parks that band's learned
    # noise-only statistics; a QSY back to the band restores them, so the detector starts from the band's last
    # learned state instead of the fixed defaults (which sit inside a lumpy DAX floor).
    # ------------------------------------------------------------------
    def request_band_context(self, band: str | None, initial: bool = False) -> None:
        """Tell the detector which amateur band the dial is on (thread-safe; applied at the next hop).

        ``initial=True`` only records the band the current learning belongs to (no QSY happened).
        """
        if initial:
            if self._band_key is None:
                self._initial_band = band
            return
        self._pending_band = band

    def _note_decision(self, was_busy: bool, frame_busy: bool, now_s: float) -> None:
        """fix11 test aid: period counters (unbiased busy share, flips, hot hops per branch) and the inputs of the
        hop that asserted BUSY / the last hot hop before it cleared."""
        with self._period_lock:
            self._note_decision_locked(was_busy, frame_busy)

    def _note_decision_locked(self, was_busy: bool, frame_busy: bool) -> None:
        p = self._period
        p["hops"] += 1
        p["busy_hops"] += int(self._busy)
        if frame_busy:
            br = p["hot_hops_by_branch"]
            for b in (self.last_branch or "?").split("+"):
                br[b] = br.get(b, 0) + 1
            self._last_hot_inputs = {"branch": self.last_branch, **self.last_inputs}
        if self._busy != was_busy:
            p["flips"] += 1
            if self._busy:
                self.last_assert_inputs = {"branch": self.last_branch, **self.last_inputs}
            else:
                self.last_release_inputs = dict(self._last_hot_inputs or {})

    def take_period_stats(self) -> dict[str, Any]:
        """Counters since the previous call (thread-safe swap); for the periodic BUSY snapshot."""
        with self._period_lock:
            p, self._period = self._period, self._new_period()
        hops = max(1, p["hops"])
        return {
            "period_sec": round(p["hops"] * self.hop_sec, 1),
            "busy_share": round(p["busy_hops"] / hops, 3),
            "flips": p["flips"],
            "hot_share_by_branch": {k: round(v / hops, 3) for k, v in sorted(p["hot_hops_by_branch"].items())},
        }

    @staticmethod
    def _new_period() -> dict[str, Any]:
        return {"hops": 0, "busy_hops": 0, "flips": 0, "hot_hops_by_branch": {}}

    def _snapshot_band(self) -> None:
        key = self._band_key
        if key is None or key == UNKNOWN_BAND or not self._adapt_ever_ready:
            return
        self._band_memory.pop(key, None)  # re-insert: oldest-first eviction order
        self._band_memory[key] = {
            "tonal": (self._tonal_stat._ring.copy(), self._tonal_stat._n, self._tonal_stat._pos),
            "peak": (self._peak_stat._ring.copy(), self._peak_stat._n, self._peak_stat._pos),
            "slow": (self._slow_stat._ring.copy(), self._slow_stat._n, self._slow_stat._pos),
            "at": time.monotonic(),
        }
        # keep memory bounded (one entry per amateur band)
        while len(self._band_memory) > 12:
            self._band_memory.pop(next(iter(self._band_memory)))

    def _restart_floor(self) -> None:
        self._hist_len = 0
        self._hist_pos = 0
        self._sub_floor_db = None
        self._noise_floor_db = None
        self._active_mask = np.ones(self._n_subbands, dtype=bool)
        self._recent_pwr.clear()

    def _restore_band(self, key: str | None) -> bool:
        mem = self._band_memory.get(key) if key is not None else None
        if mem is None:
            return False
        if time.monotonic() - float(mem.get("at", 0.0)) > self.band_memory_max_age_sec:
            # Too old to trust (band, antenna or noise may have changed): relearn from scratch.
            self._band_memory.pop(key, None)
            return False
        for stat, name in ((self._tonal_stat, "tonal"), (self._peak_stat, "peak"), (self._slow_stat, "slow")):
            ring, n, pos = mem[name]
            if ring.shape != stat._ring.shape:
                return False
            stat._ring[:] = ring
            stat._n = n
            stat._pos = pos
        return True

    def _reset_adaptive_now(self) -> None:
        self._adaptive_reset_pending = False
        self._snapshot_band()
        new_band = self._pending_band
        old_band = self._band_key if self._band_key is not None else self._initial_band
        if new_band is not None:
            if old_band is not None and new_band != old_band:
                # fix11: a different band (or passband) has a different floor (10 m sits ~11 dB over 40 m on
                # Andrew's DAX). Carrying the old 35 s floor history over made a 40 -> 10 m QSY read wideband
                # BUSY for ~30 s and a 10 -> 40 m QSY nearly deaf for as long. Start the floor history afresh.
                self._restart_floor()
            self._band_key = new_band
        self._pending_band = None
        self._adapt_ever_ready = False
        self.adapt_held = False
        self._tonal_stat.reset()
        self._peak_stat.reset()
        self._adapt_slots.clear()
        self._slow_stat.reset()
        self._slow_ema = None
        self._slow_prev_frame = None
        self._slow_tot_hist.clear()
        self._slow_short.clear()
        self._slow_med = None
        self._slow_bg_ema = None
        self._slow_hops = 0
        self._slow_run = 0.0
        self.slow_contrast_db = 0.0
        self.slow_confirm_contrast_db = 0.0
        self.slow_thresh_db = self.slow_max_db + self.threshold_offset_db
        self._slow_after_impulse = False
        self._slow_short.clear()
        self._blk_hist.clear()
        self.last_crest_db = 0.0
        self.last_static = False
        self.last_sustained = False
        self._last_nonimp_hot_sec = -1e9
        self._evid_peak.clear()
        self._evid_tonal.clear()
        self._evid_until = -1e9
        self.last_signal_evidence = False
        self.last_evidence_hit = False
        self.band_restored = False
        if self.adaptive and self._restore_band(self._band_key):
            # Restored statistics count as ready: refit now, and hold them if the spread test is not met yet.
            self._adapt_ever_ready = True
            self.band_restored = True
            self._update_adaptive_thresholds()
            return
        self.tonal_thresh_db = self.tonal_base_db
        self.peak_thresh_db = self.peak_base_db
        self.adapt_ready = False

    def _signal_evidence(self, now_s: float, peak_idx: int, peak_db: float, tonal_idx: int, tonal_db: float) -> bool:
        """True if this hop (or one in the last `evidence_holdoff_sec`) shows a signal localized in frequency."""
        hits = []
        for hist, idx, level, base in (
            (self._evid_peak, peak_idx, peak_db, self.peak_base_db),
            (self._evid_tonal, tonal_idx, tonal_db, self.tonal_base_db),
        ):
            hist.append(idx if level >= base - self.evidence_below_base_db else -99)
            if len(hist) > self._evid_len:
                hist.pop(0)
            if len(hist) >= self._evid_len // 2 and idx >= 0 and level >= base - self.evidence_below_base_db:
                same = sum(1 for h in hist if h >= 0 and abs(h - idx) <= 1)
                hits.append(same >= self.evidence_share * len(hist))
        self.last_evidence_hit = any(hits)
        if self.last_evidence_hit:
            self._evid_until = now_s + self.evidence_holdoff_sec
        self.last_signal_evidence = now_s < self._evid_until
        return self.last_signal_evidence

    @staticmethod
    def _local_contrast_db(vals: np.ndarray, idx: int) -> float:
        """vals[idx] minus the median of the usable sub-bands 2 and 3 away on either side."""
        n = len(vals)
        nb = [float(vals[i]) for i in (idx - 3, idx - 2, idx + 2, idx + 3) if 0 <= i < n and np.isfinite(vals[i])]
        if not nb or not np.isfinite(vals[idx]):
            return 0.0
        return float(vals[idx]) - float(np.median(nb))

    def _note_admitted(self, now_s: float) -> None:
        slot = int(now_s // self._adapt_slot_sec)
        self._adapt_slots[slot] = self._adapt_slots.get(slot, 0) + 1
        oldest = int((now_s - self.adapt_window_sec) // self._adapt_slot_sec)
        for k in [k for k in self._adapt_slots if k < oldest]:
            del self._adapt_slots[k]

    def _learned_slot_count(self) -> int:
        """Number of 5 s slots that hold at least 1 s of admitted hops (the ones that count as spread)."""
        need = max(1, int(round(1.0 / self.hop_sec)))
        return sum(1 for n in self._adapt_slots.values() if n >= need)

    def _learning_spread_ok(self) -> bool:
        return self._learned_slot_count() >= self.adapt_min_slots

    def _update_adaptive_thresholds(self) -> None:
        """Move the tonal / peak thresholds to the learned noise baselines (clamped), or back to fixed."""
        if not self.adaptive:
            return
        tb = self._tonal_stat.recompute()
        pb = self._peak_stat.recompute()
        if tb is None or pb is None or not self._learning_spread_ok():
            if self._adapt_ever_ready and tb is not None and pb is not None and self.hold_learned_on_lapse:
                # fix11: a busy channel (e.g. sustained FT8) starves the spread test of noise-only hops, but the
                # learned noise statistics are still in the ring. Keep using them (refit below) instead of
                # dropping back to the fixed 9/8 dB defaults, which sit inside a lumpy DAX floor and held BUSY
                # on through the gaps between FT8 slots. Only a QSY / mode reset clears the learned state.
                self.adapt_ready = True
                self.adapt_held = True
            else:
                self.adapt_ready = False
                self.adapt_held = False
                self.tonal_thresh_db = self.tonal_base_db
                self.peak_thresh_db = self.peak_base_db
                return
        else:
            self.adapt_ready = True
            self.adapt_held = False
            self._adapt_ever_ready = True
        self.tonal_thresh_db = self._fit_threshold(self._tonal_stat, self.tonal_base_db, self.tonal_min_db, self.tonal_max_db)
        self.peak_thresh_db = self._fit_threshold(self._peak_stat, self.peak_base_db, self.peak_min_db, self.peak_max_db)

    def _fit_threshold(self, stat: _StatBaseline, base_db: float, min_db: float, max_db: float) -> float:
        """Learned threshold for one statistic: just above its measured noise, within [min, ceiling]."""
        assert stat.baseline_db is not None and stat.p50_db is not None
        if not (math.isfinite(stat.baseline_db) and math.isfinite(stat.p50_db)):
            return float(base_db)  # never let a corrupt statistic set the threshold; fall back to the default
        learned = stat.baseline_db + self.adapt_margin_db
        if stat.tail_db is not None and math.isfinite(stat.tail_db):
            # The k-spread fit assumes a Gumbel-like tail; on lighter-tailed floors the measured 99th
            # percentile + margin is lower. Taking the lower keeps the fit at least as sensitive as fix6-fix9.
            learned = min(learned, stat.tail_db + self.adapt_tail_margin_db)
        learned += self.threshold_offset_db
        ceiling = min(max_db, stat.p50_db + self.max_over_median_db + self.threshold_offset_db)
        ceiling = max(ceiling, base_db)
        # fix11 lower guardrail: never below the fixed default (base), so a quiet receiver floor (e.g. 10 m at
        # night) cannot make the learned threshold trigger-happy.
        floor = max(min_db, base_db)
        return float(min(max(learned, floor), ceiling))

    def adaptive_levels(self) -> dict[str, Any]:
        """Learned baselines behind the current tonal / peak thresholds (for logs)."""

        def r(v: float | None) -> float | None:
            return None if v is None else round(float(v), 1)

        return {
            "adaptive": bool(self.adaptive),
            "adapt_ready": bool(self.adapt_ready),
            "adapt_held": bool(self.adapt_held),  # fix11: learned thresholds kept although the spread test lapsed
            "tonal_db": r(self.last_tonal_db),
            "peak_stat_db": r(self.last_peak_db),
            "tonal_learned_db": r(self._tonal_stat.baseline_db),
            "tonal_noise_p50_db": r(self._tonal_stat.p50_db),
            "peak_learned_db": r(self._peak_stat.baseline_db),
            "peak_noise_p50_db": r(self._peak_stat.p50_db),
            "tonal_noise_p99_db": r(self._tonal_stat.tail_db),
            "peak_noise_p99_db": r(self._peak_stat.tail_db),
            "busy_hold_sec": r(self.hang_sec),
            "tonal_base_db": r(self.tonal_base_db),
            "peak_base_db": r(self.peak_base_db),
            "learned_hops": int(min(self._tonal_stat.count, self._peak_stat.count)),
            "learned_slots": int(self._learned_slot_count()),
            "signal_evidence": bool(self.last_signal_evidence),
            "slow_contrast_db": r(self.slow_contrast_db),
            "slow_thresh_db": r(self.slow_thresh_db),
            "band_restored": bool(self.band_restored),
            "band": self._band_key,
            "crest_db": r(self.last_crest_db),  # fix11: 0.5 s crest of 5 ms block energies (static if >= 8)
            "impulsive_static": bool(self.last_static),
        }

    def push(self, chunk: np.ndarray) -> bool:
        """Feed 48 kHz mono float64 samples; returns current channel-busy state."""
        c = np.asarray(chunk, dtype=np.float64)
        if len(c) == 0:
            return self._busy
        self._buf = np.concatenate([self._buf, c]) if len(self._buf) else c.copy()

        while len(self._buf) >= self.n_fft:
            frame = self._buf[: self.n_fft]
            self._buf = self._buf[self.hop :]
            self._samples_seen += self.hop
            self._hop_count += 1
            now_s = self._samples_seen / self.fs_audio
            self._process_frame(frame, now_s)

        return self._busy

    def _recompute_floor(self) -> None:
        """Recompute per-subband 50th-percentile shape baseline, active RX passband, and unbiased wideband 30th-pct floor."""
        view = self._sub_hist[: self._hist_len]
        # Per-subband median (50th pct) accurately tracks passband shape & steady birdies without chi-sq bias
        sf_lin = np.percentile(view, 50.0, axis=0).astype(np.float64)
        sf = 10.0 * np.log10(sf_lin + 1e-18)
        self._sub_floor_db = sf
        # Active RX passband: exclude stopband sub-bands of narrow (e.g. 500 Hz) filters.
        # Reference the 4th-strongest sub-band so a single strong birdie cannot hide the real passband!
        sorted_sf = np.sort(sf)
        ref_idx = max(0, len(sorted_sf) - 4)
        passband_ref_db = float(sorted_sf[ref_idx])
        active = sf >= (passband_ref_db - self.stopband_db)
        if not np.any(active):
            active = np.ones(self._n_subbands, dtype=bool)
        self._active_mask = active
        # Unbiased wideband floor: 30th percentile of summed linear power across active passband
        active_totals = np.sum(view[:, active], axis=1, dtype=np.float64)
        self._noise_floor_db = 10.0 * math.log10(float(np.percentile(active_totals, 30.0)) + 1e-18)

    def _update_background(self, shape_db: np.ndarray) -> None:
        """Learn spectral peaks that never go away (e.g. power-supply hash), so they cannot block TX forever.

        Uses the 10th percentile of per-second means over a full `background_sec`, so a peak must be there
        more than 90% of the time. Overs, and FT8's 2.4 s gaps, keep real traffic from being learned.
        """
        self._shape_acc += shape_db
        self._shape_acc_n += 1
        if self._shape_acc_n < self._hops_per_sec:
            return
        self._shape_hist.append(self._shape_acc / self._shape_acc_n)
        self._shape_acc = np.zeros(self._n_subbands, dtype=np.float64)
        self._shape_acc_n = 0
        if len(self._shape_hist) > self.background_len:
            self._shape_hist.pop(0)
        if len(self._shape_hist) >= self.background_len:
            self._background_db = np.maximum(0.0, np.percentile(self._shape_hist, 10.0, axis=0))

    def _update_slow_contrast(self, pwr: np.ndarray) -> None:
        """fix11 slow per-frequency contrast (weak steady narrow signals).

        Per FFT bin (~16 Hz): an exponential time average (slow_avg_sec) of the power, minus the higher of the
        medians of the bins 47-187 Hz below and 47-187 Hz above; the best single bin or 3-bin run over 150-2650 Hz. Averaging
        over time pulls a weak steady signal (FT8, CW, a slow digital mode) out of the per-bin noise scatter;
        receiver noise and broadband static raise all bins together and cancel in the contrast. It is a
        ratio of powers, so it does not depend on the absolute level (preamp, DAX gain).

        Static crashes: hops whose total power is more than 2x (3 dB over) the median of the last ~0.5 s are left out of
        the average (frozen), so a crash cannot paint its random spectrum into it.
        Release: the same bins must also stand out in the last ~0.1 s (`slow_confirm_db`), so the branch lets
        go within about 0.1 s of the signal ending instead of waiting for the average to decay.
        """
        p = np.nan_to_num(np.asarray(pwr, dtype=np.float64), nan=0.0, posinf=0.0, neginf=0.0)
        if self._slow_nb is None or self._slow_nb_len != len(p):
            f = np.fft.rfftfreq(2 * (len(p) - 1), d=1.0 / self.fs_audio)
            df = float(f[1] - f[0])
            lo, hi = max(1, int(round(47.0 / df))), max(2, int(round(187.0 / df)))
            b = np.flatnonzero((f >= 150.0) & (f <= 2650.0))
            nb = np.full((2, len(b), hi - lo + 1), -1)
            for q, i in enumerate(b):
                for side, sgn in ((0, -1), (1, 1)):
                    r = [i + sgn * d for d in range(lo, hi + 1) if 0 <= i + sgn * d < len(f)]
                    nb[side, q, : len(r)] = r
            self._slow_bins, self._slow_nb, self._slow_nb_len = b, nb, len(p)
            self._slow_bin_sub = None
            self._slow_ema = None
        tot = float(np.sum(p[self._slow_bins]))
        self._slow_tot_hist.append(tot)
        if len(self._slow_tot_hist) > 24:
            self._slow_tot_hist.pop(0)
        # Receiver noise summed over ~150 bins varies well under 1 dB hop to hop, and a weak signal adds less
        # than 1 dB, so a hop 3 dB over the recent median is a crash (or a strong onset the tonal branch
        # catches anyway). The hop after one is skipped too: the 64 ms window still holds its tail.
        jump = len(self._slow_tot_hist) >= 8 and tot > 2.0 * float(np.median(self._slow_tot_hist))
        impulsive = jump or self._slow_after_impulse
        self._slow_after_impulse = jump
        if not impulsive:
            self._slow_short.append(p)
            if len(self._slow_short) > 5:
                self._slow_short.pop(0)
        if self._slow_ema is None:
            if impulsive:
                return
            self._slow_ema = p.copy()
            self._slow_hops = 0
        elif not impulsive:
            a = 1.0 - math.exp(-self.hop_sec / max(self.slow_avg_sec, self.hop_sec))
            self._slow_ema += a * (p - self._slow_ema)
        self._slow_hops += 1
        c = self._contrast3(self._slow_ema)
        excl = self._slow_excluded_bins()
        if excl is not None:
            c = np.where(excl, -np.inf, c)
        if self._slow_hops * self.hop_sec >= 3.0 * self.slow_avg_sec:
            # A bin that stands out nearly all the time (> 90% over `background_sec`, as for the peak branch) is
            # local background: a spur or carrier. Bins already standing out when the slow branch starts are
            # taken as present all along, so a spur below the fixed thresholds never reads BUSY by itself.
            hot = (c >= self.slow_thresh_db).astype(np.float64)
            if self._slow_bg_ema is None or len(self._slow_bg_ema) != len(c):
                # Only bins already far out (>= slow_max_db) at start are presumed to be a spur all along; a
                # weaker signal on the air at start is not notched out (fix11 review).
                self._slow_bg_ema = (c >= self.slow_max_db + self.threshold_offset_db).astype(np.float64)
            else:
                a_bg = 1.0 - math.exp(-self.hop_sec / max(self._slow_bg_sec, 1.0))
                self._slow_bg_ema += a_bg * (hot - self._slow_bg_ema)
            c = np.where(self._slow_bg_ema > 0.9, -np.inf, c)
        k = int(np.argmax(c))
        best = float(c[k])
        self.slow_contrast_db = best if math.isfinite(best) else 0.0
        self.slow_confirm_contrast_db = 0.0
        if self._slow_short:
            cs = self._contrast3(np.mean(self._slow_short, axis=0))
            lo, hi = max(0, k - 1), min(len(cs), k + 2)
            v = float(np.max(cs[lo:hi]))
            self.slow_confirm_contrast_db = v if math.isfinite(v) else 0.0

    def _slow_excluded_bins(self) -> np.ndarray | None:
        """Slow-band bins inside a notched birdie sub-band or outside the active RX passband."""
        if self._slow_bin_sub is None or len(self._slow_bin_sub) != len(self._slow_bins):
            f_slow = self._slow_bins * (self.fs_audio / (2.0 * (self._slow_nb_len - 1)))
            f_fft = np.fft.rfftfreq(self.n_fft, d=1.0 / self.fs_audio)[self._band_idxs]
            sub_lo = f_fft[:: self._subband_bins][: self._n_subbands] - 0.5 * (f_fft[1] - f_fft[0])
            width = self._subband_bins * float(f_fft[1] - f_fft[0])
            k = np.floor((f_slow - sub_lo[0]) / width).astype(int)
            self._slow_bin_sub = np.where((k >= 0) & (k < self._n_subbands), k, -1)
        k = self._slow_bin_sub
        bad = (k < 0) | (~self._active_mask[np.clip(k, 0, self._n_subbands - 1)]) | self._birdie[np.clip(k, 0, self._n_subbands - 1)]
        return bad

    def _contrast3(self, spec: np.ndarray) -> np.ndarray:
        """Per bin in the slow band: max(single bin, centred 3-bin mean) minus the higher one-sided neighbour median (dB)."""
        db = 10.0 * np.log10(spec + 1e-20)
        nbm = np.where(self._slow_nb < 0, np.nan, db[np.maximum(self._slow_nb, 0)])
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", RuntimeWarning)  # all-NaN side at the spectrum edge
            sides = np.nanmedian(nbm, axis=2)
        # The higher of the two one-sided medians: a filter skirt or tilt is high on one side only, so it
        # cannot pass for a signal; a real signal stands above both sides.
        ref = np.nanmax(np.where(np.isfinite(sides), sides, -np.inf), axis=0)
        c1 = db[self._slow_bins] - ref
        lin = spec[self._slow_bins]
        if len(lin) >= 3:
            m3 = np.convolve(lin, np.ones(3) / 3.0, mode="same")
            c3 = 10.0 * np.log10(m3 + 1e-20) - ref
            c1 = np.maximum(c1, c3)
        return np.where(np.isfinite(c1), c1, -np.inf)

    def _process_frame(self, frame: np.ndarray, now_s: float) -> None:
        if self._initial_band is not None:
            if self._band_key is None:
                self._band_key = self._initial_band
            self._initial_band = None
        if self._adaptive_reset_pending:
            self._reset_adaptive_now()
        if self._pending_sensitivity is not None:
            self._apply_sensitivity_now()
        if self.static_crest_db > 0.0:
            # fix11 (80 m static): 5 ms block energies of the newest hop, kept for ~0.5 s. Their spread
            # (95th minus 20th percentile, dB) is the crest: ~4-5 dB for receiver noise, FT8, OFDM or a steady
            # carrier; 10-14 dB for impulsive static (fast-attack crashes on 80 m at night).
            new = np.nan_to_num(np.asarray(frame[-self.hop :], dtype=np.float64), nan=0.0, posinf=0.0, neginf=0.0)
            blk = max(16, int(round(0.005 * self.fs_audio)))
            nb = len(new) // blk
            if nb:
                e = np.mean(np.square(new[: nb * blk]).reshape(nb, blk), axis=1)
                # Ignore exact-zero / muted blocks (e.g. TX blanking) so p20 never collapses to 0.0
                # and spikes `last_crest_db` to ~160 dB right after unkeying.
                self._blk_hist.extend(float(v) for v in e if v > 1e-18)
                keep = max(8, int(round(0.5 / 0.005)))
                if len(self._blk_hist) > keep:
                    del self._blk_hist[: len(self._blk_hist) - keep]
                if len(self._blk_hist) >= keep // 2:
                    hi_e, lo_e = np.percentile(self._blk_hist, [95.0, 20.0])
                    long_crest = float(10.0 * math.log10((hi_e + 1e-20) / (lo_e + 1e-20)))
                    # A signal that just switched on also shows a big crest until it fills ~80% of the 0.5 s
                    # window, so a wideband-only onset is gated for up to ~0.4 s (tonal signals are not gated).
                    self.last_crest_db = long_crest
                    # A sustained signal (an SSB syllable, a data burst, the first 0.4 s of any signal) holds
                    # every 5 ms block of the last `static_sustain_sec` >= 6 dB over the window's 20th
                    # percentile; a crash spikes and decays. Such a hop is never treated as impulsive static.
                    ns = max(2, int(round(self.static_sustain_sec / 0.005)))
                    tail = self._blk_hist[-ns:]
                    self.last_sustained = len(tail) >= ns and (
                        float(np.mean(np.asarray(tail) >= lo_e * 10.0 ** (self.static_sustain_db / 10.0)))
                        >= self.static_sustain_frac
                    )
        spec = np.fft.rfft(frame * self._window)
        pwr = (spec.real ** 2 + spec.imag ** 2) / max(self._win_norm, 1e-18)
        band_pwr = pwr[self._band_idxs]
        raw_total_pwr = float(np.sum(band_pwr))
        raw_total_db = 10.0 * math.log10(raw_total_pwr + 1e-18)
        self.last_total_db = raw_total_db

        # 1. Pure digital silence / post-TX codec mute: NEVER drag the noise floor down!
        if raw_total_db < self.min_signal_db:
            self._agc_settle_until = max(self._agc_settle_until, now_s + 0.40)
            self._prev_raw_total_db = None
            self._votes.append(False)
            if len(self._votes) > self.votes_window:
                self._votes.pop(0)
            self._hot_run = max(0, self._hot_run - 1)
            self._frame_strong = False
            if self._busy and (now_s - self._last_busy_sec) >= self.hang_sec:
                self._busy = False
            return

        # Falling-edge burst detector: a sudden >6 dB drop signals the end of a strong signal
        # whose slow AGC (1–2 s release) will temporarily duck band noise — freeze floor updates!
        if self._prev_raw_total_db is not None and (self._prev_raw_total_db - raw_total_db) >= 6.0:
            self._agc_settle_until = max(self._agc_settle_until, now_s + self.agc_settle_sec)
        self._prev_raw_total_db = raw_total_db

        # 2. Sub-band spectrum (~70 Hz resolution) & stationary narrow-spur (birdie) tracking
        sub_pwr = band_pwr.reshape(self._n_subbands, self._subband_bins).sum(axis=1)
        sub_db = 10.0 * np.log10(sub_pwr + 1e-18)
        if self.slow_contrast:
            # Frames overlap by n_fft - hop. The previous frame's first hop plus this frame is a contiguous
            # n_fft + hop span: finer bins (~16 Hz) for the slow branch at no extra latency.
            prev = self._slow_prev_frame
            fr = np.nan_to_num(np.asarray(frame, dtype=np.float64), nan=0.0, posinf=0.0, neginf=0.0)
            self._slow_prev_frame = fr.copy()
            if prev is not None and len(prev) == len(fr):
                long_frame = np.concatenate([prev[: self.hop], fr])
                lp = np.abs(np.fft.rfft(long_frame * self._slow_win)) ** 2
                self._update_slow_contrast(lp)

        # Reference passband floor for birdie check: 5th-strongest sub-band inside active mask (works on 500 Hz filters too!)
        act_sub_db = sub_db[self._active_mask]
        act_med_db = float(np.median(act_sub_db))

        if not self._sub_ema_init:
            self._sub_ema_db[:] = sub_db
            self._sub_ema_init = True
        else:
            elevated = sub_db >= (act_med_db + 6.0)
            stable = np.abs(sub_db - self._sub_ema_db) <= 3.0
            stay_const = elevated & stable
            # Leaky count: noise makes even a steady tone wobble past 3 dB now and then, but keyed or
            # modulated signals do it far too often to ever accumulate a full birdie_adapt_sec.
            # More than a few steady sub-bands at once is a wideband signal, not a birdie.
            if int(np.sum(stay_const)) > 6:
                stay_const = np.zeros(self._n_subbands, dtype=bool)
            self._sub_const_hops = np.clip(
                self._sub_const_hops + np.where(stay_const, 1, -8), 0, self.birdie_hops + self.birdie_hops // 4
            )
            self._sub_ema_db = np.where(
                stable,
                0.95 * self._sub_ema_db + 0.05 * sub_db,
                sub_db,
            )

        # Hysteresis: once recognised, a birdie stays notched until it has clearly changed
        self._birdie = (self._sub_const_hops >= self.birdie_hops) | (
            self._birdie & (self._sub_const_hops >= self.birdie_hops // 3)
        )
        # A tone also leaks into the sub-band on either side, and a very strong one into the next pair
        birdie_mask = self._birdie.copy()
        very_strong = self._birdie & (sub_db >= act_med_db + 25.0)
        for dist, src in ((1, self._birdie), (2, very_strong)):
            birdie_mask[dist:] |= src[:-dist]
            birdie_mask[:-dist] |= src[dist:]

        # 3. Tonal / narrowband detection (passband-aware so 500 Hz RX filters stay clear on noise!)
        evidence_busy = False
        wide_margin_db = float("nan")
        if self._sub_floor_db is None:
            # Startup (first ~0.1 s before floor initializes): compare peak vs 5th-highest subband
            # (500 Hz filter has >=6 flat passband subbands so peak - 5th stays <5 dB; CW/FT8 jumps >10 dB!)
            sorted_sub = np.sort(sub_db)
            tonal_db = float(sorted_sub[-1] - sorted_sub[max(0, len(sorted_sub) - 5)])
            peak_db = 0.0
            tonal_busy = tonal_db >= self.startup_tonal_thresh_db
            wide_busy = False
        else:
            # Compare each active non-birdie subband against its own learned median baseline,
            # subtracting the common wideband shift so flat +3/+6 dB noise steps never fake a tonal peak!
            non_birdie_active = self._active_mask & (~birdie_mask)
            if not np.any(non_birdie_active):
                non_birdie_active = self._active_mask
            delta_sub = sub_db[non_birdie_active] - self._sub_floor_db[non_birdie_active]
            rel_delta_sub = delta_sub - float(np.median(delta_sub))
            # Also compare against the passband median right now: the learned baseline absorbs any signal that
            # was already on frequency at startup, or that stays on for longer than about half the floor window.
            self._recent_pwr.append(sub_pwr)
            if len(self._recent_pwr) > 8:
                self._recent_pwr.pop(0)
            recent = np.asarray(self._recent_pwr)
            if self.adaptive and len(recent) >= 4:
                # Leave short impulses (QRN crashes) out of the 0.2 s mean: a frame 6 dB above the median of
                # its neighbours would otherwise leave a lumpy residue the lower adaptive peak threshold can see.
                # Steady signals (and keyed ones that are on most of the window) are unaffected; the tonal and
                # wideband branches still see every frame.
                tots = recent.sum(axis=1)
                keep = tots <= 4.0 * float(np.median(tots))
                if np.any(keep):
                    recent = recent[keep]
            avg_db = 10.0 * np.log10(np.mean(recent, axis=0) + 1e-18)  # ~0.2 s mean, steadier than one frame
            shape_db = avg_db - float(np.median(avg_db[non_birdie_active]))
            excess = np.where(non_birdie_active, shape_db - self._background_db, -np.inf)
            peak_idx = int(np.argmax(excess))
            peak_db = float(excess[peak_idx])
            self._update_background(shape_db)
            nba_idx = np.flatnonzero(non_birdie_active)
            tonal_pos = int(np.argmax(rel_delta_sub))
            tonal_db = float(rel_delta_sub[tonal_pos])
            tonal_idx = int(nba_idx[tonal_pos])
            tonal_busy = tonal_db >= self.tonal_thresh_db or peak_db >= self.peak_thresh_db

            # Wideband total power ONLY inside active non-birdie RX passband vs unbiased wideband 30th-pct floor
            eff_pwr_active = sub_pwr[non_birdie_active]
            eff_total_db = 10.0 * math.log10(float(np.sum(eff_pwr_active)) + 1e-18)
            if np.any(birdie_mask & self._active_mask):
                view = self._sub_hist[: self._hist_len]
                nb_totals = np.sum(view[:, non_birdie_active], axis=1, dtype=np.float64)
                eff_floor_db = 10.0 * math.log10(float(np.percentile(nb_totals, 30.0)) + 1e-18)
            else:
                assert self._noise_floor_db is not None
                eff_floor_db = self._noise_floor_db
            wide_margin_db = eff_total_db - (eff_floor_db + self.wideband_thresh_db)
            impulsive_static = (
                self.static_crest_db > 0.0
                and self.last_crest_db >= self.static_crest_db
                and not self.last_sustained
            )
            wide_busy = wide_margin_db >= 0.0
            broadband_hop = (
                bool(np.mean(delta_sub >= 6.0) >= self.static_broadband_frac) if len(delta_sub) else False
            )
            self.last_static = False
            if impulsive_static and (wide_busy or (tonal_busy and broadband_hop)):
                # fix11: impulsive broadband static. Level alone cannot tell a crash or a static storm from a
                # wideband signal, but its time structure can: over the last 0.5 s the crest is far above the
                # ~4-5 dB of noise-like signals (FT8, PSK, OFDM, a carrier, or a strong signal with static on
                # top, which pulls the crest down). Such hops do not vote BUSY on the wideband branch, nor on
                # the tonal/peak branch when the whole passband is up (a crash's random spectral shape).
                # Narrow signals in a quiet hop, signal evidence and the slow-contrast branch still vote.
                self.last_static = True
                wide_busy = False
                if broadband_hop:
                    tonal_busy = False
            # Arm AGC-ducking guard whenever signal is strong, WITHOUT blocking upward floor adaptation
            # on permanent +6/+10 dB noise steps (only ducked frames below floor+1 dB are excluded!)
            if eff_total_db >= (eff_floor_db + 8.0):
                self._was_strong_until = max(self._was_strong_until, now_s + self.agc_settle_sec)
            agc_ducked = (now_s < self._was_strong_until) and (eff_total_db < (eff_floor_db + 1.0))
            # Learn the noise distribution of the tonal / peak statistics from hops near the floor that show
            # no localized signal. Level alone can't tell lumpy noise from a weak signal: a +12 dB CW/FT8
            # signal in one sub-band lifts total power by only ~2 dB. Its maximum stays in one place, though,
            # while noise maxima wander, so hops with that evidence are left out (see `_signal_evidence`).
            # For the peak statistic use the contrast against sub-bands 2-3 away: a receiver tilt or filter
            # edge is high at the same place every hop too, but its neighbours are nearly as high.
            evidence = (
                self._signal_evidence(now_s, peak_idx, self._local_contrast_db(excess, peak_idx), tonal_idx, tonal_db)
                if self.adaptive
                else False
            )
            if (
                self.adaptive
                and not evidence
                and not wide_busy
                and not agc_ducked
                and now_s >= self._agc_settle_until
                and eff_total_db < (eff_floor_db + 3.0)
            ):
                self._tonal_stat.add(tonal_db)
                self._peak_stat.add(peak_db)
                self._note_admitted(now_s)
                if (
                    self.slow_contrast
                    and self._slow_hops * self.hop_sec >= 3.0 * self.slow_avg_sec
                    # never learn a hop whose slow contrast is already over the slow threshold: a weak steady
                    # signal that the one-hop evidence test misses would otherwise drag the slow threshold up.
                    # Until the first fit everything noise-only is learned (no truncation at a guessed level).
                    and (self._slow_med is None or self.slow_contrast_db < self.slow_thresh_db)
                ):
                    self._slow_stat.add(self.slow_contrast_db)
            if self.adaptive and self._hop_count % 12 == 0:
                # About every 0.25 s: the percentile fits are too costly to run on every 21 ms hop.
                self._update_adaptive_thresholds()

            if (
                self.evidence_trip
                and not tonal_busy
                and self.last_evidence_hit
                and (tonal_db >= self.tonal_base_db or peak_db >= self.peak_base_db)
            ):
                # A maximum that stays put is a signal, not lumpy noise: hold it to the fixed default thresholds.
                tonal_busy = True
                evidence_busy = True

        self.last_tonal_db = tonal_db
        self.last_peak_db = peak_db
        slow_busy = False
        if self.slow_contrast and self._slow_hops * self.hop_sec >= 3.0 * self.slow_avg_sec:
            st = self._slow_stat
            if st.count >= st.min_samples:
                if self._hop_count % 12 == 0 or self._slow_med is None:
                    v = st._ring[: st._n]
                    med = float(np.median(v))
                    mad = float(np.median(np.abs(v - med)))
                    self._slow_med, self._slow_mad = med, max(mad, 0.05)
                # Robust noise model (Andrew, fix11): median + k * MAD of the noise-only slow contrast. A weak
                # signal on a minority of the learned hops barely moves either, unlike a tail percentile.
                learned = self._slow_med + self.slow_k_mad * self._slow_mad + self.threshold_offset_db
                lo_c = self.slow_min_db + self.threshold_offset_db
                hi_c = self.slow_max_db + self.threshold_offset_db
                self.slow_thresh_db = float(min(max(learned, lo_c), hi_c))
            else:
                # Not learned yet: the slow branch does not vote (startup uses the fixed thresholds, as fix10).
                self.slow_thresh_db = self.slow_max_db + self.threshold_offset_db
            hot = st.count >= st.min_samples and self.slow_contrast_db >= self.slow_thresh_db and self.slow_confirm_contrast_db >= self.slow_confirm_db
            self._slow_run = min(self.slow_dwell_sec, max(0.0, self._slow_run + (self.hop_sec if hot else -self.hop_sec)))
            slow_busy = hot and self._slow_run >= self.slow_dwell_sec - 1e-9
        self.last_slow_busy = bool(slow_busy)
        self._last_wide_busy, self._last_tonal_busy = bool(wide_busy), bool(tonal_busy)
        frame_busy = bool(tonal_busy or wide_busy or slow_busy)
        # Clearly over a threshold (not a noise maximum grazing it): BUSY may assert without the dwell.
        # Wideband-only frames still go through the dwell: a lumpy floor can lift total power briefly.
        self._frame_strong = bool(
            math.isfinite(tonal_db)
            and math.isfinite(peak_db)
            and (
                tonal_db >= self.tonal_thresh_db + self.strong_margin_db
                or peak_db >= self.peak_thresh_db + self.strong_margin_db
            )
        )
        # Which branch says busy this hop, and by how many dB over its threshold (for logs).
        branches: list[str] = []
        margins: dict[str, float] = {}
        if self._sub_floor_db is None:
            if tonal_busy:
                branches.append("startup_tonal")
                margins["startup_tonal"] = tonal_db - self.startup_tonal_thresh_db
        else:
            if wide_busy:
                branches.append("wideband")
                margins["wideband"] = eff_total_db - (eff_floor_db + self.wideband_thresh_db)
            if tonal_db >= self.tonal_thresh_db:
                branches.append("tonal")
                margins["tonal"] = tonal_db - self.tonal_thresh_db
            if peak_db >= self.peak_thresh_db:
                branches.append("peak")
                margins["peak"] = peak_db - self.peak_thresh_db
            if evidence_busy:
                branches.append("evidence")
                margins["evidence"] = max(tonal_db - self.tonal_base_db, peak_db - self.peak_base_db)
            if slow_busy:
                branches.append("slow")
                margins["slow"] = self.slow_contrast_db - self.slow_thresh_db
        self.last_branch = "+".join(branches)
        self.last_branch_margins = {k: round(float(v), 1) for k, v in margins.items()}
        # fix11 test aid: every input of this hop's decision, margins signed (negative = below its threshold).
        def _m(a: float, b: float) -> float | None:
            v = float(a) - float(b)
            return round(v, 1) if math.isfinite(v) else None

        self.last_inputs = {
            "tonal_margin_db": _m(tonal_db, self.tonal_thresh_db),
            "peak_margin_db": _m(peak_db, self.peak_thresh_db),
            "wideband_margin_db": None if self._sub_floor_db is None else _m(wide_margin_db, 0.0),
            "slow_margin_db": _m(self.slow_contrast_db, self.slow_thresh_db),
            "slow_confirm_db": round(float(self.slow_confirm_contrast_db), 1),
            "crest_db": round(float(self.last_crest_db), 1),
            "impulsive_static": bool(self.last_static),
            "evidence_hit": bool(self.last_evidence_hit),
            "frame_busy": bool(frame_busy),
        }

        # 4. Update 35 s rolling per-subband floor history (skip post-TX/post-burst AGC ducking!)
        if self._sub_floor_db is None:
            agc_ducked = False
        if now_s >= self._agc_settle_until and not agc_ducked:
            self._sub_hist[self._hist_pos] = sub_pwr.astype(np.float32)
            self._hist_pos = (self._hist_pos + 1) % self.max_floor_hops
            if self._hist_len < self.max_floor_hops:
                self._hist_len += 1
            if self._hist_len >= 4 and (
                self._sub_floor_db is None or self._hist_len <= 24 or (self._hop_count % 12 == 0)
            ):
                self._recompute_floor()

        # 5. Multi-hop persistence (5-of-7 ≈ 107 ms rejects <=20 ms +35 dB QRN spikes at any phase) + hang timer
        self._votes.append(frame_busy)
        if len(self._votes) > self.votes_window:
            self._votes.pop(0)

        # fix10: assert once the vote has been met for `assert_dwell_sec` worth of hops (leaky count), or at once
        # when this hop is clearly over a threshold; release `hang_sec` after the last hot vote.
        was_busy = self._busy
        if frame_busy:
            # fix11: a BUSY stretch carried only by impulsive wideband hops (static crashes: wideband-only, crest
            # >= `wide_impulse_crest_db`, not sustained) releases after `impulsive_hang_sec` instead of
            # `hang_sec`, so one crash no longer holds TX for 1.5 s. Any other hot hop (tonal/peak/slow/evidence,
            # or a sustained / low-crest wideband hop) within the stretch or the vote window before it restores
            # the full hang.
            wide_only = (
                self._last_wide_busy
                and not self._last_tonal_busy
                and not self.last_slow_busy
                and self.last_crest_db >= self.wide_impulse_crest_db
                and not self.last_sustained
            )
            if not wide_only:
                self._last_nonimp_hot_sec = now_s
        if sum(self._votes) >= self.votes_needed:
            self._hot_run = min(self._hot_run + 1, self._dwell_hops + 1)
            if self._busy or self._frame_strong or self._hot_run >= self._dwell_hops:
                if not self._busy:
                    self._busy_since_sec = now_s
                self._busy = True
                self._last_busy_sec = now_s
        else:
            self._hot_run = max(0, self._hot_run - 1)
            if self._busy:
                window_sec = self.votes_window * self.hop_sec + self.assert_dwell_sec
                impulsive_only = self._last_nonimp_hot_sec < self._busy_since_sec - window_sec
                hang = self.impulsive_hang_sec if impulsive_only else self.hang_sec
                if (now_s - self._last_busy_sec) >= hang:
                    self._busy = False
        self._note_decision(was_busy, frame_busy, now_s)


# ---------------------------------------------------------------------------
# Continuous Sliding-Window ZC Preamble RX Segmenter (Works Down to -12 dB SNR!)
# ---------------------------------------------------------------------------

# A 0.64 s Narrow preamble sits fully inside the 1.55 s narrow scan window and clear of the 0.08 s edge
# guard for ~0.83 s, so the narrow cadence (check_narrow_every * scan_interval) must stay below that with
# margin for chunk-boundary jitter. Staggering at scan_interval_sec=0.50 (1.0 s cadence) missed bursts.
_NARROW_MAX_CADENCE_SEC = 0.75


class StreamingBurstDetector:
    """Continuous 48 kHz audio burst detector driven by ZC preamble correlation + header length.

    Unlike energy-only squelch (which is blind below ~+6 dB SNR on noisy HF bands and adds
    300 ms silence-hang latency), this detector runs periodic FFT ZC preamble acquisition
    over a rolling 1.6 s audio ring buffer:
      - Acquires signals buried down to -12 dB SNR (Narrow) / -8 dB SNR (Wide)
      - Decodes the rugged 24-byte BurstHeader as soon as header samples arrive to learn the
        EXACT payload length (zero mid-burst QSB cutoff, zero wasted hang-timer latency!)
      - Emits cleanly framed 48 kHz RxBurstPackets ready for HARQPhyModem.
    """

    def __init__(
        self,
        fs_audio: float = AUDIO_FS_HZ,
        carrier_hz: float = USB_CARRIER_HZ,
        max_cfo_hz: float = 250.0,
        scan_interval_sec: float = 0.25,
        busy_sensitivity: dict[str, float] | None = None,
        check_narrow_every: int = 2,
        enable_wide: bool = True,
        enable_narrow: bool = True,
        enable_busy_detector: bool = True,
    ) -> None:
        self.fs_audio = float(fs_audio)
        self.carrier_hz = float(carrier_hz)
        self.max_cfo_hz = float(max_cfo_hz)
        self.scan_step_samples = max(1, int(round(scan_interval_sec * self.fs_audio)))
        self.check_narrow_every = max(1, int(check_narrow_every))
        self.enable_wide = bool(enable_wide)
        self.enable_narrow = bool(enable_narrow)
        if self.enable_narrow:
            # Never let staggering open a narrow coverage gap, whatever scan interval a caller picks.
            interval_sec = self.scan_step_samples / self.fs_audio
            max_every = max(1, int(math.floor(_NARROW_MAX_CADENCE_SEC / interval_sec + 1e-9)))
            self.check_narrow_every = min(self.check_narrow_every, max_every)
        self._bench = BenchModem()
        bs = busy_sensitivity or {}
        self.busy_detector: ChannelBusyDetector | None = (
            ChannelBusyDetector(
                fs_audio=fs_audio,
                threshold_offset_db=float(bs.get("offset_db", 0.0)),
                votes_needed=int(bs.get("votes_needed", 5)),
                votes_window=int(bs.get("votes_window", 7)),
            )
            if enable_busy_detector
            else None
        )

        # Rolling buffer state (all indices relative to self._buf_start_abs)
        self._buf = np.zeros(0, dtype=np.float64)
        self._buf_start_abs: int = 0
        self._samples_since_scan: int = 0
        self._scan_count: int = 0

        # Active burst capture state
        self._active: bool = False
        self._burst_start_abs: int = 0
        self._payload_start_abs: int = 0
        self._active_narrow: bool = False
        self._active_cfo: float = 0.0
        self._header_parsed: bool = False
        self._header_ok: bool = False
        self._target_end_abs: int = 0
        self._ignore_before_abs: int = 0

    @property
    def is_channel_busy(self) -> bool:
        return bool(self.busy_detector is not None and self.busy_detector.is_busy)

    @property
    def is_busy(self) -> bool:
        return bool(self._active or self.is_channel_busy)

    def clear_busy_hang(self) -> None:
        if self.busy_detector is not None:
            self.busy_detector.clear_busy_hang()

    def active_burst_spans(self) -> list[tuple[float, bool]]:
        """`(center_hz, narrow)` of the burst being captured, if any (center includes acquired CFO)."""
        if not self._active:
            return []
        return [(self.carrier_hz + float(self._active_cfo), bool(self._active_narrow))]

    def reset(self) -> None:
        """Clear rolling buffer (call when TX starts/stops so monitor audio never triggers RX)."""
        self._buf = np.zeros(0, dtype=np.float64)
        self._buf_start_abs = max(self._buf_start_abs, self._ignore_before_abs)
        self._ignore_before_abs = self._buf_start_abs
        self._samples_since_scan = 0
        self._active = False
        self._header_parsed = False
        if self.busy_detector is not None:
            self.busy_detector.reset_transient()

    def _try_parse_header_end(self) -> None:
        """Once header samples have arrived, decode BurstHeader to find the exact burst end sample."""
        baud, alpha, sps, n_data, n_uw, hdr_blk, l_pre, l_post = self._bench._mode_geom(self._active_narrow)
        n_block = n_data + n_uw
        # Samples needed after payload_start to decode header (plus RRC tail margin)
        hdr_dur_sec = (n_uw + hdr_blk * n_block + 32) / baud
        hdr_end_abs = self._payload_start_abs + int(math.ceil(hdr_dur_sec * self.fs_audio))
        cur_end_abs = self._buf_start_abs + len(self._buf)
        if cur_end_abs < hdr_end_abs:
            return

        seg_start = max(0, self._burst_start_abs - self._buf_start_abs)
        seg_end = min(len(self._buf), hdr_end_abs - self._buf_start_abs)
        seg = self._buf[seg_start:seg_end]
        # Re-anchor payload start inside bb (pad 50 ms on edges so FFT Hilbert has zero step transient!)
        pad_n = int(0.05 * self.fs_audio)
        seg_pad = np.concatenate([np.zeros(pad_n, dtype=np.float64), seg, np.zeros(pad_n, dtype=np.float64)])
        bb = usb_audio_to_baseband(seg_pad, fs_audio=self.fs_audio, fs_bb=BASEBAND_FS_HZ, carrier_hz=self.carrier_hz)

        # Re-anchor payload start inside padded bb
        pay_rel_audio = (self._payload_start_abs - (self._buf_start_abs + seg_start)) + pad_n
        pay_rel_bb = pay_rel_audio * (BASEBAND_FS_HZ / self.fs_audio)
        t_all = np.arange(len(bb), dtype=np.float64) / BASEBAND_FS_HZ

        def decode_header(pay_start_bb: float, coarse_cfo: float):
            # Same steps as HARQPhyModem.decode_harq_baseband: a header missed here cuts the burst off before its payload
            bb_c1 = bb * np.exp(-2j * np.pi * coarse_cfo * t_all)
            mf = _fast_matched_filter_bb(bb_c1, sps=sps, alpha=alpha, span_symbols=self._bench.RRC_SPAN_SYM)
            start_bb = refine_earliest_path_from_uws(
                mf, pay_start_bb, hdr_blk, n_data, n_uw, sps, l_pre, l_post, self._bench.ZC_ROOT
            )
            trk = track_fine_cfo_and_sro_from_uws(
                bb_c1, start_bb, hdr_blk, n_data, n_uw, baud, alpha, BASEBAND_FS_HZ, self._bench.ZC_ROOT
            )
            if trk.uw_coherence >= 0.70 or abs(trk.fine_cfo_hz) < 1.2:
                bb_c2 = bb_c1 * np.exp(-2j * np.pi * trk.fine_cfo_hz * t_all)
                mf = _fast_matched_filter_bb(bb_c2, sps=sps, alpha=alpha, span_symbols=self._bench.RRC_SPAN_SYM)
            hdr_syms = _sample_symbols_fractional(mf, start_bb, n_uw + hdr_blk * n_block, sps)
            hdr_bits, _, _, _, _, _ = self._bench._equalize_and_decode_blocks(
                hdr_syms, hdr_blk, n_data, n_uw, l_pre, l_post, "pi2_bpsk", "1/4", 1, 0, turbo_passes=2, llr_clip=20.0
            )
            return unpack_header(bits_to_bytes(hdr_bits))

        hdr, ok = decode_header(pay_rel_bb, self._active_cfo)
        if not ok:
            # Fallback: re-acquire preamble on the complete padded header capture to recover from any coarse
            # timing/CFO offset before deciding whether this was a true false trigger!
            resync = acquire_preamble(bb, fs_hz=BASEBAND_FS_HZ, narrow_mode=self._active_narrow, max_cfo_hz=self.max_cfo_hz, threshold_z=24.0)
            if resync.detected:
                pay_rel_bb = resync.payload_start_sample_bb
                self._payload_start_abs = (self._buf_start_abs + seg_start) + int(round(pay_rel_bb * (self.fs_audio / BASEBAND_FS_HZ))) - pad_n
                self._active_cfo = resync.cfo_hz
                hdr, ok = decode_header(pay_rel_bb, self._active_cfo)
        self._header_parsed = True
        self._header_ok = bool(ok and hdr is not None)
        if self._header_ok and hdr is not None:
            n_tot_blk = hdr_blk + hdr.n_payload_blocks
            total_dur_sec = (n_uw + n_tot_blk * n_block + 36) / baud + 0.08
            self._target_end_abs = self._payload_start_abs + int(math.ceil(total_dur_sec * self.fs_audio))
        else:
            # Header CRC failed (e.g. false trigger or corrupted header): release slot immediately instead
            # of locking blind for the full 5.5 s fallback window!
            self._target_end_abs = hdr_end_abs

    def push(
        self,
        chunk: np.ndarray,
        shared_bb_1500: np.ndarray | None = None,
        shared_bb_start_abs: int = 0,
        shared_carrier_hz: float = USB_CARRIER_HZ,
        skip_idle_scan: bool = False,
    ) -> list[RxBurstPacket]:
        """Feed a contiguous 48 kHz mono float64 audio chunk; returns any completed RxBurstPackets."""
        c = np.asarray(chunk, dtype=np.float64)
        if len(c) == 0:
            return []
        if self.busy_detector is not None:
            self.busy_detector.push(c)
        self._buf = np.concatenate([self._buf, c]) if len(self._buf) else c.copy()
        self._samples_since_scan += len(c)
        emitted: list[RxBurstPacket] = []

        # Cap idle rolling buffer to 1.85 s so memory stays tiny while preserving narrow-scan margin
        if not self._active:
            max_idle = int(1.85 * self.fs_audio)
            if len(self._buf) > max_idle:
                drop = len(self._buf) - max_idle
                self._buf = self._buf[drop:]
                self._buf_start_abs += drop

        # If actively capturing a detected burst, check header length and completion!
        if self._active:
            if not self._header_parsed:
                self._try_parse_header_end()
            cur_end_abs = self._buf_start_abs + len(self._buf)
            if cur_end_abs >= self._target_end_abs:
                s0 = max(0, self._burst_start_abs - self._buf_start_abs)
                s1 = min(len(self._buf), self._target_end_abs - self._buf_start_abs)
                burst = self._buf[s0:s1].copy()
                # Pad 100 ms silence lead/tail for clean matched-filter edge behavior
                pad = np.zeros(int(0.10 * self.fs_audio), dtype=np.float64)
                emitted.append(
                    RxBurstPacket(
                        samples=np.concatenate([pad, burst, pad]),
                        is_baseband=False,
                        fs_hz=self.fs_audio,
                        timestamp=time.monotonic(),
                        carrier_hz=self.carrier_hz,
                        mode_hint="narrow" if self._active_narrow else "wide",
                        header_precheck_ok=self._header_ok,
                    )
                )
                # Advance past this burst so the same preamble is never double-triggered!
                self._ignore_before_abs = self._target_end_abs - int(0.05 * self.fs_audio)
                keep_from = max(0, s1 - int(0.15 * self.fs_audio))
                self._buf = self._buf[keep_from:]
                self._buf_start_abs += keep_from
                self._active = False
                self._header_parsed = False
                self._samples_since_scan = 0
            return emitted

        # Idle scan: run fast FFT ZC preamble acquisition every scan_interval_sec.
        # skip_idle_scan CONSUMES a due tick (RX backpressure, or narrow slots paused under an active Wide burst).
        # Deferring it instead (keep the tick pending, scan on the first un-shed chunk) was measured for #36 and
        # rejected: under sustained overload every postponed scan fires together the moment the backlog dips under
        # the threshold, pinning the queue ~50% higher (more RX latency) with no gain in decoded bursts.
        if skip_idle_scan:
            if self._samples_since_scan >= self.scan_step_samples:
                self._samples_since_scan = 0
            return emitted

        min_scan_samples = int(0.45 * self.fs_audio)
        if self._samples_since_scan < self.scan_step_samples or len(self._buf) < min_scan_samples:
            return emitted

        self._samples_since_scan = 0
        self._scan_count += 1
        do_narrow = self.enable_narrow and (self._scan_count % self.check_narrow_every == 0)
        if (not self.enable_wide) and (not do_narrow):
            return emitted
        # Wide preamble is only 107 ms: scanning a 0.75 s tail halves FFT size vs 1.55 s with >0.6 s margin
        wide_only_tick = self.enable_wide and not do_narrow
        target_sec = 0.75 if wide_only_tick else 1.55
        if shared_bb_1500 is not None and len(shared_bb_1500) > 0:
            bb_src = shared_bb_1500
            if wide_only_tick:
                max_bb = int(round(target_sec * BASEBAND_FS_HZ))
                if len(bb_src) > max_bb:
                    bb_src = bb_src[-max_bb:]
            # Reuse the single shared Hilbert baseband (19.2 kHz @ shared_carrier_hz) via a cheap frequency shift!
            shift_hz = self.carrier_hz - float(shared_carrier_hz)
            if abs(shift_hz) < 1e-6:
                bb = bb_src
            else:
                t_bb = np.arange(len(bb_src), dtype=np.float64) / BASEBAND_FS_HZ
                bb = bb_src * np.exp(-2j * np.pi * shift_hz * t_bb)
            # Always anchor shared_bb to the tail of THIS detector's own buffer coordinate frame so
            # post-TX reset() or per-slot buffer trims can NEVER desynchronize sample offsets!
            seg_len_audio = int(round(len(bb) * (self.fs_audio / BASEBAND_FS_HZ)))
            scan_start_abs = (self._buf_start_abs + len(self._buf)) - seg_len_audio
        else:
            scan_len = min(len(self._buf), int(target_sec * self.fs_audio))
            scan_offset = len(self._buf) - scan_len
            seg = self._buf[scan_offset:]
            bb = usb_audio_to_baseband(seg, fs_audio=self.fs_audio, fs_bb=BASEBAND_FS_HZ, carrier_hz=self.carrier_hz)
            scan_start_abs = self._buf_start_abs + scan_offset
            seg_len_audio = scan_len

        sync = None
        if self.enable_wide:
            # Even when narrow is also due on this tick, slice the 0.75 s tail for wide acquisition
            max_w_bb = int(round(0.75 * BASEBAND_FS_HZ))
            if len(bb) > max_w_bb:
                bb_w = bb[-max_w_bb:]
                w_trim_audio = int(round((len(bb) - len(bb_w)) * (self.fs_audio / BASEBAND_FS_HZ)))
            else:
                bb_w = bb
                w_trim_audio = 0
            sync_w = acquire_preamble(bb_w, fs_hz=BASEBAND_FS_HZ, narrow_mode=False, max_cfo_hz=self.max_cfo_hz, threshold_z=28.0)
            if sync_w.detected:
                sync = sync_w
                scan_start_abs += w_trim_audio
        if sync is None and do_narrow and seg_len_audio >= int(1.1 * self.fs_audio):
            sync_n = acquire_preamble(bb, fs_hz=BASEBAND_FS_HZ, narrow_mode=True, max_cfo_hz=self.max_cfo_hz, threshold_z=28.0)
            if sync_n.detected:
                sync = sync_n

        if sync is not None and sync.detected:
            scale = self.fs_audio / BASEBAND_FS_HZ
            sps_mode = 48 if sync.narrow_mode else 8
            pre_start_bb = sync.payload_start_sample_bb - 256.0 * sps_mode
            pre_start_abs = scan_start_abs + int(round(pre_start_bb * scale))
            pay_start_abs = scan_start_abs + int(round(sync.payload_start_sample_bb * scale))
            cur_end_abs = self._buf_start_abs + len(self._buf)
            # Edge guard: wait one more scan tick if the ZC chirp preamble has not fully entered the buffer yet!
            # (A partial ZC chirp triggers early with a false time/CFO slope offset!)
            edge_margin = int((0.08 if sync.narrow_mode else 0.03) * self.fs_audio)
            if pay_start_abs > cur_end_abs - edge_margin:
                # Retry on the very next scan tick (even when check_narrow_every > 1) so an edge-deferred
                # narrow preamble never waits an extra staggered interval.
                if sync.narrow_mode and self.check_narrow_every > 1:
                    self._scan_count -= 1
                return emitted
            if pre_start_abs >= self._ignore_before_abs:
                self._active = True
                self._header_parsed = False
                self._active_narrow = sync.narrow_mode
                self._active_cfo = sync.cfo_hz
                self._burst_start_abs = max(self._buf_start_abs, pre_start_abs - int(0.10 * self.fs_audio))
                self._payload_start_abs = pay_start_abs
                # Conservative fallback cap until BurstHeader gives exact payload length
                fallback_sec = 5.5 if sync.narrow_mode else 2.2
                self._target_end_abs = pay_start_abs + int(round(fallback_sec * self.fs_audio))
                self._try_parse_header_end()
        return emitted


class MultiSlotBurstDetector:
    """Simultaneous Wide (1500 Hz) + Multi-Slot 500 Hz Narrowband RX detector inside one 2.8 kHz SSB passband.

    Computes a SINGLE shared 48 kHz -> 19.2 kHz analytic Hilbert baseband per scan interval and shifts
    each 500 Hz slot in baseband (cutting CPU ~5x vs independent Hilbert transforms per slot), while
    Kaiser FIR anti-aliasing inside `acquire_preamble` provides >85 dB adjacent-slot rejection.
    """

    @staticmethod
    def _sanitize_slots(narrow_slots_hz: tuple[float, ...] | list[float] | None) -> tuple[float, ...]:
        clean: list[float] = []
        for raw in narrow_slots_hz or ():
            f = float(raw)
            if not math.isfinite(f) or f < 250.0 or f > 2800.0:
                continue
            if any(abs(x - f) < 1.0 for x in clean):
                continue
            clean.append(f)
            if len(clean) >= 8:
                break
        return tuple(clean)

    def _build_detectors(self, slots: tuple[float, ...], scan_interval_sec: float) -> list[StreamingBurstDetector]:
        detectors: list[StreamingBurstDetector] = []
        if not slots:
            # Classic single-carrier Wide + Narrow detector at 1500 Hz
            detectors.append(
                StreamingBurstDetector(
                    fs_audio=self.fs_audio,
                    carrier_hz=self.wide_carrier_hz,
                    max_cfo_hz=250.0,
                    scan_interval_sec=scan_interval_sec,
                    enable_wide=self._enable_wide,
                    enable_narrow=True,
                    enable_busy_detector=False,
                )
            )
        else:
            if self._enable_wide:
                detectors.append(
                    StreamingBurstDetector(
                        fs_audio=self.fs_audio,
                        carrier_hz=self.wide_carrier_hz,
                        max_cfo_hz=250.0,
                        scan_interval_sec=scan_interval_sec,
                        enable_wide=True,
                        enable_narrow=False,
                        enable_busy_detector=False,
                    )
                )
            narrow_idx = 0
            for slot_hz in slots:
                nd = StreamingBurstDetector(
                    fs_audio=self.fs_audio,
                    carrier_hz=slot_hz,
                    max_cfo_hz=120.0,
                    scan_interval_sec=scan_interval_sec,
                    check_narrow_every=2,
                    enable_wide=False,
                    enable_narrow=True,
                    enable_busy_detector=False,
                )
                # Stagger narrow slots across even/odd scan ticks (0.70 s per slot inside 1.55 s window)
                # so peak per-tick CPU drops by ~2x while catching 100% of 0.64 s narrow preambles.
                nd._scan_count = narrow_idx % nd.check_narrow_every
                narrow_idx += 1
                detectors.append(nd)
            # Issue #6: Always keep a narrow detector at 1500 Hz (wide_carrier_hz) unless a slot already covers it,
            # so default 1500 Hz narrow CONNECTs and wide-mode G0 fade fallbacks never go deaf under --narrow-slots!
            if not any(abs(s - self.wide_carrier_hz) <= 50.0 for s in slots):
                nd = StreamingBurstDetector(
                    fs_audio=self.fs_audio,
                    carrier_hz=self.wide_carrier_hz,
                    max_cfo_hz=120.0,
                    scan_interval_sec=scan_interval_sec,
                    check_narrow_every=2,
                    enable_wide=False,
                    enable_narrow=True,
                    enable_busy_detector=False,
                )
                nd._scan_count = narrow_idx % nd.check_narrow_every
                detectors.append(nd)
        return detectors

    def __init__(
        self,
        fs_audio: float = AUDIO_FS_HZ,
        wide_carrier_hz: float = USB_CARRIER_HZ,
        narrow_slots_hz: tuple[float, ...] | list[float] | None = None,
        enable_wide: bool = True,
        scan_interval_sec: float = 0.35,
        busy_sensitivity: dict[str, float] | None = None,
    ) -> None:
        self.fs_audio = float(fs_audio)
        self.wide_carrier_hz = float(wide_carrier_hz)
        self._enable_wide = bool(enable_wide)
        self._slots_lock = threading.Lock()
        slots = self._sanitize_slots(narrow_slots_hz)
        self.narrow_slots_hz = slots
        self.scan_step_samples = max(1, int(round(scan_interval_sec * self.fs_audio)))
        self._shared_buf = np.zeros(0, dtype=np.float64)
        self._shared_start_abs: int = 0
        self._samples_since_scan: int = 0
        bs = busy_sensitivity or {}
        self.busy_detector = ChannelBusyDetector(
            fs_audio=fs_audio,
            threshold_offset_db=float(bs.get("offset_db", 0.0)),
            votes_needed=int(bs.get("votes_needed", 5)),
            votes_window=int(bs.get("votes_window", 7)),
        )
        self._detectors: list[StreamingBurstDetector] = self._build_detectors(slots, scan_interval_sec)

    def set_narrow_slots(self, narrow_slots_hz: tuple[float, ...] | list[float] | None) -> list[float]:
        """Reconfigure monitored 500 Hz slots live without disturbing the busy detector's adaptive noise floor."""
        slots = self._sanitize_slots(narrow_slots_hz)
        scan_interval_sec = 0.35 if slots else 0.25
        with self._slots_lock:
            self.narrow_slots_hz = slots
            self.scan_step_samples = max(1, int(round(scan_interval_sec * self.fs_audio)))
            self._shared_buf = np.zeros(0, dtype=np.float64)
            self._shared_start_abs = 0
            self._samples_since_scan = 0
            self._detectors = self._build_detectors(slots, scan_interval_sec)
        return list(slots)

    @property
    def _active(self) -> bool:
        return any(d._active for d in self._detectors)

    def active_burst_spans(self) -> list[tuple[float, bool]]:
        """`(center_hz, narrow)` of every burst being captured (center includes acquired CFO), #62."""
        return [span for d in list(self._detectors) for span in d.active_burst_spans()]

    @property
    def is_channel_busy(self) -> bool:
        return self.busy_detector.is_busy

    @property
    def is_busy(self) -> bool:
        return bool(self._active or self.is_channel_busy)

    def clear_busy_hang(self) -> None:
        if self.busy_detector is not None:
            self.busy_detector.clear_busy_hang()

    def reset(self) -> None:
        with self._slots_lock:
            self._shared_buf = np.zeros(0, dtype=np.float64)
            self._shared_start_abs = 0
            self._samples_since_scan = 0
            self.busy_detector.reset_transient()
            for d in self._detectors:
                d.reset()
                d._buf_start_abs = 0
                d._ignore_before_abs = 0

    def push(self, chunk: np.ndarray, skip_idle_scan: bool = False) -> list[RxBurstPacket]:
        c = np.asarray(chunk, dtype=np.float64)
        if len(c) == 0:
            return []
        with self._slots_lock:
            return self._push_locked(c, skip_idle_scan=skip_idle_scan)

    def _push_locked(self, c: np.ndarray, skip_idle_scan: bool = False) -> list[RxBurstPacket]:
        self.busy_detector.push(c)
        self._shared_buf = np.concatenate([self._shared_buf, c]) if len(self._shared_buf) else c.copy()
        max_keep = int(1.85 * self.fs_audio)
        if len(self._shared_buf) > max_keep:
            drop = len(self._shared_buf) - max_keep
            self._shared_buf = self._shared_buf[drop:]
            self._shared_start_abs += drop
        self._samples_since_scan += len(c)

        # Pause idle narrow-slot scans while a Wide burst is actively capturing so CPU stays
        # completely clear during the active burst (prevents mid-burst audio queue stalls, #36).
        wide_active = any(d._active and d.enable_wide for d in self._detectors)

        # Compute ONE shared 19.2 kHz analytic baseband only when a scan tick is due AND at least one slot will scan!
        shared_bb: np.ndarray | None = None
        shared_start = 0
        if not skip_idle_scan and len(self._shared_buf) >= int(0.45 * self.fs_audio):
            any_narrow_due = False
            any_wide_due = False
            for d in self._detectors:
                if d._active or (d._samples_since_scan + len(c) < d.scan_step_samples):
                    continue
                if d.enable_wide:
                    any_wide_due = True
                if d.enable_narrow and not wide_active:
                    if (not d.enable_wide) and ((d._scan_count + 1) % d.check_narrow_every != 0):
                        continue
                    if d.enable_wide and ((d._scan_count + 1) % d.check_narrow_every != 0):
                        continue
                    any_narrow_due = True
            if any_wide_due or any_narrow_due:
                target_sec = 1.55 if any_narrow_due else 0.75
                scan_len = min(len(self._shared_buf), int(target_sec * self.fs_audio))
                scan_off = len(self._shared_buf) - scan_len
                shared_bb = usb_audio_to_baseband(
                    self._shared_buf[scan_off:],
                    fs_audio=self.fs_audio,
                    fs_bb=BASEBAND_FS_HZ,
                    carrier_hz=self.wide_carrier_hz,
                )
                shared_start = self._shared_start_abs + scan_off
                self._samples_since_scan = 0

        out: list[RxBurstPacket] = []
        for d in self._detectors:
            d_skip = skip_idle_scan or (wide_active and not d.enable_wide)
            out.extend(
                d.push(
                    c,
                    shared_bb_1500=shared_bb,
                    shared_bb_start_abs=shared_start,
                    shared_carrier_hz=self.wide_carrier_hz,
                    skip_idle_scan=d_skip,
                )
            )
        # In multi-slot mode, suppress harmless Wide-on-Narrow and adjacent-slot Narrow-on-Narrow Hdr=FAIL
        # crosstalk whenever a valid narrow slot is actively decoding (or just emitted a valid burst).
        if self.narrow_slots_hz and out:
            active_narrow_freqs = [
                d.carrier_hz
                for d in self._detectors
                if d._active and d.enable_narrow and not d.enable_wide and (not d._header_parsed or d._header_ok)
            ]
            valid_narrow_freqs = [
                p.carrier_hz for p in out if p.mode_hint == "narrow" and p.header_precheck_ok
            ] + active_narrow_freqs
            narrow_busy = bool(valid_narrow_freqs) or any(
                d._active and d.enable_narrow and not d.enable_wide for d in self._detectors
            )
            filtered: list[RxBurstPacket] = []
            for p in out:
                if narrow_busy and p.mode_hint == "wide" and not p.header_precheck_ok:
                    continue
                if (
                    p.mode_hint == "narrow"
                    and not p.header_precheck_ok
                    and any(abs(f - p.carrier_hz) > 1.0 for f in valid_narrow_freqs)
                ):
                    continue
                filtered.append(p)
            out = filtered
        return out


# ---------------------------------------------------------------------------
# 1. In-Memory Simulated HF RF Channel Hub (Watterson + QRN + CFO + Dynamic SNR)
# ---------------------------------------------------------------------------


@dataclass
class HFChannelConditions:
    """Mutable live HF propagation conditions for SimHFChannelHub."""

    channel_name: str = "awgn"  # 'awgn', 'quiet', 'moderate', 'disturbed', 'nvis'
    snr_db: float = 20.0
    cfo_hz: float = -12.5
    sro_ppm: float = 15.0
    qrn_enabled: bool = False
    qrn_A: float = 0.01
    qrn_gamma: float = 0.005
    tr_turnaround_sec: float = 0.0
    drop_next_n: int = 0


class SimHFChannelHub:
    """Shared half-duplex HF channel connecting 2+ SimRigBackend stations in memory."""

    def __init__(self, conditions: HFChannelConditions | None = None, seed: int = 2800) -> None:
        self.conditions = conditions or HFChannelConditions()
        self.rng = np.random.default_rng(seed)
        self._stations: dict[str, "SimRigBackend"] = {}
        self._lock = threading.Lock()
        self.total_bursts: int = 0
        self.total_airtime_sec: float = 0.0
        self.on_burst_hook: Callable[[str, HFChannelConditions, int], None] | None = None

    def register(self, callsign: str) -> "SimRigBackend":
        backend = SimRigBackend(self, callsign)
        with self._lock:
            self._stations[callsign] = backend
        return backend

    def broadcast(self, sender: str, baseband_iq: np.ndarray) -> None:
        with self._lock:
            self.total_bursts += 1
            burst_idx = self.total_bursts
            self.total_airtime_sec += len(baseband_iq) / float(BASEBAND_FS_HZ)
            if self.on_burst_hook is not None:
                self.on_burst_hook(sender, self.conditions, burst_idx)
            cond = HFChannelConditions(**self.conditions.__dict__)
            if self.conditions.drop_next_n > 0:
                self.conditions.drop_next_n -= 1
                return
            peers = [st for cs, st in self._stations.items() if cs != sender]

        if cond.tr_turnaround_sec > 0:
            time.sleep(cond.tr_turnaround_sec)

        lead = int(self.rng.integers(1200, 3200))
        tail = int(self.rng.integers(800, 2000))
        sig = np.concatenate([np.zeros(lead, dtype=np.complex128), baseband_iq, np.zeros(tail, dtype=np.complex128)])

        ch_spec = CHANNEL_PRESETS.get(cond.channel_name, CHANNEL_PRESETS["awgn"])
        if ch_spec.name != "awgn":
            sig = apply_watterson_channel(sig, BASEBAND_FS_HZ, ch_spec, self.rng).y

        if abs(cond.cfo_hz) > 1e-6 or abs(cond.sro_ppm) > 1e-6:
            sig = apply_cfo_and_sro(sig, cfo_hz=cond.cfo_hz, sro_ppm=cond.sro_ppm, fs_hz=BASEBAND_FS_HZ)

        sigma2 = pep_noise_variance_per_sample(cond.snr_db, fs_hz=BASEBAND_FS_HZ, ref_noise_bw_hz=2500.0)
        qrn_cfg = QRNConfig(name="sim", enabled=cond.qrn_enabled, overlap_a=cond.qrn_A, gamma=cond.qrn_gamma)
        noise, _ = generate_noise(len(sig), sigma2, qrn_cfg, self.rng)
        rx_bb = sig + noise

        pkt = RxBurstPacket(samples=rx_bb, is_baseband=True, fs_hz=BASEBAND_FS_HZ, timestamp=time.monotonic())
        for st in peers:
            st._rx_q.put(pkt)


class SimRigBackend(BaseRigBackend):
    """Virtual half-duplex transceiver attached to a SimHFChannelHub."""

    def __init__(self, hub: SimHFChannelHub, callsign: str) -> None:
        self.hub = hub
        self.callsign = callsign
        self._rx_q: queue.Queue[RxBurstPacket] = queue.Queue()
        self.forced_rx_active: bool = False
        self.forced_burst_active: bool = False
        # Where the simulated burst sits as `(center_hz, narrow)`; None = unknown (overlaps every session).
        self.forced_burst_span: tuple[float, bool] | None = None
        self.simulated_cat_freq_hz: float | None = None
        self.cw_id_count: int = 0
        self.last_cw_audio: np.ndarray | None = None
        self._narrow_slots_hz: list[float] = []

    def get_narrow_slots_hz(self) -> list[float]:
        return list(self._narrow_slots_hz)

    def set_narrow_slots_hz(self, slots_hz: list[float] | tuple[float, ...]) -> list[float] | None:
        self._narrow_slots_hz = list(MultiSlotBurstDetector._sanitize_slots(slots_hz))
        return list(self._narrow_slots_hz)

    def is_channel_busy(self) -> bool:
        return bool(self.forced_rx_active)

    def is_burst_active(self) -> bool:
        return bool(self.forced_burst_active)

    def is_burst_active_near(self, carrier_hz: float, narrow: bool) -> bool:
        if not self.forced_burst_active:
            return False
        if self.forced_burst_span is None:
            return True
        hz, n = self.forced_burst_span
        return burst_overlaps_session(hz, n, carrier_hz, narrow)

    def is_rx_active(self) -> bool:
        return bool(self.forced_rx_active or self.forced_burst_active)

    def has_live_cat_freq(self) -> bool:
        return self.simulated_cat_freq_hz is not None and self.simulated_cat_freq_hz > 0

    def get_dial_freq_hz(self) -> float | None:
        if self.simulated_cat_freq_hz is not None and self.simulated_cat_freq_hz > 0:
            return self.simulated_cat_freq_hz
        return self._manual_freq_hz

    def set_dial_freq_hz(self, freq_hz: float) -> tuple[bool, str]:
        f = float(freq_hz)
        if not math.isfinite(f) or f < 100_000.0 or f > 1_500_000_000.0:
            return False, f"Frequency {freq_hz} Hz is outside valid 0.1-1500 MHz range"
        if self.simulated_cat_freq_hz is not None and self.simulated_cat_freq_hz > 0:
            self.simulated_cat_freq_hz = f
            return True, "cat"
        self._manual_freq_hz = f
        return True, "manual"

    def transmit(self, baseband_iq: np.ndarray, usb_audio: np.ndarray) -> None:
        if not self._begin_simple_tx():
            return
        self.hub.broadcast(self.callsign, baseband_iq)

    def transmit_cw(self, usb_audio: np.ndarray) -> bool:
        if not self._begin_simple_tx():
            return False
        self.cw_id_count += 1
        self.last_cw_audio = np.asarray(usb_audio, dtype=np.float64).copy()
        return True

    def receive(self, timeout_sec: float = 0.25) -> RxBurstPacket | None:
        try:
            return self._rx_q.get(timeout=timeout_sec)
        except queue.Empty:
            return None


# ---------------------------------------------------------------------------
# 2. Local / LAN UDP Burst Audio Backend (Two Live Daemon Processes)
# ---------------------------------------------------------------------------


class UdpAudioBackend(BaseRigBackend):
    """Framing 48 kHz mono s16le burst audio over UDP for live two-daemon testing."""

    # Keep each datagram below macOS's default net.inet.udp.maxdgram (9216 bytes).
    _CHUNK_BYTES = 8192

    def __init__(self, bind_host: str, bind_port: int, peer_host: str, peer_port: int) -> None:
        self.peer = (peer_host, peer_port)
        self._sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self._sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        for opt in (socket.SO_RCVBUF, socket.SO_SNDBUF):
            try:
                self._sock.setsockopt(socket.SOL_SOCKET, opt, 2 * 1024 * 1024)
            except OSError:
                pass
        self._sock.bind((bind_host, bind_port))
        self._sock.settimeout(0.2)
        self._rx_q: queue.Queue[RxBurstPacket] = queue.Queue()
        self._closed = False
        self._tx_id = 0
        self.cw_id_count: int = 0
        self.last_cw_audio: np.ndarray | None = None
        # Multi-slot RX is not supported here (single-carrier 1500 Hz only, like Rust's UdpAudioBackend):
        # the base class's get_narrow_slots_hz() -> [] / set_narrow_slots_hz() -> None apply.
        self._rx_thread = threading.Thread(target=self._rx_loop, daemon=True)
        self._rx_thread.start()

    def transmit(self, baseband_iq: np.ndarray, usb_audio: np.ndarray) -> None:
        if not self._begin_simple_tx():
            return
        if self.on_audio_tap is not None:
            try:
                self.on_audio_tap(usb_audio, True)
            except Exception:
                pass
        pcm = np.clip(np.round(usb_audio * 32767.0), -32768, 32767).astype("<i2").tobytes()
        self._tx_id = (self._tx_id + 1) & 0xFFFF
        chunks = [pcm[i : i + self._CHUNK_BYTES] for i in range(0, len(pcm), self._CHUNK_BYTES)]
        total = len(chunks)
        for idx, ch in enumerate(chunks):
            pkt = struct.pack(">HHH", self._tx_id, idx, total) + ch
            self._sock.sendto(pkt, self.peer)
            # Match ohf-rig's UdpAudioBackend pacing so unpaced >256 KiB bursts never overflow
            # OS default UDP receive buffers (e.g. Linux 212 KiB rmem_max, Windows 64 KiB).
            if total > 2 and idx % 2 == 1 and idx + 1 < total:
                time.sleep(0.001)

    def transmit_cw(self, usb_audio: np.ndarray) -> bool:
        if not self._begin_simple_tx():
            return False
        arr = np.asarray(usb_audio, dtype=np.float64)
        if self.on_audio_tap is not None:
            try:
                self.on_audio_tap(arr, True)
            except Exception:
                pass
        self.cw_id_count += 1
        self.last_cw_audio = arr.copy()
        return True

    def _rx_loop(self) -> None:
        assemblies: dict[int, dict[int, bytes]] = {}
        totals: dict[int, int] = {}
        while not self._closed:
            try:
                data, _ = self._sock.recvfrom(65535)
            except socket.timeout:
                continue
            except OSError:
                break
            if len(data) < 6:
                continue
            msg_id, idx, total = struct.unpack_from(">HHH", data, 0)
            body = data[6:]
            assemblies.setdefault(msg_id, {})[idx] = body
            totals[msg_id] = total
            if len(assemblies[msg_id]) == total:
                pcm = b"".join(assemblies[msg_id][i] for i in range(total))
                del assemblies[msg_id]
                del totals[msg_id]
                samples = np.frombuffer(pcm, dtype="<i2").astype(np.float64) / 32768.0
                if self.on_audio_tap is not None:
                    try:
                        self.on_audio_tap(samples, False)
                    except Exception:
                        pass
                pad = np.zeros(int(0.15 * AUDIO_FS_HZ), dtype=np.float64)
                full = np.concatenate([pad, samples, pad])
                self._rx_q.put(RxBurstPacket(samples=full, is_baseband=False, fs_hz=AUDIO_FS_HZ, timestamp=time.monotonic()))

    def receive(self, timeout_sec: float = 0.25) -> RxBurstPacket | None:
        try:
            return self._rx_q.get(timeout=timeout_sec)
        except queue.Empty:
            return None

    def close(self) -> None:
        self._closed = True
        try:
            self._sock.close()
        except OSError:
            pass


# ---------------------------------------------------------------------------
# 3. Universal PTT Drivers (Windows, Linux, macOS)
# ---------------------------------------------------------------------------


class BasePttDriver:
    #: True for drivers that can read the dial over CAT (rigctld, FLRIG, CI-V).
    supports_cat: bool = False

    def set_ptt(self, on: bool) -> bool:
        return True

    def get_dial_freq_hz(self) -> float | None:
        """Query transceiver dial frequency in Hz via CAT, or None if unsupported."""
        return None

    def set_dial_freq_hz(self, freq_hz: float) -> bool:
        """Set transceiver dial frequency in Hz via CAT. Returns True on success."""
        return False

    def rig_info(self) -> tuple[int | None, str | None]:
        """(Hamlib model number, model name) of the rig behind CAT, when the driver can tell."""
        return (None, None)

    def close(self) -> None:
        pass


class PttWatchdog(BasePttDriver):
    """Independent hardware-style TX Time-Out Timer (TOT) wrapping any BasePttDriver.

    Runs its own dedicated monitor thread completely independent of audio playback
    (`sd.play` / `paplay`) and the Layer 2 engine:
      - If PTT remains keyed longer than `max_tx_sec`, invokes `on_timeout()` (e.g. `sd.stop()`)
        and immediately forces `inner.set_ptt(False)` under a lock.
      - Registers an `atexit` hook so unexpected process termination attempts `PTT OFF`.
    """

    def __init__(
        self,
        inner: BasePttDriver,
        max_tx_sec: float = 25.0,
        on_timeout: Callable[[], None] | None = None,
    ) -> None:
        self.inner = inner
        self.max_tx_sec = max(0.2, float(max_tx_sec))
        self.on_timeout = on_timeout
        self._lock = threading.Lock()
        self._tx_started_at: float | None = None
        self._closed = False
        self.trip_count: int = 0
        self._thread = threading.Thread(target=self._watch_loop, name="ohf-ptt-watchdog", daemon=True)
        self._thread.start()
        atexit.register(self._atexit_unkey)

    def _atexit_unkey(self) -> None:
        if not self._closed:
            try:
                self.set_ptt(False)
            except Exception:
                pass

    def _watch_loop(self) -> None:
        while not self._closed:
            time.sleep(0.05)
            tripped = False
            with self._lock:
                if self._tx_started_at is not None and (time.monotonic() - self._tx_started_at) >= self.max_tx_sec:
                    tripped = True
                    self._tx_started_at = None
                    self.trip_count += 1
                    try:
                        if self.on_timeout is not None:
                            self.on_timeout()
                    except Exception:
                        pass
                    try:
                        self.inner.set_ptt(False)
                    except Exception:
                        pass
            if tripped:
                print(
                    f"[WATCHDOG] TX exceeded {self.max_tx_sec:.1f}s limit — FORCED PTT OFF! (trips={self.trip_count})",
                    flush=True,
                )

    def set_ptt(self, on: bool) -> bool:
        with self._lock:
            if on:
                self._tx_started_at = time.monotonic()
                try:
                    return self.inner.set_ptt(True)
                except Exception:
                    self._tx_started_at = None
                    try:
                        self.inner.set_ptt(False)
                    except Exception:
                        pass
                    raise
            else:
                self._tx_started_at = None
                return self.inner.set_ptt(False)

    def get_dial_freq_hz(self) -> float | None:
        # Check keyed state under the lock, but do the (possibly slow) CAT read outside it so a
        # stalled rigctld/FLRIG poll can never delay set_ptt(), abort_tx() or the TOT loop.
        # Drivers that share one port between PTT and polling serialize their own I/O.
        with self._lock:
            if self._tx_started_at is not None:
                return None
        return self.inner.get_dial_freq_hz()

    def set_dial_freq_hz(self, freq_hz: float) -> bool:
        # Never QSY while PTT is keyed (prevents hot-switching relays/PA).
        with self._lock:
            if self._tx_started_at is not None:
                return False
        return bool(self.inner.set_dial_freq_hz(freq_hz))

    @property
    def supports_cat(self) -> bool:  # type: ignore[override]
        return bool(getattr(self.inner, "supports_cat", False))

    def rig_info(self) -> tuple[int | None, str | None]:
        return self.inner.rig_info()

    def close(self) -> None:
        self._closed = True
        with self._lock:
            was_keyed = self._tx_started_at is not None
            self._tx_started_at = None
            if was_keyed:
                try:
                    self.inner.set_ptt(False)
                except Exception:
                    pass
            self.inner.close()


class VoxPtt(BasePttDriver):
    """No-op PTT driver for VOX / SignaLink USB / DATA-VOX interfaces."""


class RigctldError(Exception):
    """rigctld answered a command with a non-zero `RPRT` code."""


_RPRT_LINE = re.compile(rb"(?:^|\n)RPRT (-?\d+)\r?\n")


def _set_tcp_nodelay(sock: socket.socket) -> None:
    try:
        sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    except OSError:
        pass


class RigctldPtt(BasePttDriver):
    """Hamlib rigctld TCP PTT driver (`T 1` / `T 0`, 250+ rigs across Windows/Linux/macOS).

    PTT uses a fresh short-lived connection per command, so keying never waits on a
    dial poll. Dial reads use one persistent connection in rigctld's extended
    response mode (`+f`), and on each (re)connect the driver asks rigctld which
    Hamlib model it is driving (`+\\dump_caps`) so the UI can flag the Dummy rig.
    """

    supports_cat = True

    def __init__(self, host: str = "127.0.0.1", port: int = 4532, timeout: float = 1.5) -> None:
        self.host = host
        self.port = int(port)
        self.timeout = float(timeout)
        self._poll_lock = threading.Lock()
        self._poll_sock: socket.socket | None = None
        self._poll_buf = b""
        self._rig_model: int | None = None
        self._rig_name: str | None = None
        self._possibly_keyed: bool = False

    def set_ptt(self, on: bool) -> bool:
        if on:
            self._possibly_keyed = True
            with socket.create_connection((self.host, self.port), timeout=self.timeout) as s:
                _set_tcp_nodelay(s)
                s.sendall(b"T 1\n")
                resp = s.recv(128)
                ok = b"RPRT 0" in resp
                if not ok:
                    self._possibly_keyed = False
                return ok

        attempts = 3 if self._possibly_keyed else 1
        last_err: OSError | None = None
        for attempt in range(attempts):
            try:
                with socket.create_connection((self.host, self.port), timeout=self.timeout) as s:
                    _set_tcp_nodelay(s)
                    s.sendall(b"T 0\n")
                    resp = s.recv(128)
                    if b"RPRT 0" in resp:
                        self._possibly_keyed = False
                        return True
            except OSError as exc:
                last_err = exc
            if attempt + 1 < attempts:
                time.sleep(0.05)
        if last_err is not None:
            raise last_err
        return False

    def _close_poll(self) -> None:
        if self._poll_sock is not None:
            try:
                self._poll_sock.close()
            except OSError:
                pass
        self._poll_sock = None
        self._poll_buf = b""

    def _extended(self, cmd: bytes) -> list[str]:
        """Send one extended-mode command on the poll socket and return its reply lines (minus `RPRT`)."""
        assert self._poll_sock is not None
        self._poll_sock.sendall(b"+" + cmd + b"\n")
        while True:
            m = _RPRT_LINE.search(self._poll_buf)
            if m:
                block = self._poll_buf[: m.start()].decode("ascii", errors="replace")
                self._poll_buf = self._poll_buf[m.end() :]
                if m.group(1) != b"0":
                    raise RigctldError(f"rigctld returned RPRT {m.group(1).decode()} for {cmd!r}")
                return [line for line in block.splitlines() if line.strip()]
            chunk = self._poll_sock.recv(4096)
            if not chunk:
                raise OSError("rigctld closed the connection")
            self._poll_buf += chunk
            if len(self._poll_buf) > 262144:
                raise OSError("rigctld reply too long")

    def _connect_poll(self) -> None:
        self._poll_sock = socket.create_connection((self.host, self.port), timeout=self.timeout)
        _set_tcp_nodelay(self._poll_sock)
        self._poll_buf = b""
        self._rig_model, self._rig_name = None, None
        try:
            self._rig_model, self._rig_name = parse_rigctld_caps(self._extended(b"\\dump_caps"))
        except RigctldError:
            pass  # very old rigctld without dump_caps: keep polling, model unknown

    def get_dial_freq_hz(self) -> float | None:
        if not self._poll_lock.acquire(timeout=self.timeout):
            return None
        try:
            for attempt in range(2):
                try:
                    if self._poll_sock is None:
                        self._connect_poll()
                    for line in self._extended(b"f"):
                        key, _, val = line.partition(":")
                        if key.strip().lower() == "frequency":
                            hz = float(val.strip())
                            return hz if hz > 0 else None
                    return None
                except (OSError, ValueError, RigctldError):
                    self._close_poll()
                    if attempt == 0:
                        continue
            self._rig_model, self._rig_name = None, None
            return None
        finally:
            self._poll_lock.release()

    def set_dial_freq_hz(self, freq_hz: float) -> bool:
        """Set VFO dial frequency via Hamlib rigctld (`+F <hz>`)."""
        hz_int = int(round(float(freq_hz)))
        if hz_int < 100_000 or hz_int > 1_500_000_000:
            return False
        if not self._poll_lock.acquire(timeout=self.timeout):
            return False
        try:
            cmd = f"F {hz_int}".encode("ascii")
            for attempt in range(2):
                try:
                    if self._poll_sock is None:
                        self._connect_poll()
                    self._extended(cmd)
                    return True
                except (OSError, ValueError, RigctldError):
                    self._close_poll()
                    if attempt == 0:
                        continue
            return False
        finally:
            self._poll_lock.release()

    def rig_info(self) -> tuple[int | None, str | None]:
        return (self._rig_model, self._rig_name)

    def close(self) -> None:
        if self._possibly_keyed:
            try:
                self.set_ptt(False)
            except OSError:
                pass
        with self._poll_lock:
            self._close_poll()


def parse_rigctld_caps(lines: list[str]) -> tuple[int | None, str | None]:
    """Pull (model number, "Mfg Model") out of rigctld `dump_caps` lines."""
    model: int | None = None
    name = mfg = ""
    for line in lines:
        key, _, val = line.partition(":")
        key, val = key.strip().lower(), val.strip()
        if key == "caps dump for model":
            try:
                model = int(val)
            except ValueError:
                model = None
        elif key == "model name":
            name = val
        elif key == "mfg name":
            mfg = val
    label = " ".join(part for part in (mfg, name) if part) or None
    return (model, label)


#: Hamlib's built-in test rigs: 1 = Dummy, 6 = Dummy without VFO. Neither is a real radio.
HAMLIB_DUMMY_MODELS = frozenset({1, 6})


#: BUSY sensitivity presets. Normal = upstream defaults. Low raises the three detection
#: thresholds and asks for more persistent hops, so slow band-noise swells and static
#: crashes are less likely to hold TX. Offsets are dB added on top of the preset.
BUSY_SENSITIVITY_PRESETS: dict[str, dict[str, float]] = {
    "normal": {"offset_db": 0.0, "votes_needed": 5, "votes_window": 7},
    "low": {"offset_db": 3.0, "votes_needed": 7, "votes_window": 9},
}


def busy_sensitivity_settings(preset: str, extra_offset_db: float = 0.0) -> dict[str, float]:
    base = BUSY_SENSITIVITY_PRESETS.get((preset or "normal").strip().lower(), BUSY_SENSITIVITY_PRESETS["normal"])
    extra = float(extra_offset_db)
    if not math.isfinite(extra):
        extra = 0.0  # inf/NaN would disable (or poison) the BUSY thresholds
    return {
        "offset_db": float(base["offset_db"]) + extra,
        "votes_needed": int(base["votes_needed"]),
        "votes_window": int(base["votes_window"]),
    }


def busy_sensitivity_summary(preset: str, settings: dict[str, float]) -> str:
    """Startup log line for a non-default BUSY sensitivity (the offset always carries its sign)."""
    return (
        f"BUSY sensitivity {preset}: thresholds {settings['offset_db']:+.1f} dB, "
        f"{int(settings['votes_needed'])}-of-{int(settings['votes_window'])} hop persistence"
    )


def busy_levels(backend: Any) -> dict[str, Any]:
    """Detector levels and thresholds behind the channel-busy decision, for logs and status."""
    det = getattr(getattr(backend, "_detector", None), "busy_detector", None)
    if det is None:
        return {}

    def r(v: Any) -> float | None:
        return None if v is None else round(float(v), 1)

    return {
        "in_band_dbfs": r(getattr(det, "last_total_db", None)),
        "floor_dbfs": r(getattr(det, "noise_floor_db", None)),
        "tonal_db": r(getattr(det, "last_tonal_db", None)),
        "peak_db": r(getattr(det, "last_peak_db", None)),
        "wideband_thresh_db": r(getattr(det, "wideband_thresh_db", None)),
        "tonal_thresh_db": r(getattr(det, "tonal_thresh_db", None)),
        "startup_tonal_thresh_db": r(getattr(det, "startup_tonal_thresh_db", None)),
        "peak_thresh_db": r(getattr(det, "peak_thresh_db", None)),
        "branch": getattr(det, "last_branch", ""),
        "branch_margins_db": dict(getattr(det, "last_branch_margins", {}) or {}),
        "votes": f"{sum(getattr(det, '_votes', []))}/{getattr(det, 'votes_window', 7)}",
        "votes_needed": getattr(det, "votes_needed", 5),
        **(det.adaptive_levels() if hasattr(det, "adaptive_levels") else {}),
        # fix11 test aids: this hop's decision inputs (signed margins), and those of the hop that asserted BUSY
        # and of the last hot hop before it cleared (a busy_change snapshot is taken a little after the change).
        "inputs": dict(getattr(det, "last_inputs", {}) or {}),
        "assert_inputs": dict(getattr(det, "last_assert_inputs", {}) or {}),
        "release_inputs": dict(getattr(det, "last_release_inputs", {}) or {}),
    }


def format_busy_levels(levels: dict[str, Any]) -> str:
    """One-line summary of `busy_levels()` for the Logs pane."""
    if not levels:
        return ""

    def f(v: Any) -> str:
        return "n/a" if v is None else f"{v:.1f}"

    return (
        f" (in-band {f(levels.get('in_band_dbfs'))} dBFS, floor {f(levels.get('floor_dbfs'))} dBFS, "
        f"tonal +{f(levels.get('tonal_db'))} dB, peak +{f(levels.get('peak_db'))} dB; thresholds wideband +{f(levels.get('wideband_thresh_db'))} dB, "
        f"tonal +{f(levels.get('tonal_thresh_db'))} dB, peak +{f(levels.get('peak_thresh_db'))} dB)"
        + (
            "; branch "
            + str(levels.get("branch"))
            + " "
            + ", ".join(f"{k} {v:+.1f} dB" for k, v in (levels.get("branch_margins_db") or {}).items())
            if levels.get("branch")
            else ""
        )
        + (f"; votes {levels.get('votes')} (need {levels.get('votes_needed')})" if levels.get("votes") else "")
        + (
            f"; learned noise baseline tonal +{f(levels.get('tonal_learned_db'))} dB, "
            f"peak +{f(levels.get('peak_learned_db'))} dB"
            if levels.get("adapt_ready")
            else ("; thresholds still learning (fixed)" if levels.get("adaptive") else "")
        )
        + (
            f"; slow {f(levels.get('slow_contrast_db'))}/{f(levels.get('slow_thresh_db'))} dB, crest {f(levels.get('crest_db'))} dB"
            + ("" if not levels.get("band") else f", band {levels.get('band')}")
            if levels.get("slow_thresh_db") is not None
            else ""
        )
        + (
            f"; tripped by {(levels.get('assert_inputs') or {}).get('branch') or '?'}"
            if levels.get("assert_inputs")
            else ""
        )
    )


class CatPoller:
    """Light, rate-limited dial-frequency poll shared by the live audio backends.

    Reads the dial about once a second, never while transmitting, backs off (up to
    `max_backoff_sec`) while CAT keeps failing, and reports CAT offline after
    `offline_after` failures in a row so the UI never shows a stale VFO.
    """

    def __init__(
        self,
        ptt: BasePttDriver,
        interval_sec: float = 1.0,
        max_backoff_sec: float = 8.0,
        offline_after: int = 2,
        clock: Callable[[], float] = time.monotonic,
    ) -> None:
        self.ptt = ptt
        self.interval_sec = float(interval_sec)
        self.max_backoff_sec = float(max_backoff_sec)
        self.offline_after = max(1, int(offline_after))
        self._clock = clock
        self._lock = threading.Lock()
        self._freq_hz: float | None = None
        self._fails = 0
        self._next_poll = 0.0

    def refresh(self, tx_active: bool) -> float | None:
        if tx_active or not self._lock.acquire(blocking=False):
            return self._freq_hz
        try:
            now = self._clock()
            if now < self._next_poll:
                return self._freq_hz
            cat_f = self.ptt.get_dial_freq_hz()
            if cat_f is not None and cat_f > 0:
                self._freq_hz = float(cat_f)
                self._fails = 0
                self._next_poll = now + self.interval_sec
            else:
                self._fails += 1
                if self._fails >= self.offline_after:
                    self._freq_hz = None
                backoff = self.interval_sec * (2 ** min(self._fails - 1, 6))
                self._next_poll = now + min(self.max_backoff_sec, backoff)
            return self._freq_hz
        finally:
            self._lock.release()

    def set_freq(self, freq_hz: float, tx_active: bool) -> bool:
        """Command CAT QSY and immediately update the cached frequency on success."""
        if tx_active or not getattr(self.ptt, "supports_cat", False):
            return False
        with self._lock:
            ok = bool(self.ptt.set_dial_freq_hz(float(freq_hz)))
            if ok:
                now = self._clock()
                self._freq_hz = float(freq_hz)
                self._fails = 0
                # Confirm actual rig VFO shortly after QSY.
                self._next_poll = now + min(0.25, self.interval_sec)
            return ok

    def status(self) -> dict[str, Any]:
        if not getattr(self.ptt, "supports_cat", False):
            return {"cat_live": None, "cat_rig_model": None, "cat_rig_name": None}
        live = self._freq_hz is not None
        # Report the rig's identity only while CAT is answering: CI-V and Kenwood derive the name from
        # settings, which says nothing when the radio is off (same rule as the Rust CatPoller).
        model, name = self.ptt.rig_info() if live else (None, None)
        return {"cat_live": live, "cat_rig_model": model, "cat_rig_name": name}


# Give up on FLRIG `rig.get_xcvr` after this many failed calls (matches ohf-rig FLRIG_XCVR_MAX_TRIES).
FLRIG_XCVR_MAX_TRIES = 3

# Default CI-V addresses -> rig label for telemetry (matches ohf-rig `civ_addr_rig_name`).
_CIV_ADDR_RIG_NAMES = {
    0x94: "Icom IC-7300",
    0xA4: "Icom IC-705",
    0x98: "Icom IC-7610",
    0x88: "Icom IC-7100",
    0x70: "Icom IC-7000",
    0x76: "Icom IC-7200",
    0x7A: "Icom IC-7600",
    0x8E: "Icom IC-7850/7851",
    0x96: "Icom IC-R8600",
    0xA2: "Icom IC-9700",
}


def civ_addr_rig_name(rig_addr: int) -> str:
    name = _CIV_ADDR_RIG_NAMES.get(rig_addr)
    return f"{name} (CI-V 0x{rig_addr:02X})" if name else f"Icom CI-V (0x{rig_addr:02X})"


class FlrigPtt(BasePttDriver):
    """FLRIG XML-RPC PTT driver (default http://127.0.0.1:12345, zero external deps)."""

    supports_cat = True

    def __init__(self, host: str = "127.0.0.1", port: int = 12345) -> None:
        self.url = f"http://{host}:{int(port)}/"
        self._proxy = xmlrpc.client.ServerProxy(self.url, allow_none=True)
        # Separate connection for dial polling so a poll never shares a connection with PTT.
        self._poll_proxy = xmlrpc.client.ServerProxy(self.url, allow_none=True)
        self._possibly_keyed: bool = False
        self._rig_name: str | None = None
        self._rig_probed = False  # rig.get_xcvr answered (or was given up on) since the link came up
        self._rig_probe_failures = 0

    @staticmethod
    def _xcvr_name(value: Any) -> str | None:
        """Transceiver name from a `rig.get_xcvr` result: None for a non-string, empty or numeric value."""
        if not isinstance(value, str):
            return None
        name = value.strip()
        if not name or name.isdigit():
            return None
        return name

    def _probe_rig_name_once(self) -> None:
        if self._rig_probed:
            return
        try:
            self._rig_name = self._xcvr_name(self._poll_proxy.rig.get_xcvr())
            self._rig_probed = True
        except xmlrpc.client.Fault:
            # Older FLRIG without get_xcvr: an answer all the same.
            self._rig_name = None
            self._rig_probed = True
        except Exception:
            self._rig_probe_failures += 1
            if self._rig_probe_failures >= FLRIG_XCVR_MAX_TRIES:
                self._rig_probed = True

    def rig_info(self) -> tuple[int | None, str | None]:
        return (None, self._rig_name)

    def set_ptt(self, on: bool) -> bool:
        if on:
            self._possibly_keyed = True
            self._proxy.rig.set_ptt(1)
            return True
        attempts = 3 if self._possibly_keyed else 1
        last_err: Exception | None = None
        for attempt in range(attempts):
            try:
                self._proxy.rig.set_ptt(0)
                self._possibly_keyed = False
                return True
            except Exception as exc:
                last_err = exc
                if attempt + 1 < attempts:
                    time.sleep(0.05)
        if last_err is not None:
            raise last_err
        return False

    def get_dial_freq_hz(self) -> float | None:
        try:
            val = float(self._poll_proxy.rig.get_vfo())
        except Exception:
            # Ask for the rig name again once FLRIG answers (the operator may have switched rigs).
            self._rig_probed = False
            self._rig_probe_failures = 0
            return None
        if not (math.isfinite(val) and val > 0):
            return None
        self._probe_rig_name_once()
        return val

    def set_dial_freq_hz(self, freq_hz: float) -> bool:
        """Set VFO frequency via FLRIG XML-RPC `rig.set_vfo`."""
        f = float(round(float(freq_hz)))
        if not math.isfinite(f) or f < 100_000.0 or f > 1_500_000_000.0:
            return False
        try:
            self._poll_proxy.rig.set_vfo(f)
            return True
        except Exception:
            return False

    def close(self) -> None:
        if self._possibly_keyed:
            try:
                self.set_ptt(False)
            except Exception:
                pass


def _open_serial_lines_low(serial_mod: Any, port: str, baud: int, timeout: float | None = None) -> Any:
    """Open a pyserial port with DTR and RTS low from the start.

    `serial.Serial(port=...)` opens at once and raises both lines until they are cleared afterwards, which keys any
    radio set to transmit on them (Icom USB SEND = DTR/RTS, Digirig, SCU-17). Setting them on an unopened port makes
    pyserial apply them as part of opening. On Linux the kernel still raises the lines for a moment at open; CivPtt
    clears them immediately, and the operator guide says to set the radio's USB SEND to OFF when using CI-V PTT.
    """
    ser = serial_mod.Serial()
    ser.port = port
    ser.baudrate = baud
    ser.timeout = timeout
    ser.rtscts = False
    ser.dsrdtr = False
    ser.dtr = False
    ser.rts = False
    ser.open()
    return ser


class SerialPtt(BasePttDriver):
    """Cross-platform hardware RTS or DTR serial-pin PTT via `pyserial` (Digirig, SCU-17, COMx)."""

    def __init__(self, port: str, line: str = "rts") -> None:
        try:
            import serial  # type: ignore[import-not-found]
        except ImportError as exc:
            raise RuntimeError("Serial RTS/DTR PTT requires `pyserial` (`pip install pyserial`).") from exc
        self.line = line.lower()
        if self.line not in ("rts", "dtr"):
            raise ValueError(f"Serial PTT line must be 'rts' or 'dtr', got {line!r}")
        self._ser = _open_serial_lines_low(serial, port, 9600)

    def set_ptt(self, on: bool) -> bool:
        if self.line == "rts":
            self._ser.rts = bool(on)
        else:
            self._ser.dtr = bool(on)
        return True

    def close(self) -> None:
        try:
            self.set_ptt(False)
        finally:
            self._ser.close()


class CivPtt(BasePttDriver):
    """Cross-platform Icom CI-V PTT driver (pure-stdlib Linux `termios`, or `pyserial` on Windows/macOS).

    Safety guarantees:
      - Always uses non-blocking `select()` + `VMIN=0/VTIME=1` so `set_ptt()` can NEVER hang waiting for ACK.
      - Clears DTR & RTS immediately on open so Icom `USB SEND = DTR/RTS` never accidentally holds TX.
      - Retries PTT-OFF up to 3 times if no CI-V `0xFB` ACK arrives within 150 ms.
    """

    supports_cat = True

    def __init__(self, port: str, baud: int = 19200, rig_addr: int = 0x94, pc_addr: int = 0xE0) -> None:
        self.port = port
        self.baud = int(baud)
        self.rig_addr = rig_addr
        self.pc_addr = pc_addr
        self._fd: int | None = None
        # PTT and the dial poll share the CI-V port; never interleave their frames.
        self._io_lock = threading.Lock()
        self._ser: Any = None

        if _HAS_TERMIOS:
            assert termios is not None and fcntl is not None
            self._fd = os.open(port, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
            attrs = termios.tcgetattr(self._fd)
            bconst = getattr(termios, f"B{self.baud}")
            attrs[0] = 0
            attrs[1] = 0
            attrs[2] = termios.CS8 | termios.CREAD | termios.CLOCAL
            attrs[3] = 0
            attrs[4] = bconst
            attrs[5] = bconst
            attrs[6][termios.VMIN] = 0
            attrs[6][termios.VTIME] = 1
            termios.tcsetattr(self._fd, termios.TCSANOW, attrs)
            # Explicitly de-assert DTR & RTS so Icom USB-SEND=DTR/RTS cannot accidentally hold TX!
            try:
                TIOCMBIC = getattr(termios, "TIOCMBIC", 0x5417)
                TIOCM_DTR = getattr(termios, "TIOCM_DTR", 0x002)
                TIOCM_RTS = getattr(termios, "TIOCM_RTS", 0x004)
                fcntl.ioctl(self._fd, TIOCMBIC, struct.pack("I", TIOCM_DTR | TIOCM_RTS))
            except OSError:
                pass
        else:
            try:
                import serial  # type: ignore[import-not-found]
            except ImportError as exc:
                raise RuntimeError("Icom CI-V on Windows/macOS requires `pyserial` (`pip install pyserial`).") from exc
            self._ser = _open_serial_lines_low(serial, port, self.baud, timeout=0.05)

    def _send_civ_once(self, frame: bytes, ack: bytes, timeout_sec: float = 0.25) -> bool:
        if self._fd is not None and termios is not None:
            termios.tcflush(self._fd, termios.TCIFLUSH)
            os.write(self._fd, frame)
            deadline = time.monotonic() + timeout_sec
            buf = bytearray()
            while time.monotonic() < deadline:
                rem = max(0.0, deadline - time.monotonic())
                rlist, _, _ = select.select([self._fd], [], [], min(0.02, rem))
                if not rlist:
                    continue
                try:
                    chunk = os.read(self._fd, 64)
                    if chunk:
                        buf.extend(chunk)
                        if ack in buf:
                            return True
                except BlockingIOError:
                    continue
            return False

        assert self._ser is not None
        self._ser.reset_input_buffer()
        self._ser.write(frame)
        deadline = time.monotonic() + timeout_sec
        buf = bytearray()
        while time.monotonic() < deadline:
            chunk = self._ser.read(64)
            if chunk:
                buf.extend(chunk)
                if ack in buf:
                    return True
        return False

    def set_ptt(self, on: bool) -> bool:
        frame = bytes([0xFE, 0xFE, self.rig_addr, self.pc_addr, 0x1C, 0x00, 0x01 if on else 0x00, 0xFD])
        ack = bytes([0xFE, 0xFE, self.pc_addr, self.rig_addr, 0xFB, 0xFD])
        attempts = 1 if on else 3
        for _ in range(attempts):
            with self._io_lock:
                ok = self._send_civ_once(frame, ack, timeout_sec=0.25 if on else 0.15)
            if ok:
                return True
            if not on:
                time.sleep(0.03)
        return False

    def get_dial_freq_hz(self) -> float | None:
        """Query Icom operating frequency via CI-V command 0x03 (5-byte LSB-first BCD)."""
        with self._io_lock:
            return self._get_dial_freq_hz_locked()

    def set_dial_freq_hz(self, freq_hz: float) -> bool:
        """Set Icom operating frequency via CI-V command 0x05 (5-byte LSB-first BCD)."""
        try:
            bcd = encode_civ_bcd_freq(freq_hz)
        except ValueError:
            return False
        frame = bytes([0xFE, 0xFE, self.rig_addr, self.pc_addr, 0x05]) + bcd + bytes([0xFD])
        ack = bytes([0xFE, 0xFE, self.pc_addr, self.rig_addr, 0xFB, 0xFD])
        with self._io_lock:
            if self._fd is None and self._ser is None:
                return False
            return self._send_civ_once(frame, ack, timeout_sec=0.35)

    def _get_dial_freq_hz_locked(self) -> float | None:
        req = bytes([0xFE, 0xFE, self.rig_addr, self.pc_addr, 0x03, 0xFD])
        prefix = bytes([0xFE, 0xFE, self.pc_addr, self.rig_addr, 0x03])
        buf = bytearray()
        deadline = time.monotonic() + 0.2
        try:
            if self._fd is not None:
                while True:
                    rlist, _, _ = select.select([self._fd], [], [], 0.0)
                    if not rlist:
                        break
                    try:
                        if not os.read(self._fd, 256):
                            break
                    except BlockingIOError:
                        break
                os.write(self._fd, req)
                while time.monotonic() < deadline:
                    rem = max(0.0, deadline - time.monotonic())
                    rlist, _, _ = select.select([self._fd], [], [], min(0.02, rem))
                    if not rlist:
                        continue
                    try:
                        chunk = os.read(self._fd, 64)
                        if chunk:
                            buf.extend(chunk)
                            idx = buf.find(prefix)
                            if idx >= 0 and len(buf) >= idx + 11 and buf[idx + 10] == 0xFD:
                                bcd = buf[idx + 5 : idx + 10]
                                hz = 0
                                mul = 1
                                for byte in bcd:
                                    lo = byte & 0x0F
                                    hi = (byte >> 4) & 0x0F
                                    hz += lo * mul + hi * (mul * 10)
                                    mul *= 100
                                return float(hz) if hz > 0 else None
                    except BlockingIOError:
                        continue
            elif self._ser is not None:
                self._ser.reset_input_buffer()
                self._ser.write(req)
                while time.monotonic() < deadline:
                    chunk = self._ser.read(64)
                    if chunk:
                        buf.extend(chunk)
                        idx = buf.find(prefix)
                        if idx >= 0 and len(buf) >= idx + 11 and buf[idx + 10] == 0xFD:
                            bcd = buf[idx + 5 : idx + 10]
                            hz = 0
                            mul = 1
                            for byte in bcd:
                                lo = byte & 0x0F
                                hi = (byte >> 4) & 0x0F
                                hz += lo * mul + hi * (mul * 10)
                                mul *= 100
                            return float(hz) if hz > 0 else None
        except Exception:
            return None
        return None

    def rig_info(self) -> tuple[int | None, str | None]:
        return (None, civ_addr_rig_name(self.rig_addr))

    def close(self) -> None:
        try:
            self.set_ptt(False)
        finally:
            # A dial poll may still be using the handle; close it only while holding the I/O lock.
            with self._io_lock:
                if self._fd is not None:
                    os.close(self._fd)
                    self._fd = None
                if self._ser is not None:
                    self._ser.close()
                    self._ser = None


def encode_civ_bcd_freq(freq_hz: float) -> bytes:
    """Encode frequency in Hz into Icom CI-V 5-byte LSB-first BCD (1 Hz..9,999,999,999 Hz)."""
    hz = int(round(float(freq_hz)))
    if hz < 100_000 or hz > 1_500_000_000:
        raise ValueError(f"CI-V frequency out of range: {freq_hz}")
    out = bytearray(5)
    rem = hz
    for i in range(5):
        lo = rem % 10
        rem //= 10
        hi = rem % 10
        rem //= 10
        out[i] = (hi << 4) | lo
    return bytes(out)


def format_kenwood_fa_set(freq_hz: float) -> bytes:
    """Format a Kenwood/Flex/Elecraft `FA00014115000;` VFO-A set command."""
    hz = int(round(float(freq_hz)))
    if hz < 100_000 or hz > 1_500_000_000:
        raise ValueError(f"Kenwood FA frequency out of range: {freq_hz}")
    return f"FA{hz:011d};".encode("ascii")


def parse_kenwood_fa_response(text: str) -> float | None:
    """Parse a Kenwood/Flex/Elecraft `FA00014115000;` response and return frequency in Hz."""
    idx = text.rfind("FA")
    while idx >= 0:
        end = text.find(";", idx + 2)
        if end > idx + 2:
            digits = text[idx + 2 : end].strip()
            if digits.isdigit():
                val = float(int(digits))
                if val > 0.0:
                    return val
        idx = text.rfind("FA", 0, idx)
    return None


class KenwoodCatPtt(BasePttDriver):
    """Direct Kenwood / Flex SmartSDR / Elecraft serial CAT driver (`FA;`, `TX;`, `RX;`).

    Optionally supports a separate serial port or RTS/DTR line for hardware PTT
    (e.g., Flex SmartSDR CAT on one virtual COM port + RTS PTT on another).
    """

    supports_cat = True

    def __init__(
        self,
        port: str,
        baud: int = 38400,
        ptt_mode: str = "cat",
        ptt_port: str = "",
    ) -> None:
        try:
            import serial  # type: ignore[import-not-found]
        except ImportError as exc:
            raise RuntimeError("Kenwood/Flex CAT requires `pyserial` (`pip install pyserial`).") from exc
        self.port = port
        self.baud = int(baud)
        self.ptt_mode = (ptt_mode or "cat").strip().lower()
        if self.ptt_mode not in ("cat", "rts", "dtr"):
            raise ValueError(f"Kenwood PTT mode must be 'cat', 'rts', or 'dtr', got {ptt_mode!r}")
        self.ptt_port = ptt_port.strip()
        self._ser = _open_serial_lines_low(serial, port, self.baud, timeout=0.08)
        self._ptt_ser: Any = None
        if self.ptt_mode in ("rts", "dtr") and self.ptt_port and self.ptt_port != self.port:
            self._ptt_ser = _open_serial_lines_low(serial, self.ptt_port, 9600, timeout=0.05)
        # The dial poll (CatPoller) and PTT share one serial port; never interleave their bytes.
        self._io_lock = threading.Lock()

    def rig_info(self) -> tuple[int | None, str | None]:
        return (None, f"Kenwood/Flex CAT ({self.port})")

    def _set_ptt_line(self, on: bool) -> bool:
        """RTS/DTR PTT. On a dedicated PTT port nothing else uses the handle. When PTT shares the CAT
        port, the line write goes under `_io_lock` so it can't race a concurrent `FA;` poll or close()."""
        attr = self.ptt_mode  # "rts" or "dtr"
        ptt_ser = self._ptt_ser
        if ptt_ser is not None:
            setattr(ptt_ser, attr, bool(on))
            return True
        with self._io_lock:
            ser = self._ser
            if ser is None:
                return False
            setattr(ser, attr, bool(on))
        return True

    def set_ptt(self, on: bool) -> bool:
        if self.ptt_mode in ("rts", "dtr"):
            return self._set_ptt_line(on)
        cmd = b"TX;" if on else b"RX;"
        attempts = 1 if on else 2
        for _ in range(attempts):
            try:
                with self._io_lock:
                    self._ser.write(cmd)
                    self._ser.flush()
                if on:
                    return True
                time.sleep(0.02)
            except Exception:
                if on:
                    return False
        return True

    def get_dial_freq_hz(self) -> float | None:
        """Query VFO-A dial frequency in Hz via Kenwood/Flex/Elecraft `FA;`."""
        try:
            with self._io_lock:
                if self._ser is None:
                    return None
                self._ser.reset_input_buffer()
                self._ser.write(b"FA;")
                self._ser.flush()
                deadline = time.monotonic() + 0.25
                buf = bytearray()
                while time.monotonic() < deadline:
                    chunk = self._ser.read(64)
                    if chunk:
                        buf.extend(chunk)
                        text = buf.decode("ascii", errors="ignore")
                        hz = parse_kenwood_fa_response(text)
                        if hz is not None:
                            return hz
        except Exception:
            return None
        return None

    def set_dial_freq_hz(self, freq_hz: float) -> bool:
        """Set VFO-A dial frequency in Hz via Kenwood/Flex/Elecraft `FA00014115000;`."""
        try:
            cmd = format_kenwood_fa_set(freq_hz)
        except ValueError:
            return False
        try:
            with self._io_lock:
                if self._ser is None:
                    return False
                self._ser.reset_input_buffer()
                self._ser.write(cmd)
                self._ser.flush()
            return True
        except Exception:
            return False

    def close(self) -> None:
        try:
            self.set_ptt(False)
        finally:
            if self._ptt_ser is not None:
                try:
                    self._ptt_ser.rts = False
                    self._ptt_ser.dtr = False
                    self._ptt_ser.close()
                except Exception:
                    pass
                self._ptt_ser = None
            with self._io_lock:
                if self._ser is not None:
                    try:
                        self._ser.rts = False
                        self._ser.dtr = False
                        self._ser.close()
                    except Exception:
                        pass
                    self._ser = None


# ---------------------------------------------------------------------------
# 4. Cross-Platform Live Audio Backend (PortAudio via `python-sounddevice`)
# ---------------------------------------------------------------------------


def list_sounddevice_devices() -> list[dict[str, Any]]:
    """Return available PortAudio input/output audio devices (Windows/Linux/macOS)."""
    try:
        import sounddevice as sd  # type: ignore[import-not-found]
    except ImportError as exc:
        raise RuntimeError("`python-sounddevice` is required (`pip install sounddevice`).") from exc
    devs = sd.query_devices()
    hostapis = [str(h.get("name", "")) for h in sd.query_hostapis()]
    out: list[dict[str, Any]] = []
    for idx, d in enumerate(devs):
        h = int(d.get("hostapi", -1))
        out.append(
            {
                "index": idx,
                "name": str(d["name"]),
                "hostapi": hostapis[h] if 0 <= h < len(hostapis) else "",
                "max_in": int(d["max_input_channels"]),
                "max_out": int(d["max_output_channels"]),
                "default_sr": float(d["default_samplerate"]),
            }
        )
    return out


# RX backlog (in 50 ms blocks) at which idle preamble scans are shed so capture catches up (#36).
_RX_SHED_BLOCKS_SOUNDDEVICE = 12  # _raw_rx_q holds 256 blocks; 12 = ~600 ms of latency
_RX_SHED_BLOCKS_PIPEWIRE = 8  # the parecord pipe holds ~13 blocks (64 KiB); beyond that the backlog hides in the server


class _RxHealthMixin:
    """RX audio-path health counters (#36) shared by the live audio backends.

    Real-time producers (the PortAudio callback, the parecord capture loop) only bump integer counters.
    Warnings go to stdout and `on_audio_warning` (the JSONL field logger: a lock plus write and flush)
    from the RX worker thread in `_report_rx_health_events()`, aggregated and rate-limited, so warning
    I/O can never stall real-time capture and turn one dropped block into a cascade.
    """

    _RX_EVENT_MIN_GAP_SEC: dict[str, float] = {"audio_overflow": 1.0, "rx_queue_overflow": 1.0, "rx_scans_shed": 5.0}
    _RX_SHED_RECENT_WINDOW_SEC: float = 30.0

    def _clip_probe_feed(self, blk: np.ndarray) -> None:
        """Called with `_level_lock` held: keep raw RX blocks (up to 2 s) while a probe is running."""
        buf = getattr(self, "_clip_probe_buf", None)
        if buf is not None and self._clip_probe_len < int(2 * AUDIO_FS_HZ):
            buf.append(blk.copy())
            self._clip_probe_len += len(blk)

    def probe_rx_audio(self, duration_sec: float = 0.5) -> dict[str, Any] | None:
        with self._level_lock:
            self._clip_probe_buf = []
            self._clip_probe_len = 0
        try:
            lv = self.probe_rx_level(duration_sec)  # type: ignore[attr-defined]
        finally:
            with self._level_lock:
                blocks = self._clip_probe_buf or []
                self._clip_probe_buf = None
        if lv is None:
            return None
        samples = np.concatenate(blocks) if blocks else np.zeros(0)
        rail = detect_upstream_rail_clipping(samples) if len(samples) >= RAIL_CLIP_MIN_SAMPLES else None
        return {"peak": lv[0], "rms": lv[1], "rail_clip": rail}

    def _init_rx_health(self) -> None:
        self.input_overflows: int = 0
        self.rx_queue_drops: int = 0
        self.rx_scans_shed: int = 0
        self._rx_backlog_blocks: int = 0
        self._last_overflow_status: str = ""
        self._shed_times: deque[float] = deque()
        self._rx_reported: dict[str, int] = {k: 0 for k in self._RX_EVENT_MIN_GAP_SEC}
        self._rx_reported_mono: dict[str, float] = {k: 0.0 for k in self._RX_EVENT_MIN_GAP_SEC}
        self._rx_report_lock = threading.Lock()
        self._clip_probe_buf: list[np.ndarray] | None = None
        self._clip_probe_len = 0
        if not hasattr(self, "on_audio_warning"):
            self.on_audio_warning: Callable[[str, dict[str, Any]], None] | None = None

    def _note_rx_backlog(self, depth_blocks: int, shed_at_blocks: int) -> bool:
        """Record the RX backlog; True when idle scans should be shed so capture can catch up."""
        self._rx_backlog_blocks = int(depth_blocks)
        if depth_blocks < shed_at_blocks:
            return False
        self.rx_scans_shed += 1
        now_m = time.monotonic()
        cutoff = now_m - self._RX_SHED_RECENT_WINDOW_SEC
        with self._rx_report_lock:
            while self._shed_times and self._shed_times[0] < cutoff:
                self._shed_times.popleft()
            self._shed_times.append(now_m)
        if self.rx_scans_shed == 1 or (self.rx_scans_shed % 100 == 0):
            print(
                f"[ohf-rx] Backpressure: shedding idle preamble scans to drain RX backlog "
                f"(depth={depth_blocks} x 50 ms, total_shed={self.rx_scans_shed})",
                flush=True,
            )
        return True

    def _rx_scans_shed_recent_now(self) -> int:
        """Number of 50 ms RX blocks shed in the last `_RX_SHED_RECENT_WINDOW_SEC` seconds."""
        times = getattr(self, "_shed_times", None)
        if not times:
            return 0
        cutoff = time.monotonic() - self._RX_SHED_RECENT_WINDOW_SEC
        lock = getattr(self, "_rx_report_lock", None)
        if lock is not None:
            with lock:
                while times and times[0] < cutoff:
                    times.popleft()
                return len(times)
        while times and times[0] < cutoff:
            times.popleft()
        return len(times)

    def _rx_backlog_now(self) -> int:
        return int(getattr(self, "_rx_backlog_blocks", 0))

    def _report_rx_health_events(self) -> None:
        """Emit pending overflow/drop/shed warnings. Call from the RX worker thread, never from audio callbacks."""
        now = time.monotonic()
        on_warn = getattr(self, "on_audio_warning", None)
        with self._rx_report_lock:
            for kind, count in (
                ("audio_overflow", int(self.input_overflows)),
                ("rx_queue_overflow", int(self.rx_queue_drops)),
                ("rx_scans_shed", int(self.rx_scans_shed)),
            ):
                prev = self._rx_reported[kind]
                if count == prev:
                    continue
                if prev != 0 and (now - self._rx_reported_mono[kind]) < self._RX_EVENT_MIN_GAP_SEC[kind]:
                    continue
                self._rx_reported[kind] = count
                self._rx_reported_mono[kind] = now
                if kind == "audio_overflow" and (prev == 0 or count // 20 != prev // 20):
                    print(f"[ohf-rx] WARNING: audio input overflow (count={count}, status={self._last_overflow_status})", flush=True)
                elif kind == "rx_queue_overflow" and (prev == 0 or count // 20 != prev // 20):
                    print(
                        f"[ohf-rx] WARNING: RX audio backlog overflow — lost 50 ms audio block(s) (count={count})! "
                        "CPU cannot keep up with RX scanning.",
                        flush=True,
                    )
                if on_warn is None:
                    continue
                info: dict[str, Any] = {"count": count, "new": count - prev, "backlog_blocks": self._rx_backlog_now()}
                if kind == "audio_overflow":
                    info["status"] = self._last_overflow_status
                try:
                    on_warn(kind, info)
                except Exception:
                    pass

    def rx_health(self) -> dict[str, Any]:
        """RX audio/CPU buffering health for LINK_STATUS (drops, queued 50 ms blocks, shed 50 ms blocks)."""
        # getattr: some tests build backends via __new__() without running __init__
        return {
            "rx_audio_drops": int(getattr(self, "input_overflows", 0) + getattr(self, "rx_queue_drops", 0)),
            "rx_queue_depth": self._rx_backlog_now(),
            "rx_scans_shed": int(getattr(self, "rx_scans_shed", 0)),
            "rx_scans_shed_recent": self._rx_scans_shed_recent_now(),
        }


class SoundDeviceBackend(_RxHealthMixin, BaseRigBackend):
    """Cross-platform live 48 kHz audio backend (Windows WASAPI/MME, Linux ALSA/PipeWire, macOS CoreAudio)."""

    def __init__(
        self,
        input_device: int | str | None = None,
        output_device: int | str | None = None,
        ptt: BasePttDriver | None = None,
        ptt_lead_ms: float = 120.0,
        ptt_tail_ms: float = 120.0,
        tx_gain: float = 1.0,
        tx_timeout_sec: float = 25.0,
        narrow_slots_hz: tuple[float, ...] | list[float] | None = None,
        manual_freq_hz: float | None = None,
        busy_sensitivity: dict[str, float] | None = None,
    ) -> None:
        try:
            import sounddevice as sd  # type: ignore[import-not-found]
        except ImportError as exc:
            raise RuntimeError("SoundDeviceBackend requires `sounddevice` (`pip install sounddevice`).") from exc
        self._sd = sd
        self.input_device = input_device
        self.output_device = output_device
        raw_ptt = ptt or VoxPtt()
        self._out_stream: Any = None
        self._tx_active = threading.Event()
        self._tx_abort = threading.Event()
        self._tx_lock = threading.Lock()

        def _on_wd_timeout() -> None:
            # #38: never call PortAudio's global sd.stop() or cross-thread stream.abort() while an
            # explicit OutputStream is active — on Windows DirectSound, cross-thread sd.stop() while
            # another thread waits on playback can deadlock transmit() and freeze RX + the waterfall.
            # Setting _tx_abort wakes the owning TX thread immediately (<1 ms) to stop/close cleanly.
            self._tx_abort.set()
            if getattr(self, "_out_stream", None) is None:
                try:
                    sd.stop()
                except Exception:
                    pass

        self.ptt: BasePttDriver = (
            raw_ptt if isinstance(raw_ptt, PttWatchdog) else PttWatchdog(raw_ptt, max_tx_sec=tx_timeout_sec, on_timeout=_on_wd_timeout)
        )
        self.ptt_lead_ms = float(ptt_lead_ms)
        self.ptt_tail_ms = float(ptt_tail_ms)
        self.tx_gain = max(0.05, min(1.0, float(tx_gain))) if math.isfinite(float(tx_gain)) else 1.0
        self._manual_freq_hz = float(manual_freq_hz) if (manual_freq_hz and manual_freq_hz > 0) else None
        self._cat = CatPoller(self.ptt)

        self._closed = False
        self._raw_rx_q: queue.Queue[np.ndarray] = queue.Queue(maxsize=256)
        self._rx_q: queue.Queue[RxBurstPacket] = queue.Queue(maxsize=32)
        self._detector: StreamingBurstDetector | MultiSlotBurstDetector = MultiSlotBurstDetector(
            fs_audio=AUDIO_FS_HZ,
            narrow_slots_hz=narrow_slots_hz,
            scan_interval_sec=0.35 if narrow_slots_hz else 0.25,
            busy_sensitivity=busy_sensitivity,
        )
        self._level_lock = threading.Lock()
        self._recent_peaks: list[float] = []
        self._recent_rms: list[float] = []
        self.on_audio_warning: Callable[[str, dict[str, Any]], None] | None = None
        self._init_rx_health()

        block_samples = int(0.05 * AUDIO_FS_HZ)  # 50 ms blocks
        try:
            self._in_stream = sd.InputStream(
                device=self.input_device,
                samplerate=int(AUDIO_FS_HZ),
                channels=1,
                dtype="float32",
                blocksize=block_samples,
                callback=self._audio_callback,
            )
            self._in_stream.start()
        except Exception:
            self.ptt.close()
            raise
        self._proc_thread = threading.Thread(target=self._detector_loop, name="ohf-sd-rx", daemon=True)
        self._proc_thread.start()

    def _audio_callback(self, indata: np.ndarray, _frames: int, _time_info: Any, _status: Any) -> None:
        # Real-time PortAudio thread: only count problems here; the RX thread reports them (#36).
        if _status and getattr(_status, "input_overflow", False):
            self.input_overflows += 1
            self._last_overflow_status = str(_status)
        if self._tx_active.is_set() or self._closed:
            return
        blk = indata[:, 0].astype(np.float64, copy=True)
        if self.on_audio_tap is not None:
            try:
                self.on_audio_tap(blk, False)
            except Exception:
                pass
        pk = float(np.max(np.abs(blk))) if len(blk) else 0.0
        rm = float(np.sqrt(np.mean(blk ** 2))) if len(blk) else 0.0
        with self._level_lock:
            self._recent_peaks.append(pk)
            self._recent_rms.append(rm)
            if len(self._recent_peaks) > 12:
                self._recent_peaks.pop(0)
                self._recent_rms.pop(0)
            self._clip_probe_feed(blk)
        try:
            self._raw_rx_q.put_nowait(blk)
        except queue.Full:
            self.rx_queue_drops += 1

    def _rx_backlog_now(self) -> int:
        q = getattr(self, "_raw_rx_q", None)
        return int(q.qsize()) if q is not None else 0

    def probe_rx_level(self, duration_sec: float = 0.5) -> tuple[float, float] | None:
        time.sleep(max(0.15, float(duration_sec)))
        with self._level_lock:
            if not self._recent_peaks:
                return 0.0, 0.0
            return max(self._recent_peaks), float(np.mean(self._recent_rms))

    def _detector_loop(self) -> None:
        while not self._closed:
            self._report_rx_health_events()
            try:
                blk = self._raw_rx_q.get(timeout=0.1)
            except queue.Empty:
                continue
            if self._tx_active.is_set():
                self._detector.reset()
                continue
            # Backpressure (#36): if the RX audio backlog exceeds ~600 ms (12 x 50 ms blocks), shed heavy
            # idle preamble FFT scans while still appending every audio sample and completing any active
            # burst capture, so _raw_rx_q never overflows.
            shed = self._note_rx_backlog(self._raw_rx_q.qsize(), _RX_SHED_BLOCKS_SOUNDDEVICE)
            try:
                for pkt in self._detector.push(blk, skip_idle_scan=shed):
                    try:
                        self._rx_q.put_nowait(pkt)
                    except queue.Full:
                        pass
            except Exception as exc:
                print(f"[ohf-rx] Detector error (recovered): {exc}", flush=True)
                self._detector.reset()

    def is_channel_busy(self) -> bool:
        return bool(self._detector.is_channel_busy)

    def notify_peer_frame_decoded(self) -> None:
        self._detector.clear_busy_hang()

    def rx_turnaround_guard_sec(self) -> float:
        return 0.38

    def post_sack_yield_sec(self) -> float:
        return 1.8

    def is_burst_active(self) -> bool:
        return bool(self._detector._active)

    def is_burst_active_near(self, carrier_hz: float, narrow: bool) -> bool:
        return any(burst_overlaps_session(hz, n, carrier_hz, narrow) for hz, n in self._detector.active_burst_spans())

    def is_rx_active(self) -> bool:
        return bool(self._detector._active or self._detector.is_channel_busy)

    def get_narrow_slots_hz(self) -> list[float]:
        if isinstance(self._detector, MultiSlotBurstDetector):
            return list(self._detector.narrow_slots_hz)
        return []

    def set_narrow_slots_hz(self, slots_hz: list[float] | tuple[float, ...]) -> list[float] | None:
        if isinstance(self._detector, MultiSlotBurstDetector):
            return self._detector.set_narrow_slots(slots_hz)
        return None

    def _refresh_cat_freq(self) -> float | None:
        # About 1 Hz, skipped while keyed; drops a stale VFO after two failed reads.
        return self._cat.refresh(self._tx_active.is_set())

    def cat_status(self) -> dict[str, Any]:
        return self._cat.status()

    def has_live_cat_freq(self) -> bool:
        return self._refresh_cat_freq() is not None

    def get_dial_freq_hz(self) -> float | None:
        cat_f = self._refresh_cat_freq()
        return cat_f if cat_f is not None else self._manual_freq_hz

    def set_dial_freq_hz(self, freq_hz: float) -> tuple[bool, str]:
        f = float(freq_hz)
        if not math.isfinite(f) or f < 100_000.0 or f > 1_500_000_000.0:
            return False, f"Frequency {freq_hz} Hz is outside valid 0.1-1500 MHz range"
        if self._tx_active.is_set():
            return False, "Cannot QSY while transmitting"
        if getattr(self.ptt, "supports_cat", False):
            if self._cat.set_freq(f, self._tx_active.is_set()):
                return True, "cat"
            return False, "CAT QSY failed (check transceiver CAT connection)"
        self._manual_freq_hz = f
        return True, "manual"

    def is_tx_active(self) -> bool:
        return bool(self._tx_active.is_set())

    def _get_tx_lock(self) -> threading.Lock:
        lock = getattr(self, "_tx_lock", None)
        if lock is None:
            lock = threading.Lock()
            self._tx_lock = lock
        return lock

    def abort_tx(self) -> None:
        """Operator TX Hold / calibration stop: halt playback now and drop PTT."""
        self._last_tx_aborted = True
        with self._get_tx_lock():
            self._tx_abort.set()
            st = getattr(self, "_out_stream", None)
            try:
                # #38: when an explicit OutputStream is active, setting _tx_abort halts audio in the
                # callback and wakes the owning TX thread to close the stream cleanly (avoiding
                # Windows DirectSound cross-thread sd.stop()/stream.abort() deadlocks).
                if st is None:
                    self._sd.stop()
            finally:
                try:
                    self.ptt.set_ptt(False)
                except Exception:
                    pass

    def test_ptt(self, duration_ms: int = 500) -> bool:
        if self._tx_active.is_set() or getattr(self, "_tx_inhibited_flag", False) or getattr(self, "_closed", False) or getattr(self, "_tx_stopped", False):
            return False
        dur = max(0.1, min(1.0, float(duration_ms) / 1000.0))
        self._tx_abort.clear()
        self._tx_active.set()
        ptt_attempted = False
        try:
            with self._get_tx_lock():
                if self._tx_abort.is_set() or getattr(self, "_tx_inhibited_flag", False) or getattr(self, "_closed", False) or getattr(self, "_tx_stopped", False):
                    return False
                ptt_attempted = True
                keyed = bool(self.ptt.set_ptt(True))
            if keyed:
                self._tx_abort.wait(dur)
            return keyed and not self._tx_abort.is_set()
        finally:
            try:
                if ptt_attempted:
                    self.ptt.set_ptt(False)
            except Exception:
                pass
            self._tx_active.clear()

    def transmit(self, baseband_iq: np.ndarray, usb_audio: np.ndarray) -> None:
        with self._get_tx_lock():
            self._tx_active.set()
            # A Stop/close that landed just before this call must not be wiped: keep its abort.
            if getattr(self, "_tx_stopped", False):
                self._tx_abort.set()
                self._last_tx_aborted = True
            else:
                self._tx_abort.clear()
                self._last_tx_aborted = False
        wd_before = int(getattr(self.ptt, "trip_count", 0))
        ptt_attempted = False
        self._last_tx_keyed = False
        try:
            self._detector.reset()
            # Pad 100 ms leading + 250 ms trailing silence into the playback buffer so PipeWire/PortAudio/USB-CODEC
            # output buffers completely flush the final payload symbols BEFORE PTT unkeys!
            lead_pad = np.zeros(int(0.10 * AUDIO_FS_HZ), dtype=np.float32)
            tail_pad = np.zeros(int(0.25 * AUDIO_FS_HZ), dtype=np.float32)
            out = np.concatenate([lead_pad, np.clip(usb_audio * self.tx_gain, -0.99, 0.99).astype(np.float32), tail_pad])
            with self._get_tx_lock():
                if self._tx_abort.is_set() or getattr(self, "_tx_inhibited_flag", False) or getattr(self, "_closed", False) or getattr(self, "_tx_stopped", False):
                    self._last_tx_aborted = True
                    return
                ptt_attempted = True
                self._last_tx_keyed = True
                self.ptt.set_ptt(True)
            if self.ptt_lead_ms > 0:
                self._tx_abort.wait(self.ptt_lead_ms / 1000.0)
            if not self._tx_abort.is_set():
                # beta.2 TX meter pacing: tap the padded buffer once PTT is keyed, right before playback.
                if self.on_audio_tap is not None:
                    try:
                        self.on_audio_tap(out, True)
                    except Exception:
                        pass
            # Start playback under the TX lock. Prefer an explicit OutputStream + bounded wait (#38)
            # over global sd.play()/sd.wait(), because cross-thread sd.stop() on Windows DirectSound
            # can deadlock sd.wait() forever and leave _tx_active stuck True (freezing RX + waterfall).
            out_stream_cls = getattr(self._sd, "OutputStream", None)
            if out_stream_cls is not None and not self._tx_abort.is_set():
                callback_stop = getattr(self._sd, "CallbackStop", StopIteration)
                done_ev = threading.Event()
                pos_box = [0]
                n_out = int(out.size)

                def _tx_cb(outdata: np.ndarray, frames: int, _time_info: Any, _status: Any) -> None:
                    if self._tx_abort.is_set() or getattr(self, "_closed", False):
                        outdata.fill(0.0)
                        done_ev.set()
                        raise callback_stop()
                    p0 = pos_box[0]
                    if p0 >= n_out:
                        outdata.fill(0.0)
                        raise callback_stop()
                    p1 = min(n_out, p0 + frames)
                    n_copy = p1 - p0
                    outdata[:n_copy, 0] = out[p0:p1]
                    if n_copy < frames:
                        outdata[n_copy:, 0] = 0.0
                        pos_box[0] = n_out
                        raise callback_stop()
                    pos_box[0] = p1

                stream = out_stream_cls(
                    device=self.output_device,
                    samplerate=int(AUDIO_FS_HZ),
                    channels=1,
                    dtype="float32",
                    blocksize=1024,
                    callback=_tx_cb,
                    finished_callback=done_ev.set,
                )
                hard_deadline = time.monotonic() + (float(n_out) / float(AUDIO_FS_HZ)) + 3.0
                try:
                    with self._get_tx_lock():
                        if not self._tx_abort.is_set():
                            self._out_stream = stream
                            stream.start()
                        else:
                            done_ev.set()
                    while not done_ev.is_set() and not self._tx_abort.is_set():
                        rem = hard_deadline - time.monotonic()
                        if rem <= 0.0:
                            print("[ohf-tx] WARNING: TX OutputStream wait timed out; forcing clean TX recovery.", flush=True)
                            break
                        self._tx_abort.wait(min(0.05, rem))
                finally:
                    with self._get_tx_lock():
                        self._out_stream = None
                    try:
                        if self._tx_abort.is_set() or not done_ev.is_set():
                            stream.abort()
                        else:
                            stream.stop()
                    except Exception:
                        pass
                    try:
                        stream.close()
                    except Exception:
                        pass
            elif not self._tx_abort.is_set():
                # Fallback for unit-test mocks exposing sd.play()/sd.wait() without OutputStream.
                with self._get_tx_lock():
                    playing = not self._tx_abort.is_set()
                    if playing:
                        self._sd.play(out, samplerate=int(AUDIO_FS_HZ), device=self.output_device, blocking=False)
                if playing:
                    wait = getattr(self._sd, "wait", None)
                    if callable(wait):
                        wait()
            if not self._tx_abort.is_set():
                self._tx_abort.wait(max(self.ptt_tail_ms, 180.0) / 1000.0)
        finally:
            try:
                if self._tx_abort.is_set() or int(getattr(self.ptt, "trip_count", 0)) > wd_before:
                    self._last_tx_aborted = True
                if ptt_attempted:
                    try:
                        self.ptt.set_ptt(False)
                    except Exception:
                        pass
                    time.sleep(0.08)
                # Drain any stale mic chunks captured during TX before re-arming RX
                while True:
                    try:
                        self._raw_rx_q.get_nowait()
                    except queue.Empty:
                        break
                self._detector.reset()
            finally:
                self._tx_active.clear()

    def transmit_continuous(self, loop_audio: np.ndarray, *, max_sec: float = 15.0) -> dict[str, Any]:
        """Stream `loop_audio` seamlessly with live `self.tx_gain` ramping until `abort_tx()` or `max_sec`."""
        base = np.asarray(loop_audio, dtype=np.float32).reshape(-1)
        if base.size == 0:
            raise ValueError("loop_audio must not be empty")
        limit = max(0.2, min(float(max_sec), self.get_tx_timeout_sec()))
        with self._get_tx_lock():
            self._tx_active.set()
            if getattr(self, "_tx_stopped", False):
                self._tx_abort.set()
                self._last_tx_aborted = True
            else:
                self._tx_abort.clear()
                self._last_tx_aborted = False
        wd_before = int(getattr(self.ptt, "trip_count", 0))
        ptt_attempted = False
        self._last_tx_keyed = False
        t0 = time.monotonic()
        timed_out = False
        try:
            self._detector.reset()
            with self._get_tx_lock():
                if self._tx_abort.is_set() or getattr(self, "_tx_inhibited_flag", False) or getattr(self, "_closed", False) or getattr(self, "_tx_stopped", False):
                    self._last_tx_aborted = True
                    return {"keyed": False, "aborted": True, "elapsed_sec": 0.0, "timed_out": False}
                ptt_attempted = True
                self._last_tx_keyed = True
                self.ptt.set_ptt(True)
            t0 = time.monotonic()
            if self.ptt_lead_ms > 0:
                self._tx_abort.wait(self.ptt_lead_ms / 1000.0)
            out_stream_cls = getattr(self._sd, "OutputStream", None)
            if not self._tx_abort.is_set() and out_stream_cls is not None:
                callback_stop = getattr(self._sd, "CallbackStop", StopIteration)
                done_ev = threading.Event()
                state = {"pos": 0, "prev_gain": float(self.tx_gain), "lead_left": int(0.04 * AUDIO_FS_HZ), "timed_out": False}
                deadline = t0 + limit

                def _cb(outdata: np.ndarray, frames: int, _time_info: Any, _status: Any) -> None:
                    if self._tx_abort.is_set() or getattr(self, "_closed", False):
                        outdata.fill(0.0)
                        done_ev.set()
                        raise callback_stop()
                    if time.monotonic() >= deadline:
                        state["timed_out"] = True
                        outdata.fill(0.0)
                        done_ev.set()
                        raise callback_stop()
                    lead_left = int(state["lead_left"])
                    if lead_left >= frames:
                        state["lead_left"] = lead_left - frames
                        outdata.fill(0.0)
                        return
                    buf = np.empty(frames, dtype=np.float32)
                    off = 0
                    if lead_left > 0:
                        buf[:lead_left] = 0.0
                        off = lead_left
                        state["lead_left"] = 0
                    need = frames - off
                    pos = int(state["pos"])
                    if pos + need <= base.size:
                        raw = base[pos : pos + need]
                        pos = (pos + need) % base.size
                    else:
                        first = base[pos:]
                        rem = need - first.size
                        reps = (rem + base.size - 1) // base.size
                        raw = np.concatenate([first, np.tile(base, reps)[:rem]])
                        pos = rem % base.size
                    state["pos"] = pos
                    target_gain = float(self.tx_gain)
                    prev_gain = float(state["prev_gain"])
                    ramp = np.linspace(prev_gain, target_gain, need, dtype=np.float32)
                    state["prev_gain"] = target_gain
                    buf[off:] = np.clip(raw * ramp, -0.99, 0.99)
                    outdata[:, 0] = buf
                    if self.on_audio_tap is not None:
                        try:
                            self.on_audio_tap(buf.copy(), True)
                        except Exception:
                            pass

                stream = out_stream_cls(
                    device=self.output_device,
                    samplerate=int(AUDIO_FS_HZ),
                    channels=1,
                    dtype="float32",
                    blocksize=1024,
                    callback=_cb,
                    finished_callback=done_ev.set,
                )
                try:
                    with self._get_tx_lock():
                        if not self._tx_abort.is_set():
                            self._out_stream = stream
                            stream.start()
                        else:
                            done_ev.set()
                    while not done_ev.is_set() and not self._tx_abort.is_set():
                        rem = deadline - time.monotonic()
                        if rem <= 0.0:
                            state["timed_out"] = True
                            break
                        self._tx_abort.wait(min(0.05, rem))
                    timed_out = bool(state["timed_out"])
                finally:
                    with self._get_tx_lock():
                        self._out_stream = None
                    try:
                        stream.abort()
                    except Exception:
                        pass
                    try:
                        stream.close()
                    except Exception:
                        pass
            elif not self._tx_abort.is_set():
                # Minimal fallback for fake sounddevice mocks lacking OutputStream.
                block = 2048
                pos = 0
                prev_gain = float(self.tx_gain)
                deadline = t0 + limit
                while not self._tx_abort.is_set():
                    if time.monotonic() >= deadline:
                        timed_out = True
                        break
                    if pos + block <= base.size:
                        raw = base[pos : pos + block]
                        pos = (pos + block) % base.size
                    else:
                        first = base[pos:]
                        rem = block - first.size
                        reps = (rem + base.size - 1) // base.size
                        raw = np.concatenate([first, np.tile(base, reps)[:rem]])
                        pos = rem % base.size
                    target_gain = float(self.tx_gain)
                    ramp = np.linspace(prev_gain, target_gain, raw.size, dtype=np.float32)
                    prev_gain = target_gain
                    chunk = np.clip(raw * ramp, -0.99, 0.99)
                    if self.on_audio_tap is not None:
                        try:
                            self.on_audio_tap(chunk, True)
                        except Exception:
                            pass
                    with self._get_tx_lock():
                        playing = not self._tx_abort.is_set()
                        if playing:
                            self._sd.play(chunk, samplerate=int(AUDIO_FS_HZ), device=self.output_device, blocking=False)
                    if playing:
                        self._tx_abort.wait(min(block / AUDIO_FS_HZ, max(0.0, deadline - time.monotonic())))
            aborted = bool(self._tx_abort.is_set() or int(getattr(self.ptt, "trip_count", 0)) > wd_before)
            if aborted:
                self._last_tx_aborted = True
            return {
                "keyed": ptt_attempted,
                "aborted": aborted,
                "elapsed_sec": round(time.monotonic() - t0, 3),
                "timed_out": timed_out,
            }
        finally:
            try:
                if self._tx_abort.is_set() or int(getattr(self.ptt, "trip_count", 0)) > wd_before:
                    self._last_tx_aborted = True
                if ptt_attempted:
                    try:
                        self.ptt.set_ptt(False)
                    except Exception:
                        pass
                    time.sleep(0.08)
                while True:
                    try:
                        self._raw_rx_q.get_nowait()
                    except queue.Empty:
                        break
                self._detector.reset()
            finally:
                self._tx_active.clear()

    def receive(self, timeout_sec: float = 0.25) -> RxBurstPacket | None:
        try:
            return self._rx_q.get(timeout=timeout_sec)
        except queue.Empty:
            return None

    def close(self) -> None:
        self._closed = True
        self._tx_stopped = True
        self._tx_abort.set()
        if self._tx_active.is_set():
            self.abort_tx()
        try:
            self._in_stream.stop()
            self._in_stream.close()
        except Exception:
            pass
        self.ptt.close()


# ---------------------------------------------------------------------------
# 5. Linux PipeWire Audio Backend (`paplay`/`parecord`, zero pip dependencies)
# ---------------------------------------------------------------------------


def _pipe_backlog_bytes(stream: Any) -> int:
    """Bytes waiting unread in a capture pipe (Linux FIONREAD); 0 when unknown (#36 RX backlog)."""
    try:
        import fcntl
        import termios

        return max(0, int(struct.unpack("i", fcntl.ioctl(stream.fileno(), termios.FIONREAD, b"\0\0\0\0"))[0]))
    except Exception:
        return 0


def _pipe_capacity_bytes(stream: Any) -> int:
    """Kernel buffer size of a pipe (Linux F_GETPIPE_SZ); 0 when unknown."""
    try:
        import fcntl

        return int(fcntl.fcntl(stream.fileno(), getattr(fcntl, "F_GETPIPE_SZ", 1032)))
    except Exception:
        return 0


class PipeWireCivBackend(_RxHealthMixin, BaseRigBackend):
    """Zero-pip-dependency Linux PipeWire (`paplay`/`parecord`) 48 kHz mono audio + ZC preamble RX."""

    def __init__(
        self,
        sink_name: str,
        source_name: str,
        ptt: BasePttDriver | None = None,
        ptt_lead_ms: float = 120.0,
        ptt_tail_ms: float = 120.0,
        tx_gain: float = 1.0,
        tx_timeout_sec: float = 25.0,
        narrow_slots_hz: tuple[float, ...] | list[float] | None = None,
        manual_freq_hz: float | None = None,
        busy_sensitivity: dict[str, float] | None = None,
    ) -> None:
        self.sink_name = sink_name
        self.source_name = source_name
        self._play_proc: subprocess.Popen[bytes] | None = None
        self._tx_abort = threading.Event()
        raw_ptt = ptt or VoxPtt()

        def _kill_play() -> None:
            self._tx_abort.set()
            p = self._play_proc
            if p is not None and p.poll() is None:
                try:
                    p.kill()
                except OSError:
                    pass

        self.ptt: BasePttDriver = (
            raw_ptt if isinstance(raw_ptt, PttWatchdog) else PttWatchdog(raw_ptt, max_tx_sec=tx_timeout_sec, on_timeout=_kill_play)
        )
        self.ptt_lead_ms = float(ptt_lead_ms)
        self.ptt_tail_ms = float(ptt_tail_ms)
        self.tx_gain = max(0.05, min(1.0, float(tx_gain))) if math.isfinite(float(tx_gain)) else 1.0
        self._manual_freq_hz = float(manual_freq_hz) if (manual_freq_hz and manual_freq_hz > 0) else None
        self._cat = CatPoller(self.ptt)

        self._tx_active = threading.Event()
        self._tx_lock = threading.Lock()
        self._closed = False
        self._rx_q: queue.Queue[RxBurstPacket] = queue.Queue(maxsize=32)
        self._detector: StreamingBurstDetector | MultiSlotBurstDetector = MultiSlotBurstDetector(
            fs_audio=AUDIO_FS_HZ,
            narrow_slots_hz=narrow_slots_hz,
            scan_interval_sec=0.35 if narrow_slots_hz else 0.25,
            busy_sensitivity=busy_sensitivity,
        )
        self._level_lock = threading.Lock()
        self._recent_peaks: list[float] = []
        self._recent_rms: list[float] = []
        self._rec_proc: subprocess.Popen[bytes] | None = None
        self.on_audio_warning: Callable[[str, dict[str, Any]], None] | None = None
        self._init_rx_health()
        self._rx_thread = threading.Thread(target=self._rx_capture_loop, name="ohf-pw-rx", daemon=True)
        self._rx_thread.start()

    def probe_rx_level(self, duration_sec: float = 0.5) -> tuple[float, float] | None:
        time.sleep(max(0.15, float(duration_sec)))
        with self._level_lock:
            if not self._recent_peaks:
                return 0.0, 0.0
            return max(self._recent_peaks), float(np.mean(self._recent_rms))

    def is_tx_active(self) -> bool:
        return bool(self._tx_active.is_set())

    def _get_tx_lock(self) -> threading.Lock:
        lock = getattr(self, "_tx_lock", None)
        if lock is None:
            lock = threading.Lock()
            self._tx_lock = lock
        return lock

    def test_ptt(self, duration_ms: int = 500) -> bool:
        if self._tx_active.is_set() or getattr(self, "_tx_inhibited_flag", False) or getattr(self, "_closed", False) or getattr(self, "_tx_stopped", False):
            return False
        dur = max(0.1, min(1.0, float(duration_ms) / 1000.0))
        self._tx_abort.clear()
        self._tx_active.set()
        ptt_attempted = False
        try:
            with self._get_tx_lock():
                if self._tx_abort.is_set() or getattr(self, "_tx_inhibited_flag", False) or getattr(self, "_closed", False) or getattr(self, "_tx_stopped", False):
                    return False
                ptt_attempted = True
                keyed = bool(self.ptt.set_ptt(True))
            if keyed:
                self._tx_abort.wait(dur)
            return keyed and not self._tx_abort.is_set()
        finally:
            try:
                if ptt_attempted:
                    self.ptt.set_ptt(False)
            except Exception:
                pass
            self._tx_active.clear()

    def abort_tx(self) -> None:
        """Operator TX Hold: kill playback now and drop PTT (Windows uses SoundDeviceBackend)."""
        self._last_tx_aborted = True
        with self._get_tx_lock():
            self._tx_abort.set()
            proc = self._play_proc
            try:
                if proc is not None and proc.poll() is None:
                    proc.kill()
            finally:
                try:
                    self.ptt.set_ptt(False)
                except Exception:
                    pass

    def transmit(self, baseband_iq: np.ndarray, usb_audio: np.ndarray) -> None:
        with self._get_tx_lock():
            self._tx_active.set()
            # A Stop/close that landed just before this call must not be wiped: keep its abort.
            if getattr(self, "_tx_stopped", False):
                self._tx_abort.set()
                self._last_tx_aborted = True
            else:
                self._tx_abort.clear()
                self._last_tx_aborted = False
        wd_before = int(getattr(self.ptt, "trip_count", 0))
        ptt_attempted = False
        self._last_tx_keyed = False
        tmp_wav: str | None = None
        try:
            self._detector.reset()
            if self._tx_abort.is_set() or getattr(self, "_tx_inhibited_flag", False) or getattr(self, "_closed", False) or getattr(self, "_tx_stopped", False):
                self._last_tx_aborted = True
                return
            lead_pad = np.zeros(int(0.10 * AUDIO_FS_HZ), dtype=np.float64)
            tail_pad = np.zeros(int(0.25 * AUDIO_FS_HZ), dtype=np.float64)
            scaled = np.concatenate([lead_pad, np.clip(usb_audio * self.tx_gain, -0.99, 0.99), tail_pad])
            pcm = np.clip(np.round(scaled * 32767.0), -32768, 32767).astype("<i2").tobytes()
            with tempfile.NamedTemporaryFile(prefix="ohf_tx_", suffix=".wav", delete=False) as tf:
                tmp_wav = tf.name
            with wave.open(tmp_wav, "wb") as wf:
                wf.setnchannels(1)
                wf.setsampwidth(2)
                wf.setframerate(int(AUDIO_FS_HZ))
                wf.writeframes(pcm)
            with self._get_tx_lock():
                if self._tx_abort.is_set() or getattr(self, "_tx_inhibited_flag", False) or getattr(self, "_closed", False) or getattr(self, "_tx_stopped", False):
                    self._last_tx_aborted = True
                    return
                ptt_attempted = True
                self._last_tx_keyed = True
                self.ptt.set_ptt(True)
            if self.ptt_lead_ms > 0:
                self._tx_abort.wait(self.ptt_lead_ms / 1000.0)
            proc: subprocess.Popen[bytes] | None = None
            if not self._tx_abort.is_set():
                if self.on_audio_tap is not None:
                    try:
                        self.on_audio_tap(scaled, True)
                    except Exception:
                        pass
                # Same as SoundDeviceBackend: re-check the abort flag, start paplay and publish
                # `_play_proc` under the TX lock. abort_tx() takes the same lock to set the flag and kill
                # the process, so an abort either lands before this check (nothing plays) or after
                # `_play_proc` is set (it gets killed). Wait for playback outside the lock.
                with self._get_tx_lock():
                    if not self._tx_abort.is_set():
                        proc = subprocess.Popen(
                            ["paplay", "-d", self.sink_name, tmp_wav],
                            stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL,
                        )
                        self._play_proc = proc
            if proc is not None:
                try:
                    proc.wait(timeout=max(5.0, len(scaled) / AUDIO_FS_HZ + 4.0))
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                    raise
                self._play_proc = None
            if not self._tx_abort.is_set():
                self._tx_abort.wait(self.ptt_tail_ms / 1000.0)
        finally:
            try:
                self._play_proc = None
                if self._tx_abort.is_set() or int(getattr(self.ptt, "trip_count", 0)) > wd_before:
                    self._last_tx_aborted = True
                if ptt_attempted:
                    try:
                        self.ptt.set_ptt(False)
                    except Exception:
                        pass
                if tmp_wav is not None:
                    try:
                        os.unlink(tmp_wav)
                    except OSError:
                        pass
                if ptt_attempted:
                    time.sleep(0.08)
                self._detector.reset()
            finally:
                self._tx_active.clear()

    def transmit_continuous(self, loop_audio: np.ndarray, *, max_sec: float = 15.0) -> dict[str, Any]:
        """Stream `loop_audio` through raw `paplay` with live `self.tx_gain` ramping until `abort_tx()` or `max_sec`."""
        base = np.asarray(loop_audio, dtype=np.float32).reshape(-1)
        if base.size == 0:
            raise ValueError("loop_audio must not be empty")
        limit = max(0.2, min(float(max_sec), self.get_tx_timeout_sec()))
        with self._get_tx_lock():
            self._tx_active.set()
            if getattr(self, "_tx_stopped", False):
                self._tx_abort.set()
                self._last_tx_aborted = True
            else:
                self._tx_abort.clear()
                self._last_tx_aborted = False
        wd_before = int(getattr(self.ptt, "trip_count", 0))
        ptt_attempted = False
        self._last_tx_keyed = False
        t0 = time.monotonic()
        timed_out = False
        proc: subprocess.Popen[bytes] | None = None
        try:
            self._detector.reset()
            with self._get_tx_lock():
                if self._tx_abort.is_set() or getattr(self, "_tx_inhibited_flag", False) or getattr(self, "_closed", False) or getattr(self, "_tx_stopped", False):
                    self._last_tx_aborted = True
                    return {"keyed": False, "aborted": True, "elapsed_sec": 0.0, "timed_out": False}
                ptt_attempted = True
                self._last_tx_keyed = True
                self.ptt.set_ptt(True)
            t0 = time.monotonic()
            if self.ptt_lead_ms > 0:
                self._tx_abort.wait(self.ptt_lead_ms / 1000.0)
            with self._get_tx_lock():
                if not self._tx_abort.is_set():
                    proc = subprocess.Popen(
                        [
                            "paplay",
                            "--raw",
                            f"--rate={int(AUDIO_FS_HZ)}",
                            "--channels=1",
                            "--format=float32le",
                            "--latency-msec=40",
                            "-d",
                            self.sink_name,
                        ],
                        stdin=subprocess.PIPE,
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                    )
                    self._play_proc = proc
            if proc is not None and proc.stdin is not None:
                block = 1024
                pos = 0
                prev_gain = float(self.tx_gain)
                deadline = t0 + limit
                stream_t0 = time.monotonic()
                written_samples = 0
                try:
                    while not self._tx_abort.is_set():
                        if time.monotonic() >= deadline:
                            timed_out = True
                            break
                        if pos + block <= base.size:
                            raw = base[pos : pos + block]
                            pos = (pos + block) % base.size
                        else:
                            first = base[pos:]
                            rem = block - first.size
                            reps = (rem + base.size - 1) // base.size
                            raw = np.concatenate([first, np.tile(base, reps)[:rem]])
                            pos = rem % base.size
                        target_gain = float(self.tx_gain)
                        ramp = np.linspace(prev_gain, target_gain, raw.size, dtype=np.float32)
                        prev_gain = target_gain
                        chunk = np.clip(raw * ramp, -0.99, 0.99).astype("<f4")
                        try:
                            proc.stdin.write(chunk.tobytes())
                            proc.stdin.flush()
                        except (BrokenPipeError, OSError):
                            break
                        written_samples += chunk.size
                        if self.on_audio_tap is not None:
                            try:
                                self.on_audio_tap(chunk.copy(), True)
                            except Exception:
                                pass
                        target_t = stream_t0 + (written_samples / AUDIO_FS_HZ)
                        sleep_s = min(target_t - time.monotonic(), deadline - time.monotonic())
                        if sleep_s > 0.001:
                            self._tx_abort.wait(sleep_s)
                finally:
                    try:
                        proc.stdin.close()
                    except Exception:
                        pass
                    if proc.poll() is None:
                        try:
                            proc.kill()
                        except OSError:
                            pass
                    try:
                        proc.wait(timeout=1.5)
                    except Exception:
                        pass
                    with self._get_tx_lock():
                        if self._play_proc is proc:
                            self._play_proc = None
            aborted = bool(self._tx_abort.is_set() or int(getattr(self.ptt, "trip_count", 0)) > wd_before)
            if aborted:
                self._last_tx_aborted = True
            return {
                "keyed": ptt_attempted,
                "aborted": aborted,
                "elapsed_sec": round(time.monotonic() - t0, 3),
                "timed_out": timed_out,
            }
        finally:
            try:
                if self._tx_abort.is_set() or int(getattr(self.ptt, "trip_count", 0)) > wd_before:
                    self._last_tx_aborted = True
                if ptt_attempted:
                    try:
                        self.ptt.set_ptt(False)
                    except Exception:
                        pass
                    time.sleep(0.08)
                self._detector.reset()
            finally:
                self._tx_active.clear()

    def _rx_capture_loop(self) -> None:
        block_samples = int(0.05 * AUDIO_FS_HZ)
        block_bytes = block_samples * 2
        try:
            self._rec_proc = subprocess.Popen(
                [
                    "parecord",
                    f"--device={self.source_name}",
                    "--raw",
                    "--format=s16le",
                    f"--rate={int(AUDIO_FS_HZ)}",
                    "--channels=1",
                    "--latency-msec=40",
                    "--process-time-msec=20",
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
            )
        except OSError:
            return
        assert self._rec_proc.stdout is not None
        rec_out = self._rec_proc.stdout
        pipe_cap = _pipe_capacity_bytes(rec_out)

        while not self._closed:
            self._report_rx_health_events()
            raw = rec_out.read(block_bytes)
            if len(raw) < block_bytes:
                break
            if self._tx_active.is_set():
                self._detector.reset()
                continue
            # RX backlog (#36): detection runs inline here, so a slow scan backs audio up in the parecord pipe
            # (~13 blocks / 64 KiB), then in the PipeWire/Pulse server's record buffer, which this process cannot
            # see. Shed idle scans past ~400 ms of pipe backlog so the server-side buffer never has to absorb it.
            # A full pipe only proves we are >= ~0.68 s behind, not that audio was lost, so it is reported as
            # backlog depth (not as rx_audio_drops; parecord gives no overrun signal for this backend).
            backlog_bytes = _pipe_backlog_bytes(rec_out)
            if pipe_cap > 0 and backlog_bytes >= pipe_cap - block_bytes:
                backlog_bytes = pipe_cap
            shed = self._note_rx_backlog(backlog_bytes // block_bytes, _RX_SHED_BLOCKS_PIPEWIRE)
            blk = np.frombuffer(raw, dtype="<i2").astype(np.float64) / 32768.0
            if self.on_audio_tap is not None:
                try:
                    self.on_audio_tap(blk, False)
                except Exception:
                    pass
            pk = float(np.max(np.abs(blk))) if len(blk) else 0.0
            rm = float(np.sqrt(np.mean(blk ** 2))) if len(blk) else 0.0
            with self._level_lock:
                self._recent_peaks.append(pk)
                self._recent_rms.append(rm)
                if len(self._recent_peaks) > 12:
                    self._recent_peaks.pop(0)
                    self._recent_rms.pop(0)
                self._clip_probe_feed(blk)
            try:
                for pkt in self._detector.push(blk, skip_idle_scan=shed):
                    try:
                        self._rx_q.put_nowait(pkt)
                    except queue.Full:
                        pass
            except Exception as exc:
                print(f"[ohf-rx] PipeWire detector error (recovered): {exc}", flush=True)
                self._detector.reset()

    def is_channel_busy(self) -> bool:
        return bool(self._detector.is_channel_busy)

    def notify_peer_frame_decoded(self) -> None:
        self._detector.clear_busy_hang()

    def rx_turnaround_guard_sec(self) -> float:
        return 0.38

    def post_sack_yield_sec(self) -> float:
        return 1.8

    def is_burst_active(self) -> bool:
        return bool(self._detector._active)

    def is_burst_active_near(self, carrier_hz: float, narrow: bool) -> bool:
        return any(burst_overlaps_session(hz, n, carrier_hz, narrow) for hz, n in self._detector.active_burst_spans())

    def is_rx_active(self) -> bool:
        return bool(self._detector._active or self._detector.is_channel_busy)

    def get_narrow_slots_hz(self) -> list[float]:
        if isinstance(self._detector, MultiSlotBurstDetector):
            return list(self._detector.narrow_slots_hz)
        return []

    def set_narrow_slots_hz(self, slots_hz: list[float] | tuple[float, ...]) -> list[float] | None:
        if isinstance(self._detector, MultiSlotBurstDetector):
            return self._detector.set_narrow_slots(slots_hz)
        return None

    def _refresh_cat_freq(self) -> float | None:
        # About 1 Hz, skipped while keyed; drops a stale VFO after two failed reads.
        return self._cat.refresh(self._tx_active.is_set())

    def cat_status(self) -> dict[str, Any]:
        return self._cat.status()

    def has_live_cat_freq(self) -> bool:
        return self._refresh_cat_freq() is not None

    def get_dial_freq_hz(self) -> float | None:
        cat_f = self._refresh_cat_freq()
        return cat_f if cat_f is not None else self._manual_freq_hz

    def set_dial_freq_hz(self, freq_hz: float) -> tuple[bool, str]:
        f = float(freq_hz)
        if not math.isfinite(f) or f < 100_000.0 or f > 1_500_000_000.0:
            return False, f"Frequency {freq_hz} Hz is outside valid 0.1-1500 MHz range"
        if self._tx_active.is_set():
            return False, "Cannot QSY while transmitting"
        if getattr(self.ptt, "supports_cat", False):
            if self._cat.set_freq(f, self._tx_active.is_set()):
                return True, "cat"
            return False, "CAT QSY failed (check transceiver CAT connection)"
        self._manual_freq_hz = f
        return True, "manual"

    def receive(self, timeout_sec: float = 0.25) -> RxBurstPacket | None:
        try:
            return self._rx_q.get(timeout=timeout_sec)
        except queue.Empty:
            return None

    def close(self) -> None:
        self._closed = True
        self._tx_stopped = True
        self._tx_abort.set()
        if self._tx_active.is_set():
            self.abort_tx()
        if self._rec_proc is not None:
            try:
                self._rec_proc.terminate()
                self._rec_proc.wait(timeout=1.0)
            except Exception:
                pass
        self.ptt.close()
