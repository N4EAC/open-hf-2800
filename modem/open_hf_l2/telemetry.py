"""Structured UTC JSONL field-trial telemetry logger & capped failed-burst WAV recorder.

Designed for external beta testing & Phase 3 NVIS/skywave field trials:
  - Writes one UTC-timestamped JSONL file (`ohf_session_YYYYMMDD_HHMMSSZ.jsonl`) per run
    recording environment metadata, every TX/RX burst (Z, SNR, EVM, CFO, SRO, hum, peak/rms,
    gear, RV, HARQ), PortAudio overflows, watchdog trips, and file SHA-256 completions.
  - Optionally saves up to `max_failed_wavs` (default 100; 0 = unlimited) 48 kHz mono WAV snippets whenever
    a real preamble triggers (`Hdr=FAIL` or `Pay=CRC_FAIL`) for offline RF forensics.
  - Contains zero credentials/secrets; thread-safe and crash-safe (flushed per event).
"""

from __future__ import annotations

from datetime import datetime, timezone
import json
from pathlib import Path
import platform
import sys
import threading
from typing import Any
import numpy as np

_REPO_ROOT = Path(__file__).resolve().parents[2]
_BENCH_DIR = _REPO_ROOT / "bench"
if str(_BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(_BENCH_DIR))

from open_hf_bench.audio_io import write_wav_mono  # noqa: E402

from .version import __version__, build_version  # noqa: E402


def _utc_now_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def _utc_stamp_compact() -> str:
    return datetime.now(timezone.utc).strftime("%Y%m%d_%H%M%SZ")


class FieldTrialLogger:
    """Thread-safe JSONL session telemetry logger with optional failed-burst WAV capture."""

    def __init__(
        self,
        log_dir: Path | str,
        callsign: str,
        save_failed_wavs: bool = False,
        max_failed_wavs: int = 100,
    ) -> None:
        self.log_dir = Path(log_dir)
        self.log_dir.mkdir(parents=True, exist_ok=True)
        self.callsign = callsign.upper()
        self.save_failed_wavs = bool(save_failed_wavs)
        self.max_failed_wavs = max(0, int(max_failed_wavs))
        self.failed_wavs_saved: int = 0

        stamp = _utc_stamp_compact()
        safe_cs = "".join(ch if ch.isalnum() or ch in ("-", "_") else "_" for ch in self.callsign)
        self.log_path = self.log_dir / f"ohf_session_{safe_cs}_{stamp}.jsonl"
        self.wav_dir = self.log_dir / "failed_bursts"
        if self.save_failed_wavs:
            self.wav_dir.mkdir(parents=True, exist_ok=True)

        self._lock = threading.Lock()
        self._fp = self.log_path.open("a", encoding="utf-8")

    def log_event(self, kind: str, **fields: Any) -> None:
        rec = {"ts_utc": _utc_now_iso(), "kind": kind, **fields}
        line = json.dumps(rec, separators=(",", ":"), default=str) + "\n"
        with self._lock:
            if not self._fp.closed:
                self._fp.write(line)
                self._fp.flush()

    def log_startup(self, **config: Any) -> None:
        build = build_version()
        self.log_event(
            "startup",
            callsign=self.callsign,
            app_version=__version__,
            **({"build": build} if build else {}),
            os=platform.platform(),
            python=platform.python_version(),
            **config,
        )

    def maybe_save_failed_wav(
        self,
        samples: np.ndarray,
        fs_hz: float,
        is_baseband: bool,
        reason: str,
        gear_id: str = "UNK",
        seq: int = 0,
    ) -> str | None:
        """Save a failed 48 kHz audio burst WAV if enabled and under cap; returns saved path or None."""
        if not self.save_failed_wavs or is_baseband or len(samples) == 0:
            return None
        with self._lock:
            if self.max_failed_wavs > 0 and self.failed_wavs_saved >= self.max_failed_wavs:
                return None
            self.failed_wavs_saved += 1
            idx = self.failed_wavs_saved
        self.wav_dir.mkdir(parents=True, exist_ok=True)
        fname = f"{_utc_stamp_compact()}_{idx:02d}_{gear_id}_seq{seq}_{reason}.wav"
        out_path = self.wav_dir / fname
        try:
            write_wav_mono(out_path, np.asarray(samples, dtype=np.float64), fs_hz=int(round(fs_hz)))
            return str(out_path)
        except Exception:
            return None

    def close(self) -> None:
        with self._lock:
            if not self._fp.closed:
                self._fp.close()
