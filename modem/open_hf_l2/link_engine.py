"""Half-duplex Layer 2 ARQ / IR-HARQ / ACM / Multiplexed Stream Engine for open-hf-2800 Phase 3.

Implements the complete Layer 2 Link Convergence Layer specified in docs/06-upper-layers-and-networking.md:
  - 1-RTT session setup (`CONNECT` <-> `CONN_ACK`) & graceful `DISCONNECT` with EOT § 97.119 ID
  - Type-II IR-HARQ (`RV0 -> RV1 (50% parity) -> RV2 (50% parity) -> RV3 (Chase)`)
  - Closed-loop ACM (`G0..G7`) driven by peer SNR/EVM telemetry & HARQ repair rate
  - Multiplexed cleartext reliable streams with strict priority (`URGENT` interactive chat preempts bulk files!)
  - Resumable byte offsets (`STREAM_RESUME`) + optional per-stream open `zstd`/`zlib` compression
  - Best-effort FEC-only datagrams (`DGRAM`: CQ, beacons, telemetry, zero ARQ turnaround)
  - Mandatory central 47 CFR § 97.119 Station ID enforcement (periodic <= 540 s + EOT)
  - Live `LINK_STATUS` telemetry push to upper-layer clients
"""

from __future__ import annotations

from dataclasses import dataclass, field
from datetime import datetime, timezone
import inspect
import math
import random
import threading
import time
from typing import Any, Callable
import numpy as np

from open_hf_bench.audio_io import USB_CARRIER_HZ
from open_hf_bench.framing import BeaconCaps, BeaconInfo

from .acm import ACMController, GEAR_LADDER, recommend_narrow_gear_for_snr
from .callsign import CallsignAddress, StationIDTracker
from .cw_id import CW_ID_DEFAULT_TONE_HZ, CW_ID_DEFAULT_WPM, cw_callsign_text, generate_cw_audio
from .cbor_codec import COMP_NONE, cbor_loads, compress_payload, decompress_payload, has_zstd, supported_comp_names
from .frames import (
    FLAG_FIN,
    FLAG_URGENT,
    MAX_BURST_SUBFRAMES,
    FrameType,
    L2Frame,
    StreamID,
    SubFrame,
    make_flags,
    pack_l2_frame,
    unpack_l2_frame,
    unpack_partial_data_burst,
)
from .phy_bridge import HARQPhyModem, HARQRxResult
from .regulatory import (
    PROFILE_ID,
    PROFILE_NAME,
    TxPolicyDecision,
    evaluate_tx_policy,
    in_acds_narrow_subband,
    in_acds_wide_subband,
    is_narrow_gear,
)
from .rig_io import AUDIO_FS_HZ, BaseRigBackend, RxBurstPacket, busy_levels, format_busy_levels
from .telemetry import FieldTrialLogger
from .tx_quality import TxQualityMonitor, WIDE_GEARS


def build_calibration_waveform(
    mode: str,
    *,
    callsign: str,
    narrow_only: bool,
    phy: HARQPhyModem | None = None,
) -> tuple[np.ndarray, str]:
    """Build a seamless 48 kHz loopable calibration waveform (`burst_g4` or `tone`).

    - `tone`: 1.0 s of clean 1500 Hz sine (exact integer 1500 cycles at 48 kHz -> zero seam click)
      at 0.50 peak (-6 dBFS peak / -9 dBFS RMS).
    - `burst_g4`: valid G4 (or N1 if `narrow_only`) OFDM frame carrying `DE <callsign>` with
      near-zero outer silence trimmed and a 5 ms raised-cosine seam crossfade so continuous
      looping preserves realistic OFDM PAPR without dead gaps or clicks.
    """
    m = str(mode or "burst_g4").strip().lower()
    cal_gear = "N1" if narrow_only else "G4"
    if m == "tone":
        n = int(AUDIO_FS_HZ)  # 48,000 samples = 1500 exact cycles of 1500 Hz
        t = np.arange(n, dtype=np.float64) / float(AUDIO_FS_HZ)
        tone = (0.50 * np.sin(2.0 * np.pi * float(USB_CARRIER_HZ) * t)).astype(np.float32)
        return tone, cal_gear
    if m != "burst_g4":
        raise ValueError(f"Unsupported calibration mode: {mode!r} (expected 'burst_g4' or 'tone')")
    modem = phy if phy is not None else HARQPhyModem()
    msg_len = 64 if narrow_only else 320
    msg = (f"DE {callsign.upper()} OPEN-HF-2800 CALIBRATION 73! " * 10).encode("ascii")[:msg_len]
    tx = modem.encode_harq_burst(msg, gear_id=cal_gear, callsign=callsign.upper(), seq_num=1, rv=0)
    wav = np.asarray(tx.usb_audio, dtype=np.float32).reshape(-1)
    nz = np.flatnonzero(np.abs(wav) > 1e-4)
    if nz.size > 0:
        wav = wav[int(nz[0]) : int(nz[-1]) + 1].copy()
    xfade = min(int(0.005 * AUDIO_FS_HZ), wav.size // 4)
    if xfade >= 8:
        w = (0.5 * (1.0 - np.cos(np.linspace(0.0, np.pi, xfade, dtype=np.float32)))).astype(np.float32)
        head = wav[:xfade] * w + wav[-xfade:] * (1.0 - w)
        wav = np.concatenate([head, wav[xfade:-xfade]])
    return wav.astype(np.float32, copy=False), cal_gear


class LinkBusyError(RuntimeError):
    """Raised by ``connect()`` while a session is CONNECTING/CONNECTED (Rust ``EngineError::Busy``)."""


@dataclass
class PendingDatagram:
    """Queued connectionless FEC-only datagram with optional Chase RV, slot carrier, and LBT backoff."""

    frame: L2Frame
    gear_id: str
    rv: int = 0
    carrier_hz: float = USB_CARRIER_HZ
    ready_at: float = 0.0
    # Busy-hold bookkeeping (safety: held items expire instead of keying minutes later)
    held_since: float | None = None
    ctx_dial_hz: float | None = None
    ctx_ignore_busy: bool = False
    ctx_narrow: bool = False


@dataclass
class PendingBeacon:
    """Queued L1 Header-Only Micro-Beacon."""

    grid: str
    pwr_dbm: int = 37
    caps: int = 0
    seq_num: int = 0
    narrow_mode: bool = True
    carrier_hz: float = USB_CARRIER_HZ
    held_since: float | None = None
    ctx_dial_hz: float | None = None
    ctx_ignore_busy: bool = False
    ctx_narrow: bool = False


@dataclass(eq=False)
class PendingControl:
    """Queued L2 control frame (SACK, CONN_ACK, CONN_BUSY, STREAM_RESUME, ID_FRAME, DISCONNECT)."""

    frame: L2Frame
    gear_id: str
    carrier_hz: float = USB_CARRIER_HZ
    session_bound: bool = False
    is_interrogation_reply: bool = False
    expect_peer_followup: bool = False
    ends_disconnect: bool = False
    is_periodic_id: bool = False
    held_since: float | None = None
    ctx_dial_hz: float | None = None
    ctx_ignore_busy: bool = False
    ctx_narrow: bool = False

    def __iter__(self):
        yield self.frame
        yield self.gear_id
        yield self.carrier_hz

    def __len__(self) -> int:
        return 3

    def __getitem__(self, idx: int):
        return (self.frame, self.gear_id, self.carrier_hz)[idx]



@dataclass
class HeardStation:
    """Passive link/propagation cache entry updated on every decoded burst."""

    callsign: str
    last_seen_utc: str
    last_seen_mono: float
    snr_db: float
    evm_db: float
    cfo_hz: float
    carrier_hz: float
    rf_freq_hz: float | None
    gear_id: str
    rec_wide_gear: str
    rec_narrow_gear: str
    delay_spread_ms: float = 0.0
    doppler_coherence: float = 0.0
    grid: str = ""
    pwr_dbm: int | None = None
    caps: int = 0
    last_ftype: str = ""
    last_dst: str = ""
    rx_count: int = 1

    def to_dict(self) -> dict[str, Any]:
        return {
            "callsign": self.callsign,
            "last_seen_utc": self.last_seen_utc,
            "age_sec": round(max(0.0, time.monotonic() - self.last_seen_mono), 1),
            "snr_db": round(self.snr_db, 2),
            "evm_db": round(self.evm_db, 2),
            "cfo_hz": round(self.cfo_hz, 2),
            "carrier_hz": round(self.carrier_hz, 1),
            "rf_freq_hz": round(self.rf_freq_hz, 1) if self.rf_freq_hz is not None else None,
            "gear": self.gear_id,
            "rec_wide_gear": self.rec_wide_gear,
            "rec_narrow_gear": self.rec_narrow_gear,
            "delay_spread_ms": round(self.delay_spread_ms, 3),
            "coherence": round(self.doppler_coherence, 3),
            "grid": self.grid,
            "pwr_dbm": self.pwr_dbm,
            "caps": self.caps,
            "last_ftype": self.last_ftype,
            "last_dst": self.last_dst,
            "rx_count": self.rx_count,
        }


# A 500 Hz burst measures ~7.8 dB more SNR than a wide one at the same signal level (400 vs 2400 baud), so
# narrow readings must not be compared with wide thresholds. Measured on the simulator's AWGN channel:
NARROW_SNR_OFFSET_DB = 7.8
NARROW_EST_SNR_FOR_G1_DB = 10.0  # below this reading on a narrow burst, the peer cannot reliably decode G1
NARROW_EST_SNR_FOR_N1_DB = 6.0  # below this reading on a narrow burst, the peer cannot reliably decode N1
# Our outbound-path SNR (peer reports on our bursts) is trusted for the asymmetric SACK gear upgrade only
# if the latest report is at most this old (matches Rust SACK_UPGRADE_MAX_REPORT_AGE_SEC).
SACK_UPGRADE_MAX_REPORT_AGE_SEC = 120.0
# CONNECT / CONN_ACK header flag: this station's wide ACM ladder includes the N1 bridge, so it acts on a
# rec_gear of N1 in a wide session (peers without it ignore N1). Reuses the FIN bit, meaningless on these
# frames, so the handshake costs no extra bytes. Matches Rust FLAG_WIDE_N1_BRIDGE.
FLAG_WIDE_N1_BRIDGE = FLAG_FIN

# Another station calling while our session peer has been silent this long triggers a liveness probe (#3)
PEER_SILENT_PROBE_SEC = 30.0
PEER_PROBE_ATTEMPTS = 3
# Cap HARQ retries on consecutive zero-response timeout cycles (no NACK / no RV0 heard) to RV0+RV3
SILENT_CYCLE_HARQ_ATTEMPTS = 2
# Rate-limit explicit CONN_BUSY rejections per caller to avoid reply storms (#3)
CONN_BUSY_COOLDOWN_SEC = 4.0
# A queued § 97.119 ID_FRAME that is dropped (canceled, stale after QSY, expired) is re-queued after this.
ID_DROP_RETRY_SEC = 15.0
# Longest an active session teardown (DISCONNECT or EOT ID_FRAME / CW ID) may stay held before
# closing locally (applies even when auto-expire is off, so a hold can't wedge DISCONNECTING).
DISCONNECT_MAX_HOLD_SEC = 5.0
# Longest a connectionless stale-DISCONNECT interrogation reply (sent while IDLE) may wait on BUSY.
STALE_DISCONNECT_MAX_HOLD_SEC = 30.0
# Dial moves of at least this much make the busy detector relearn its adaptive noise baselines.
BUSY_RELEARN_QSY_HZ = 100.0
# Passive Heard List and per-stream out-of-order RX bounds (shared with Rust `engine.rs`).
MAX_HEARD_STATIONS = 256
HEARD_TTL_SEC = 86_400.0
MAX_RX_OOO_BYTES_PER_STREAM = 1_048_576
# CONNECT / CONN_ACK capability: this station understands the STREAM_RESUME
# {abort: true, side, epoch} file-transfer abort. Aborts are only sent to peers that advertise it
# (older peers read the frame as a plain resume request and clear the wrong side of the stream).
CAP_STREAM_ABORT = "stream_abort"
# CONNECT / CONN_ACK header bit advertising CAP_STREAM_ABORT: URGENT means nothing on these frames,
# so the handshake costs no extra bytes (like FLAG_WIDE_N1_BRIDGE). Matches Rust FLAG_STREAM_ABORT_CAP.
FLAG_STREAM_ABORT_CAP = FLAG_URGENT
# Re-sends of an unacknowledged STREAM_RESUME abort (after the first). Matches Rust MAX_ABORT_RETRIES.
MAX_ABORT_RETRIES = 3
# STREAM_RESUME handler marker for a re-sent abort (same seq) already applied, or a peer RX abort that
# crossed our own newer TX abort: SACKed, but no state change and no callback.
_DUPLICATE_ABORT = "duplicate"


@dataclass
class _UnackedAbort:
    """A STREAM_RESUME abort re-sent until the peer SACKs its seq (Rust `UnackedAbort`)."""

    seq: int
    frame: L2Frame
    sent_at: float | None = None
    retries: int = 0


def _peer_caps_with_flags(frame: L2Frame) -> list[str]:
    """Peer CONNECT / CONN_ACK `caps` plus CAP_STREAM_ABORT when FLAG_STREAM_ABORT_CAP is set."""
    p_caps = frame.meta.get("caps", [])
    caps = [str(c) for c in p_caps] if isinstance(p_caps, list) else []
    if frame.flags & FLAG_STREAM_ABORT_CAP and CAP_STREAM_ABORT not in caps:
        caps.append(CAP_STREAM_ABORT)
    return caps
_VALID_GEAR_IDS = frozenset({"G0", "G1", "G2", "G3", "G4", "G5", "G6", "G7", "N1", "N2", "N3"})


_BUSY_BAND_EDGES_HZ: tuple[tuple[str, float, float], ...] = (
    ("160m", 1_800_000.0, 2_000_000.0), ("80m", 3_500_000.0, 4_000_000.0), ("60m", 5_300_000.0, 5_410_000.0),
    ("40m", 7_000_000.0, 7_300_000.0), ("30m", 10_100_000.0, 10_150_000.0), ("20m", 14_000_000.0, 14_350_000.0),
    ("17m", 18_068_000.0, 18_168_000.0), ("15m", 21_000_000.0, 21_450_000.0), ("12m", 24_890_000.0, 24_990_000.0),
    ("10m", 28_000_000.0, 29_700_000.0), ("6m", 50_000_000.0, 54_000_000.0),
)


def gear_is_wide(gear_id: Any) -> bool:
    """True for wide (2.4 kHz) gears G1..G7; False for the 400-baud narrow waveforms G0 and N1..N3.

    Matches Rust `GearId::is_wide` (G0 is narrow even though it sits at the bottom of the wide ladder).
    """
    g = str(gear_id).strip().upper()
    return len(g) == 2 and g[0] == "G" and g[1] in "1234567"


def _busy_band_key(dial_hz: float | None, narrow: bool) -> str | None:
    """Amateur band name (+ '|narrow') for per-band busy noise memory; None if the dial is unknown."""
    if dial_hz is None:
        return None
    for name, lo, hi in _BUSY_BAND_EDGES_HZ:
        if lo <= dial_hz <= hi:
            return f"{name}|narrow" if narrow else name
    return None
# The TX policy checks one stream per burst, so streams with their own emission rules never share one (§ 97.305(c))
_SOLO_STREAMS = frozenset({int(StreamID.VOICE), int(StreamID.IMAGE)})


@dataclass
class PendingStreamChunk:
    """One stream segment queued or in-flight waiting for ARQ/HARQ ACK."""

    stream_id: int
    offset: int
    raw_len: int
    wire_bytes: bytes
    comp_alg: int
    urgent: bool = False
    fin: bool = False


@dataclass
class SubframeState:
    """One unacked stream chunk carried inside a DATA or DATA_BURST frame (or queued for selective retry, #11)."""

    stream_id: int
    stream_offset: int
    raw_data: bytes
    was_fin: bool = False
    urgent: bool = False
    epoch: int = 0


@dataclass
class InFlightFrame:
    """Active stop-and-wait ARQ frame supporting RV0..RV3 IR-HARQ repair bursts and multi-subframe DATA_BURST (#11)."""

    seq: int
    frame: L2Frame
    wire_bytes: bytes
    gear_id: str
    rv: int = 0
    attempts: int = 0
    last_tx_time: float = 0.0
    raw_payload_len: int = 0
    raw_data: bytes = b""
    was_fin: bool = False
    subframes: list[SubframeState] = field(default_factory=list)
    nack_ready: bool = False
    peer_has_rv0: bool = False
    had_harq_nack: bool = False
    created_time: float = 0.0
    blocked_until: float = 0.0
    blocked_since: float = 0.0
    is_probe: bool = False  # empty DATA frame checking whether a silent session peer is still there
    retry_timeout_sec: float = 4.0


@dataclass
class StreamState:
    """Per-stream resumable byte-offset state."""

    stream_id: int
    name: str = ""
    compressible: bool = True
    urgent: bool = False
    tx_offset: int = 0
    tx_acked_offset: int = 0
    rx_offset: int = 0
    rx_closed: bool = False
    rx_aborted: bool = False
    rx_fin_offset: int | None = None
    rx_epoch: int = 0
    tx_closed: bool = False
    tx_epoch: int = 0
    tx_buf: bytearray = field(default_factory=bytearray)
    # Out-of-order RX buffer (offset -> raw_bytes)
    rx_ooo: dict[int, bytes] = field(default_factory=dict)


class OpenHFLinkEngine:
    """Full Layer 2 half-duplex HF link engine binding HARQPhyModem + RigBackend + Upper-Layer API."""

    def __init__(
        self,
        callsign: str,
        backend: BaseRigBackend,
        initial_gear: str = "G2",
        min_gear: str = "G0",
        max_gear: str = "G7",
        control_gear: str = "G1",
        ack_timeout_sec: float = 4.0,
        max_harq_attempts: int = 5,
        max_link_timeouts: int = 3,
        id_interval_sec: float = 540.0,
        phy: HARQPhyModem | None = None,
        logger: FieldTrialLogger | None = None,
        capabilities: list[str] | None = None,
        narrow_only: bool = False,
        narrow_locked: bool | None = None,
        unattended: bool = False,
        monitor_dgrams: bool = False,
        ignore_busy: bool = False,
        auto_ack_anycast_dgrams: bool = False,
        dgram_dedup_ttl_sec: float = 120.0,
        tx_expire_sec: float = 0.0,
        cw_id_enabled: bool = True,
        cw_id_wpm: float = CW_ID_DEFAULT_WPM,
        cw_id_tone_hz: float = CW_ID_DEFAULT_TONE_HZ,
    ) -> None:
        self.local_addr = CallsignAddress.parse(callsign)
        self.local_aliases: list[CallsignAddress] = []
        self.active_called_addr: CallsignAddress | None = None
        self.backend = backend
        self.phy = phy or HARQPhyModem()
        self.logger = logger
        self.capabilities: list[str] = list(capabilities) if capabilities is not None else ["chat", "file", "qso"]
        self.peer_capabilities: list[str] = []
        self.peer_wide_n1_bridge = False  # peer set FLAG_WIDE_N1_BRIDGE on its CONNECT / CONN_ACK
        self.narrow_only = bool(narrow_only)
        self._base_narrow_only: bool = bool(narrow_only)
        self._session_forced_narrow: bool = False
        # Passing narrow_only=True at construction locks <=500 Hz as a hard ceiling clients cannot widen
        self.narrow_locked: bool = bool(narrow_only) if narrow_locked is None else bool(narrow_locked)
        self.unattended: bool = bool(unattended)
        # Operator override of the busy detector: attended use only
        self.ignore_busy: bool = bool(ignore_busy) and not self.unattended
        self.regulatory_blocks: int = 0
        self._last_interrogation_mono: float = -1e9
        self._last_peer_rx_mono: float = 0.0
        self._busy_tx_wait_since: float = 0.0
        self._id_retry_after: float = 0.0
        self._busy_ctx: tuple[float | None, bool] | None = None
        self._init_initial_gear: str = initial_gear
        self._init_min_gear: str = min_gear
        self._init_max_gear: str = max_gear
        self._init_control_gear: str = control_gear
        self.acm = ACMController(
            initial_gear=initial_gear,
            min_gear=min_gear,
            max_gear=max_gear,
            narrow_only=self.narrow_only,
        )
        self.control_gear = "N1" if (self.narrow_only and control_gear not in ("G0", "N1", "N2", "N3")) else control_gear
        self.ack_timeout_sec = float(ack_timeout_sec)
        self.max_harq_attempts = int(max_harq_attempts)
        self.max_link_timeouts = max(1, int(max_link_timeouts))
        self.id_tracker = StationIDTracker(self.local_addr.format(), max_interval_sec=id_interval_sec)
        self.cw_id_enabled: bool = bool(cw_id_enabled)
        self.cw_id_wpm: float = float(cw_id_wpm)
        self.cw_id_tone_hz: float = float(cw_id_tone_hz)
        self.cw_id_tx_count: int = 0
        self._session_had_tx: bool = False
        self._pending_cw_id: tuple[str, str, float, float, bool] | None = None  # (reason, text, not_before, expires, ends_disconnect)
        self.monitor_dgrams = bool(monitor_dgrams)
        self.auto_ack_anycast_dgrams = bool(auto_ack_anycast_dgrams)
        self.dgram_dedup_ttl_sec = float(dgram_dedup_ttl_sec)

        self._lock = threading.RLock()
        # Trace lines produced while `_lock` is held; `_flush_deferred_traces()` emits them after release.
        self._deferred_traces: list[str] = []
        self.state: str = "IDLE"  # IDLE, CONNECTING, CONNECTED, DISCONNECTING
        self.peer_addr: CallsignAddress | None = None
        self.session_id: int = 0  # 16-bit per-session nonce (1..65535 when active; #3)
        self.last_disconnect_reason: str = ""  # e.g. 'busy', 'timeout', 'peer_disconnect'
        self.connect_originator: str = ""  # 'local' or 'remote'
        self.session_carrier_hz: float = USB_CARRIER_HZ
        self._last_connect_seq: int | None = None
        self._last_sent_sack: dict[str, Any] | None = None
        # When the peer last reported SNR on one of our bursts, and when an upgraded SACK was lost
        # (no SACK upgrade until a newer outbound report arrives).
        self._outbound_report_mono: float | None = None
        self._sack_upgrade_blocked_mono: float | None = None
        self._last_data_ack_seq: int | None = None
        self.accept_inbound_connects: bool = True
        self.peer_supports_zstd: bool = False  # Negotiated in CONNECT / CONN_ACK for Python 3.10-3.14 interop
        # Random start: a restarted station must not reuse its old CONNECT seq and look like a duplicate (#2)
        self._next_seq: int = random.randint(1, 0xFFFF)
        self._beacon_seq: int = 0
        self._in_flight: InFlightFrame | None = None
        self._retry_subframes: list[SubframeState] = []  # Selective-retry / downshift-split subframes (#11)
        self._busy_reply_sent: dict[str, float] = {}  # caller -> last CONN_BUSY mono timestamp (#3)
        self._last_disconnected_session: tuple[str, int, float] | None = None  # (peer, sid, mono) for lost-DISCONNECT re-reply (#39)
        self._stale_disc_reply_mono: float = -1e9
        self._consecutive_link_timeouts: int = 0
        self._streams: dict[int, StreamState] = {}
        self._rx_delivered_seqs: dict[tuple[int, int], None] = {}  # FIFO dedup (seq, sub_idx; -1 for single DATA)
        self._pending_control_tx: list[PendingControl] = []
        self._unacked_aborts: list[_UnackedAbort] = []
        # (stream_id, seq) of the peer's recent STREAM_RESUME aborts: a re-send is SACKed, not re-applied.
        self._peer_abort_seqs: list[tuple[int, int]] = []
        self._pending_dgrams_tx: list[PendingDatagram] = []
        self._busy_hold_started = 0.0
        self._busy_hold_logged = 0.0
        self._busy_hold_items: list[str] = []
        self._last_rx_burst_mono = 0.0
        self._sack_yield_until = 0.0
        # Operator TX Hold (pause the TX queue) and optional held-TX auto-expiry (0 = never expire, the default).
        self.tx_hold = False
        self.tx_expire_sec = self._normalize_tx_expire(tx_expire_sec)
        # fix11: BUSY sensitivity preset / extra offset in use (updated live by SET_BUSY_SETTINGS).
        self._busy_settings_lock = threading.Lock()
        self.busy_sensitivity = "normal"
        self.busy_threshold_offset_db = 0.0
        self._tx_history: list[dict[str, Any]] = []
        self._tx_event_seq: int = 0
        self._active_tx_item: dict[str, Any] | None = None
        self._calibrating_tx: bool = False
        self._cal_mode: str | None = None
        self._cal_thread: threading.Thread | None = None
        self._pending_beacons_tx: list[PendingBeacon] = []
        self._recent_ack_req_dgrams: dict[int, tuple[float, str]] = {}  # seq -> (tx_mono, gear_id)
        self.tx_quality = TxQualityMonitor()
        self._rx_dgram_dedup: dict[tuple[str, int], float] = {}  # (src, seq) -> rx_mono
        self._heard: dict[str, HeardStation] = {}

        # Optional periodic LBT-gated micro-beacon configuration
        self._beacon_cfg: dict[str, Any] = {
            "enabled": False,
            "grid": "",
            "pwr_dbm": 37,
            "caps": int(BeaconCaps.NONE),
            "interval_sec": 0.0,
            "narrow_mode": True,
            "carrier_hz": USB_CARRIER_HZ,
            "next_tx_mono": 0.0,
        }

        # Telemetry counters
        self.last_rx_snr_db: float | None = None
        self.last_rx_evm_db: float | None = None
        self.last_rx_cfo_hz: float = 0.0
        self.last_hum_freq_hz: float = 0.0
        self.last_delay_spread_ms: float = 0.0
        self.last_doppler_coherence: float = 0.0
        self.rx_channel_seq: int = 0
        self.last_rx_doppler_hz: float = 0.0
        self.last_rx_blanked_frac: float = 0.0
        self.last_rx_h_profile_db: list[float] = []
        self.last_rx_h_profile_wide: bool = False
        self.peer_report_seq: int = 0
        self.last_peer_rx_snr_db: float | None = None
        self.last_peer_rx_evm_db: float | None = None
        self.last_peer_tx_gear: str | None = None
        self.frames_tx: int = 0
        self.frames_rx: int = 0
        self.harq_repairs_tx: int = 0
        self.harq_repairs_rx: int = 0
        self.bytes_tx_app: int = 0
        self.bytes_rx_app: int = 0
        self.bytes_tx_wire: int = 0

        # Upper-layer event callbacks
        self.on_stream_data: Callable[[int, int, bytes, bool], None] | None = None
        self.on_dgram_rx: Callable[[CallsignAddress, int, bytes, float], None] | None = None
        self.on_dgram_rx_meta: Callable[[dict[str, Any]], None] | None = None
        self.on_dgram_ack: Callable[[dict[str, Any]], None] | None = None
        self.on_beacon_rx: Callable[[dict[str, Any]], None] | None = None
        self.on_spot_rx: Callable[[dict[str, Any]], None] | None = None
        self.on_burst_telemetry: Callable[[HARQRxResult, dict[str, Any]], None] | None = None
        self.on_state_change: Callable[[str, str | None], None] | None = None
        self.on_status_update: Callable[[dict[str, Any]], None] | None = None
        self.on_stream_resume_req: Callable[[int, int], None] | None = None
        self.on_stream_abort: Callable[[int, str, str], None] | None = None
        self.on_ptt_change: Callable[[bool], None] | None = None
        self.on_rx_burst_done: Callable[[], None] | None = None
        self.on_trace: Callable[[str], None] | None = None

        self._running = False
        self._stopping = False
        self._thread: threading.Thread | None = None

    # ------------------------------------------------------------------
    # Lifecycle
    # ------------------------------------------------------------------

    def set_registered_callsigns(self, callsigns: list[str]) -> list[str]:
        """Update primary local callsign and optional alias SSIDs (e.g. from TNC `MYCALL`)."""
        parsed: list[CallsignAddress] = []
        seen: set[tuple[str, int]] = set()
        for raw in callsigns:
            tok = raw.strip().upper()
            if not tok:
                continue
            try:
                addr = CallsignAddress.parse(tok)
            except Exception:
                continue
            if addr.broadcast:
                continue
            key = (addr.callsign, addr.ssid)
            if key not in seen:
                seen.add(key)
                parsed.append(addr)
        if not parsed:
            return []
        with self._lock:
            self.local_addr = parsed[0]
            self.local_aliases = parsed[1:]
            self.id_tracker.address = self.local_addr
            out = [a.format() for a in parsed]
        if self.on_status_update is not None:
            self.on_status_update(self.get_status())
        return out

    def _is_addressed_to_us(self, dst: CallsignAddress) -> bool:
        if dst.callsign == self.local_addr.callsign and dst.ssid == self.local_addr.ssid:
            return True
        return any(dst.callsign == a.callsign and dst.ssid == a.ssid for a in self.local_aliases)

    def _session_local_addr(self) -> CallsignAddress:
        """Local address active for the current session (preserves dialed MYCALL alias SSID)."""
        return self.active_called_addr or self.local_addr

    def start(self) -> None:
        if self._running:
            return
        self._stopping = False
        self._running = True
        # Lift the Stop latch from a previous stop() so an in-process restart can transmit again.
        clear_stop = getattr(self.backend, "clear_tx_stop", None)
        if callable(clear_stop):
            try:
                clear_stop()
            except Exception:
                pass
        inhibit = getattr(self.backend, "set_tx_inhibit", None)
        if callable(inhibit):
            try:
                inhibit(bool(self.tx_hold))
            except Exception:
                pass
        self._thread = threading.Thread(target=self._run_loop, name=f"ohf-l2-{self.local_addr.format()}", daemon=True)
        self._thread.start()

    def stop(self) -> None:
        self._stopping = True
        self._running = False
        # Always latch the stop on the backend (not only when a burst is active): a transmit that
        # starts right after this call must not key, and must not clear the abort at its start.
        stop_tx = getattr(self.backend, "stop_tx", None)
        abort = stop_tx if stop_tx is not None else getattr(self.backend, "abort_tx", None)
        if abort is not None and (stop_tx is not None or self.backend.is_tx_active()):
            try:
                abort()
            except Exception:
                pass
        self._clear_tx_queue_reason("modem stopped")
        if self._thread is not None:
            self._thread.join(timeout=2.0)
            self._thread = None
        if self._cal_thread is not None and self._cal_thread is not threading.current_thread():
            self._cal_thread.join(timeout=2.0)
            self._cal_thread = None

    # ------------------------------------------------------------------
    # Upper-Layer Primitives (L2 Link API surface)
    # ------------------------------------------------------------------

    def _reset_session_state(self, *, keep_queued: bool = False) -> None:
        """Reset per-session ARQ, dedup, HARQ soft buffers, and stream offsets (#2, #3, #11).

        Stream settings (name, priority, compression) belong to the local application and always survive.
        `keep_queued` also keeps bytes the application queued before calling `connect()`.
        """
        old_peer = self.peer_addr
        self._in_flight = None
        self._retry_subframes.clear()
        self._rx_delivered_seqs.clear()
        self._consecutive_link_timeouts = 0
        self._busy_tx_wait_since = 0.0
        self._session_had_tx = False
        self.session_id = 0
        self.peer_capabilities = []
        self.peer_supports_zstd = False
        self.peer_wide_n1_bridge = False
        self._last_connect_seq = None
        self._last_sent_sack = None
        self._outbound_report_mono = None
        self._sack_upgrade_blocked_mono = None
        self._last_data_ack_seq = None
        self._sack_yield_until = 0.0
        self._unacked_aborts.clear()
        self._peer_abort_seqs.clear()
        if old_peer is not None:
            self.phy.clear_peer_entries(old_peer.format())
        for st in self._streams.values():
            st.tx_offset = 0
            st.tx_acked_offset = 0
            st.rx_offset = 0
            st.rx_closed = False
            st.rx_aborted = False
            st.rx_fin_offset = None
            st.rx_epoch = 0
            st.tx_epoch = 0
            st.rx_ooo.clear()
            if not keep_queued:
                st.tx_buf.clear()
            if not st.tx_buf:
                st.tx_closed = False

    def _purge_session_control_tx_locked(self) -> None:
        self._pending_control_tx = [
            c for c in self._pending_control_tx if not c.session_bound and not c.ends_disconnect and not c.is_periodic_id
        ]
        if self._pending_cw_id is not None and self._pending_cw_id[0] != "manual":
            self._pending_cw_id = None

    def _finish_disconnect_to_idle_locked(self) -> None:
        self._reset_session_state()
        self._purge_session_control_tx_locked()
        self.state = "IDLE"
        self.peer_addr = None
        self.active_called_addr = None
        self.connect_originator = ""
        self.session_carrier_hz = USB_CARRIER_HZ
        self._restore_base_narrow_mode()
        self.id_tracker.clear_pending_id()
        self._id_retry_after = 0.0

    def _queue_eot_id_locked(self, *, cw_delay_sec: float = 0.0) -> bool:
        """Queue the end-of-communication ID (47 CFR § 97.119(a)) this session still owes.

        Audio CW ID when enabled, else an EOT ID_FRAME marked ``ends_disconnect``. Returns False when no ID
        is owed or TX is held. Must run while ``peer_addr``/``session_id``/``connect_originator`` are still set.
        Mirrors Rust ``queue_eot_id_locked``."""
        if self.tx_hold:
            return False
        if self.cw_id_enabled:
            if self._session_had_tx or self.id_tracker.id_due_eot():
                self._queue_cw_id_locked("peer_disconnect", delay_sec=cw_delay_sec, ttl_sec=DISCONNECT_MAX_HOLD_SEC)
                return True
            return False
        if not self.id_tracker.id_due_eot():
            return False
        self.send_station_id(
            f"DE {self.local_addr.format()} 73",
            session_bound=True,
            ends_disconnect=True,
            is_interrogation_reply=(self.connect_originator == "remote"),
        )
        return True

    def _end_session_after_eot_locked(self, *, cw_delay_sec: float = 0.0) -> None:
        """End the session; when an EOT ID is owed, hold DISCONNECTING (peer cleared) until it is sent,
        dropped or expires, so a shared-radio host never sees IDLE while PTT is still about to key."""
        self._purge_session_control_tx_locked()
        if self._queue_eot_id_locked(cw_delay_sec=cw_delay_sec):
            self._reset_session_state()
            self.state = "DISCONNECTING"
            self.peer_addr = None
            self.active_called_addr = None
            self.connect_originator = ""
            # Keep `session_carrier_hz` until `_finish_disconnect_to_idle_locked` so EOT CW ID
            # and own-slot burst checks stay anchored to the session's actual narrow slot.
        else:
            self._finish_disconnect_to_idle_locked()

    def connect(self, peer_callsign: str, initial_gear: str | None = None, carrier_hz: float | None = None) -> None:
        with self._lock:
            if self.state in ("CONNECTING", "CONNECTED"):
                # Issue #62: never take over a live session silently (the old peer would keep repeating
                # DATA with no DISCONNECT). Mirrors Rust ``EngineError::Busy``.
                cur = self.peer_addr.format() if self.peer_addr is not None else ""
                raise LinkBusyError(f"link busy: {self.state} with {cur}; disconnect first")
            if self._pending_cw_id is not None and self._pending_cw_id[4]:
                self._pending_cw_id = None
            self._pending_control_tx = [c for c in self._pending_control_tx if not c.ends_disconnect]
            self._restore_base_narrow_mode()
            # Data queued while IDLE is meant for this peer; data left from another session is not
            self._reset_session_state(keep_queued=self.peer_addr is None)
            self.peer_addr = CallsignAddress.parse(peer_callsign)
            self.active_called_addr = self.local_addr
            self.session_id = self._alloc_session_id()
            self.last_disconnect_reason = ""
            self.connect_originator = "local"
            self.session_carrier_hz = float(carrier_hz) if carrier_hz is not None else USB_CARRIER_HZ
            # If explicitly connecting on an off-center 500 Hz slot, force 500 Hz narrow mode for this session (#6)
            if abs(self.session_carrier_hz - USB_CARRIER_HZ) > 50.0 and not self.narrow_only:
                self._session_forced_narrow = True
                self.narrow_only = True
                self.acm = ACMController(initial_gear="N1", min_gear="G0", max_gear="N3", narrow_only=True)
                self.control_gear = "N1"
            self.state = "CONNECTING"
            self._last_peer_rx_mono = time.monotonic()
            if initial_gear:
                self.acm = ACMController(
                    initial_gear=initial_gear,
                    min_gear=self.acm.ladder[self.acm.min_idx].gear_id,
                    max_gear=self.acm.ladder[self.acm.max_idx].gear_id,
                    narrow_only=self.narrow_only,
                )
            seq = self._alloc_seq()
            frame = L2Frame(
                ftype=FrameType.CONNECT,
                src=self.local_addr,
                dst=self.peer_addr,
                seq=seq,
                session_id=self.session_id,
                flags=make_flags(eot_id=True, narrow=self.narrow_only) | FLAG_WIDE_N1_BRIDGE | FLAG_STREAM_ABORT_CAP,
                meta={
                    "gear": self.acm.current_gear.gear_id,
                    "proto": "ohf2800-l2-v3.2",
                    "comp": supported_comp_names(),
                    "caps": list(self.capabilities),
                },
            )
            self._set_in_flight(frame, gear_id=self.control_gear)
            self._emit_state()

    def abort(self) -> None:
        """Immediately abort any active link/TX queue/calibration and return to IDLE (TNC ABORT / GUI Abort)."""
        if self._calibrating_tx:
            try:
                self.stop_calibrate_tx()
            except Exception:
                pass
        abort = getattr(self.backend, "abort_tx", None)
        if abort is not None and self.backend.is_tx_active():
            try:
                abort()
            except Exception:
                pass
        with self._lock:
            self._pending_control_tx.clear()
            self._pending_dgrams_tx.clear()
            self._pending_beacons_tx.clear()
            self._pending_cw_id = None
            self._last_disconnected_session = None
            self._finish_disconnect_to_idle_locked()
            self.last_disconnect_reason = "aborted"
            self._tx_event_seq += 1
            self._trace("[L2] Operator ABORT — cleared active session/TX queue and returned to IDLE")
            self._emit_state()

    def set_accept_inbound_connects(self, accept: bool) -> None:
        accept_b = bool(accept)
        with self._lock:
            changed = self.accept_inbound_connects != accept_b
            self.accept_inbound_connects = accept_b
        if changed:
            self._emit_status()

    def set_cw_id_enabled(self, enabled: bool) -> bool:
        """Enable or disable audio CW ID after disconnect and on periodic § 97.119 expiry."""
        emit_idle = False
        with self._lock:
            self.cw_id_enabled = bool(enabled)
            if not self.cw_id_enabled and self._pending_cw_id is not None and self._pending_cw_id[0] != "manual":
                is_disc_cw = bool(self._pending_cw_id[4])
                self._pending_cw_id = None
                if is_disc_cw and self.state == "DISCONNECTING":
                    self._finish_disconnect_to_idle_locked()
                    emit_idle = True
            self._trace(f"[ID] Audio CW ID {'enabled' if self.cw_id_enabled else 'disabled'}")
            cur = self.cw_id_enabled
        if emit_idle:
            self._emit_state()
        return cur

    def _queue_cw_id_locked(
        self,
        reason: str,
        text: str = "",
        *,
        delay_sec: float = 0.0,
        ttl_sec: float = 20.0,
    ) -> None:
        now = time.monotonic()
        msg = text.strip().upper() if text.strip() else cw_callsign_text(self.local_addr.format())
        not_before = now + max(0.0, float(delay_sec))
        expires = not_before + max(2.0, float(ttl_sec))
        ends_disconnect = (reason in ("disconnect", "peer_disconnect")) or (
            self._pending_cw_id is not None and bool(self._pending_cw_id[4])
        )
        self._pending_cw_id = (reason, msg, not_before, expires, ends_disconnect)

    def send_cw_id_now(self, text: str = "") -> None:
        """Queue an immediate raised-cosine audio CW station ID (§ 97.119(b)(1))."""
        with self._lock:
            self._queue_cw_id_locked("manual", text, delay_sec=0.0, ttl_sec=30.0)

    def set_narrow_only(self, enabled: bool) -> bool:
        """Switch ACM between 500 Hz Narrowband ladder (G0, N1..N3) and Wideband ladder (G0..G7).

        Returns False and refuses to widen if `--narrow-only` is locked or if `--unattended` is
        outside a 47 CFR § 97.221(b) ACDS wide subband.
        """
        with self._lock:
            want_narrow = bool(enabled)
            if not want_narrow:
                if self.narrow_locked:
                    self.regulatory_blocks += 1
                    self._trace("[REGULATORY] Wide mode refused: --narrow-only ceiling is locked (<=500 Hz).")
                    return False
                if self.unattended:
                    dial_hz = self.backend.get_dial_freq_hz()
                    if not self.backend.has_live_cat_freq() or dial_hz is None or not in_acds_wide_subband(dial_hz):
                        self.regulatory_blocks += 1
                        self._trace(
                            "[REGULATORY] Wide mode refused in --unattended mode: "
                            "live CAT frequency is unknown or outside § 97.221(b) ACDS wide subbands."
                        )
                        return False
            was_narrow = self.narrow_only
            self.narrow_only = want_narrow
            self._base_narrow_only = want_narrow
            self._session_forced_narrow = False
            if want_narrow != was_narrow:
                if self.narrow_only:
                    self.acm = ACMController(initial_gear="N1", min_gear="G0", max_gear="N3", narrow_only=True)
                    self.control_gear = "N1"
                else:
                    self.acm = ACMController(
                        initial_gear=self._init_initial_gear,
                        min_gear=self._init_min_gear,
                        max_gear=self._init_max_gear,
                        narrow_only=False,
                    )
                    self.control_gear = (
                        "G1" if self._init_control_gear in ("N1", "N2", "N3") else self._init_control_gear
                    )
            return True

    def _restore_base_narrow_mode(self) -> None:
        """Restore operator's base narrow/wide setting when leaving a temporarily narrow-forced unattended session."""
        if self._session_forced_narrow:
            self._session_forced_narrow = False
            self.narrow_only = self._base_narrow_only
            self.acm = ACMController(
                initial_gear=self._init_initial_gear,
                min_gear=self._init_min_gear,
                max_gear=self._init_max_gear,
                narrow_only=self.narrow_only,
            )
            self.control_gear = (
                "N1" if (self.narrow_only and self._init_control_gear not in ("G0", "N1", "N2", "N3")) else self._init_control_gear
            )

    def stream_tx_unacked_bytes(self, stream_id: int) -> int:
        """Return total untransmitted + selective-retry + currently in-flight un-ACKed app bytes on a stream."""
        with self._lock:
            st = self._streams.get(stream_id)
            queued = len(st.tx_buf) if st is not None else 0
            retry_b = sum(len(sf.raw_data) for sf in self._retry_subframes if sf.stream_id == stream_id)
            inflight = 0
            if self._in_flight is not None:
                if self._in_flight.subframes:
                    inflight = sum(len(sf.raw_data) for sf in self._in_flight.subframes if sf.stream_id == stream_id)
                elif self._in_flight.frame.ftype == FrameType.DATA and self._in_flight.frame.stream_id == stream_id:
                    inflight = self._in_flight.raw_payload_len
            return queued + retry_b + inflight

    def disconnect(self) -> None:
        emit_idle = False
        with self._lock:
            if self.state == "DISCONNECTING":
                return
            if self.peer_addr is None:
                if self.state != "IDLE":
                    self._finish_disconnect_to_idle_locked()
                    emit_idle = True
            else:
                was_connected = self.state == "CONNECTED"
                self._purge_session_control_tx_locked()
                self.state = "DISCONNECTING"
                if self.session_id != 0:
                    self._last_disconnected_session = (self.peer_addr.format(), int(self.session_id), time.monotonic())
                seq = self._alloc_seq()
                frame = L2Frame(
                    ftype=FrameType.DISCONNECT,
                    src=self._session_local_addr(),
                    dst=self.peer_addr,
                    seq=seq,
                    session_id=self.session_id,
                    flags=make_flags(eot_id=True),
                    meta={"id": f"DE {self.local_addr.format()} SK"},
                )
                self._queue_control_tx(
                    frame,
                    self.control_gear,
                    self.session_carrier_hz,
                    session_bound=was_connected,
                    ends_disconnect=True,
                )
                self._in_flight = None
        if emit_idle:
            self._emit_state()

    def open_stream(
        self,
        stream_id: int,
        name: str = "",
        compressible: bool = True,
        urgent: bool = False,
        resume_offset: int = 0,
    ) -> StreamState:
        with self._lock:
            st = self._streams.get(stream_id)
            if st is None:
                st = StreamState(
                    stream_id=stream_id,
                    name=name,
                    compressible=compressible,
                    urgent=urgent,
                    tx_offset=resume_offset,
                    tx_acked_offset=resume_offset,
                    rx_offset=resume_offset,
                )
                self._streams[stream_id] = st
            else:
                st.name = name or st.name
                st.compressible = compressible
                st.urgent = urgent
                if resume_offset > 0:
                    st.tx_offset = resume_offset
                    st.tx_acked_offset = resume_offset
                    st.tx_closed = False
                elif st.tx_closed and len(st.tx_buf) == 0:
                    # Allow clean back-to-back transfers on the same stream_id (e.g. multiple files on Stream #2)
                    st.tx_offset = 0
                    st.tx_acked_offset = 0
                    st.tx_closed = False
                    st.tx_epoch ^= 1
            return st

    def send_stream_data(
        self,
        stream_id: int,
        data: bytes,
        fin: bool = False,
        urgent: bool | None = None,
        compressible: bool | None = None,
    ) -> int:
        """Enqueue cleartext application bytes onto a multiplexed reliable stream."""
        with self._lock:
            dec = evaluate_tx_policy(
                unattended=self.unattended,
                narrow_locked=self.narrow_locked,
                dial_hz=self.backend.get_dial_freq_hz(),
                has_live_cat=self.backend.has_live_cat_freq(),
                gear_id=self.acm.current_gear.gear_id,
                carrier_hz=USB_CARRIER_HZ,
                tx_kind="data",
                stream_id=int(stream_id),
                is_interrogation_reply=(self.connect_originator == "remote"),
            )
            if not dec.allowed and int(stream_id) == int(StreamID.VOICE):
                self.regulatory_blocks += 1
                self._trace(f"[REGULATORY] {dec.reason}")
                raise ValueError(dec.reason)
            st = self._streams.get(stream_id)
            if st is None:
                st = self.open_stream(
                    stream_id,
                    compressible=True if compressible is None else compressible,
                    urgent=False if urgent is None else urgent,
                )
            elif st.tx_closed and len(st.tx_buf) == 0 and self.stream_tx_unacked_bytes(stream_id) == 0:
                # Fresh transfer sent directly via send_stream_data after previous transfer completed
                st.tx_offset = 0
                st.tx_acked_offset = 0
                st.tx_closed = False
                st.tx_epoch ^= 1
            if urgent is not None:
                st.urgent = urgent
            if compressible is not None:
                st.compressible = compressible
            st.tx_buf.extend(data)
            if fin:
                st.tx_closed = True
            return len(st.tx_buf)

    def request_stream_resume(self, stream_id: int, rx_offset: int) -> None:
        """Notify peer of already-received byte offset so transfer resumes cleanly at `rx_offset`."""
        with self._lock:
            if self.peer_addr is None:
                return
            st = self.open_stream(stream_id)
            st.rx_offset = rx_offset
            frame = L2Frame(
                ftype=FrameType.STREAM_RESUME,
                src=self._session_local_addr(),
                dst=self.peer_addr,
                seq=self._alloc_seq(),
                stream_id=stream_id,
                session_id=self.session_id,
                meta={"rx_offset": int(rx_offset)},
            )
            self._queue_control_tx(frame, self.control_gear, self.session_carrier_hz, session_bound=True)

    def _get_or_create_stream_locked(self, stream_id: int) -> StreamState:
        """Return existing StreamState without mutating TX offsets/epoch/flags, or create a default one.

        Mirrors Rust `get_or_create_stream_locked`: avoids `open_stream`'s premature `tx_epoch` flip
        and `urgent`/`compressible` overwrite when called from `abort_stream` / `STREAM_RESUME`.
        """
        st = self._streams.get(stream_id)
        if st is None:
            st = StreamState(stream_id=int(stream_id), urgent=(int(stream_id) == int(StreamID.CHAT)))
            self._streams[int(stream_id)] = st
        return st

    def _queue_rx_abort_reply_locked(self, stream_id: int, next_epoch: int) -> None:
        """Queue STREAM_RESUME {abort: True, side: 'rx', epoch} unless already pending for `stream_id`."""
        if self.state != "CONNECTED" or self.peer_addr is None:
            return
        if CAP_STREAM_ABORT not in self.peer_capabilities:
            return
        for p in self._pending_control_tx:
            if (
                p.frame.ftype == FrameType.STREAM_RESUME
                and p.frame.stream_id == stream_id
                and bool(p.frame.meta.get("abort", False))
                and str(p.frame.meta.get("side", "")).strip().lower() == "rx"
            ):
                return
        frame: L2Frame | None = None
        for u in self._unacked_aborts:
            if u.frame.stream_id == stream_id and u.frame.meta.get("side") == "rx":
                frame = u.frame
                break
        if frame is None:
            frame = L2Frame(
                ftype=FrameType.STREAM_RESUME,
                src=self._session_local_addr(),
                dst=self.peer_addr,
                seq=self._alloc_seq(),
                stream_id=stream_id,
                session_id=self.session_id,
                meta={"rx_offset": 0, "abort": True, "side": "rx", "epoch": int(next_epoch) & 1},
            )
        self._queue_control_tx(frame, self.control_gear, self.session_carrier_hz, session_bound=True)

    def _service_abort_retries(self, now: float) -> None:
        """Re-send a STREAM_RESUME abort not SACKed within 2 x ack_timeout_sec of leaving the control
        queue, up to MAX_ABORT_RETRIES times (Rust `service_abort_retries`)."""
        with self._lock:
            if not self._unacked_aborts:
                return
            if self.state != "CONNECTED":
                self._unacked_aborts.clear()
                return
            # Do not re-queue a STREAM_RESUME abort while a data/control frame is in flight: it
            # collides with the peer's returning SACK in half-duplex (Rust `service_abort_retries`).
            # This cannot starve retries: `_run_tick` handles the SACK (clearing `_in_flight`) before
            # calling this, and only arms the next in-flight frame later in the same tick.
            if self._in_flight is not None:
                return
            timeout = max(1.0, self.ack_timeout_sec * 2.0)
            queued = {p.frame.seq for p in self._pending_control_tx if p.frame.ftype == FrameType.STREAM_RESUME}
            keep: list[_UnackedAbort] = []
            resend: list[L2Frame] = []
            for u in self._unacked_aborts:
                if u.seq in queued:
                    u.sent_at = None
                elif u.sent_at is None:
                    u.sent_at = now
                elif now - u.sent_at >= timeout:
                    if u.retries >= MAX_ABORT_RETRIES:
                        continue
                    u.retries += 1
                    u.sent_at = None
                    resend.append(u.frame)
                keep.append(u)
            self._unacked_aborts = keep
            for f in resend:
                self._queue_control_tx(f, self.control_gear, self.session_carrier_hz, session_bound=True)

    def _remember_peer_abort_locked(self, stream_id: int, seq: int) -> None:
        if len(self._peer_abort_seqs) >= 16:
            self._peer_abort_seqs.pop(0)
        self._peer_abort_seqs.append((stream_id, seq))

    def _pending_tx_abort_locked(self, stream_id: int) -> _UnackedAbort | None:
        for u in self._unacked_aborts:
            if u.frame.stream_id == stream_id and u.frame.meta.get("side") == "tx":
                return u
        return None

    def _purge_stream_tx_locked(self, stream_id: int) -> bool:
        """Drop every pending (in-flight or retry) piece of `stream_id` after an abort.

        A DATA frame on the stream is dropped; a mixed DATA_BURST keeps its other streams'
        subframes by moving them to the front of the retry list so they are re-packed without the
        aborted data. Mirrors Rust `purge_stream_tx_locked`.
        """
        before = len(self._retry_subframes)
        self._retry_subframes = [sf for sf in self._retry_subframes if sf.stream_id != stream_id]
        removed = len(self._retry_subframes) != before
        inf = self._in_flight
        if inf is not None:
            if inf.frame.ftype == FrameType.DATA:
                hit = inf.frame.stream_id == stream_id
            elif inf.frame.ftype == FrameType.DATA_BURST:
                hit = any(sf.stream_id == stream_id for sf in inf.subframes)
            else:
                hit = False
            if hit:
                self._in_flight = None
                keep = [sf for sf in inf.subframes if sf.stream_id != stream_id]
                if keep:
                    self._retry_subframes = keep + self._retry_subframes
                removed = True
        return removed

    def abort_stream(self, stream_id: int, side: str = "tx") -> bool:
        """Abort an in-progress outgoing (`tx`) or incoming (`rx`) stream without disconnecting.

        Sends STREAM_RESUME `{rx_offset: 0, abort: True, side, epoch}`, where `epoch` is the stream
        epoch the next transfer will use. Raises `RuntimeError` while connected to a peer that does
        not advertise `CAP_STREAM_ABORT` (mirrors Rust `abort_stream`).
        """
        side_norm = str(side).strip().lower()
        if side_norm not in ("tx", "rx"):
            raise ValueError(f"'side' must be 'tx' or 'rx', got {side!r}")
        with self._lock:
            connected = self.state == "CONNECTED" and self.peer_addr is not None
            if connected and CAP_STREAM_ABORT not in self.peer_capabilities:
                raise RuntimeError(
                    "The connected station runs an older version that cannot abort a file "
                    "transfer; disconnect to stop it."
                )
            active = False
            st = self._get_or_create_stream_locked(stream_id)
            if side_norm == "tx":
                if len(st.tx_buf) > 0 or st.tx_closed or st.tx_offset > 0 or st.tx_acked_offset > 0:
                    active = True
                st.tx_buf.clear()
                st.tx_offset = 0
                st.tx_acked_offset = 0
                st.tx_closed = False
                if self._purge_stream_tx_locked(stream_id):
                    active = True
                # Fresh epoch only if the current one carried a transfer: a repeat abort with nothing
                # sent since re-sends the same epoch, so a lost first copy cannot make the second
                # look like the peer's "next" epoch (mirrors Rust abort_stream).
                if active:
                    st.tx_epoch ^= 1
                next_epoch = st.tx_epoch & 1
            else:
                if st.rx_offset > 0 or len(st.rx_ooo) > 0 or st.rx_fin_offset is not None:
                    active = True
                st.rx_offset = 0
                st.rx_fin_offset = None
                st.rx_ooo.clear()
                # Close on the aborted epoch so late bursts of the aborted file are dropped; the
                # peer restarts at rx_epoch ^ 1.
                st.rx_closed = True
                st.rx_aborted = True
                next_epoch = (st.rx_epoch & 1) ^ 1

            if connected:
                frame = L2Frame(
                    ftype=FrameType.STREAM_RESUME,
                    src=self._session_local_addr(),
                    dst=self.peer_addr,
                    seq=self._alloc_seq(),
                    stream_id=stream_id,
                    session_id=self.session_id,
                    meta={"rx_offset": 0, "abort": True, "side": side_norm, "epoch": next_epoch},
                )
                # A newer abort of the same stream side supersedes any unacknowledged older one.
                self._unacked_aborts = [
                    u
                    for u in self._unacked_aborts
                    if not (u.frame.stream_id == stream_id and u.frame.meta.get("side") == side_norm)
                ]
                self._unacked_aborts.append(_UnackedAbort(seq=frame.seq, frame=frame))
                self._queue_control_tx(frame, self.control_gear, self.session_carrier_hz, session_bound=True)
            dir_lbl = "outgoing" if side_norm == "tx" else "incoming"
            self._trace(f"[L2] Aborted {dir_lbl} stream #{stream_id}")
        if self.on_stream_abort is not None:
            self.on_stream_abort(stream_id, side_norm, "local")
        self._emit_status()
        return active

    def send_datagram(
        self,
        dst_callsign: str,
        payload: bytes,
        gear_id: str | None = None,
        stream_id: int = 0,
        seq: int | None = None,
        rv: int = 0,
        ack_req: bool = False,
        carrier_hz: float | None = None,
        backoff_ms: float = 0.0,
    ) -> int:
        """Send a connectionless FEC-only datagram (CQ, QSO, APRS, telemetry, Codec2).

        Supports:
          - Connectionless Chase HARQ repeat: pass previous `seq` with `rv=3` (+3 dB soft combine)
          - Stateless 1-shot ACK: set `ack_req=True` (peer/iGate replies with compact 32B SACK)
          - Multi-slot 500 Hz TX: set `carrier_hz` (e.g. 600, 1150, 1700, 2250 Hz)
          - Pileup contention jitter: set `backoff_ms` > 0 (delays TX by `backoff_ms` ms)
        Returns the 16-bit sequence number assigned to the datagram.
        """
        with self._lock:
            g = (gear_id or self.control_gear).upper()
            # Wide 2.8 kHz gears (G1..G7) must always be centered at 1500 Hz; only narrow 500 Hz gears
            # (G0, N1..N3) may transmit on off-center narrow slots (#16).
            c_hz = float(carrier_hz) if (carrier_hz is not None and is_narrow_gear(g)) else USB_CARRIER_HZ
            dec = evaluate_tx_policy(
                unattended=self.unattended,
                narrow_locked=self.narrow_locked,
                dial_hz=self.backend.get_dial_freq_hz(),
                has_live_cat=self.backend.has_live_cat_freq(),
                gear_id=g,
                carrier_hz=c_hz,
                tx_kind="dgram",
                stream_id=int(stream_id),
                is_interrogation_reply=False,
            )
            if not dec.allowed and (int(stream_id) == int(StreamID.VOICE) or self.narrow_locked):
                self.regulatory_blocks += 1
                self._trace(f"[REGULATORY] {dec.reason}")
                raise ValueError(dec.reason)
            dst = CallsignAddress.parse(dst_callsign)
            use_seq = int(seq) & 0xFFFF if seq is not None else self._alloc_seq()
            use_rv = max(0, min(3, int(rv)))
            frame = L2Frame(
                ftype=FrameType.DGRAM,
                src=self.local_addr,
                dst=dst,
                seq=use_seq,
                stream_id=stream_id,
                flags=make_flags(eot_id=True, ack_req=ack_req, rv=use_rv),
                payload=payload,
            )
            ready_at = time.monotonic() + max(0.0, float(backoff_ms)) / 1000.0
            ctx_dial, ctx_ignore, ctx_narrow = self._tx_context()
            self._pending_dgrams_tx.append(
                PendingDatagram(
                    frame=frame,
                    gear_id=g,
                    rv=use_rv,
                    carrier_hz=c_hz,
                    ready_at=ready_at,
                    ctx_dial_hz=ctx_dial,
                    ctx_ignore_busy=ctx_ignore,
                    ctx_narrow=ctx_narrow,
                )
            )
        self._record_tx_item(
            "queued",
            kind=f"DGRAM/{self._port_name(stream_id)}",
            seq=use_seq,
            gear=g,
            size=len(payload),
        )
        with self._lock:
            if ack_req:
                self._recent_ack_req_dgrams[use_seq] = (time.monotonic(), g)
            return use_seq

    def cancel_pending_dgrams(self) -> int:
        """Immediately cancel all queued (not-yet-transmitted) datagrams (e.g. Escape key in QSO/contest)."""
        with self._lock:
            removed = list(self._pending_dgrams_tx)
            n = len(removed)
            self._pending_dgrams_tx.clear()
        for d in removed:
            self._drop_pending_item(d, "canceled", "canceled by operator", time.monotonic())
        return n

    def set_monitor_dgrams(self, enabled: bool) -> None:
        """Enable/disable promiscuous forwarding of overheard DGRAMs addressed to other stations."""
        changed = False
        with self._lock:
            val = bool(enabled)
            if val != self.monitor_dgrams:
                self.monitor_dgrams = val
                changed = True
        if changed and self.on_status_update is not None:
            self.on_status_update(self.get_status())

    def set_narrow_slots_hz(self, slots_hz: list[float] | tuple[float, ...]) -> tuple[bool, list[float], str | None]:
        """Reconfigure active 500 Hz narrowband monitor slots live without restarting."""
        # A session on an off-center slot (e.g. S1 600 Hz) is only heard by that slot's detector:
        # never remove it mid-session, or the link goes deaf until it times out (Rust parity).
        with self._lock:
            carrier = float(self.session_carrier_hz)
            in_session = self.state != "IDLE"
        if (
            in_session
            and abs(carrier - USB_CARRIER_HZ) > 50.0
            and not any(abs(float(f) - carrier) <= 50.0 for f in slots_hz)
        ):
            return (
                False,
                list(self.backend.get_narrow_slots_hz()),
                f"Cannot remove the {carrier:.0f} Hz slot while a session is using it; "
                "change 4-Slot 500 Hz RX after the QSO ends",
            )
        setter = getattr(self.backend, "set_narrow_slots_hz", None)
        applied = setter(slots_hz) if callable(setter) else None
        if applied is None:
            return (
                False,
                list(self.backend.get_narrow_slots_hz()),
                "Live multi-slot 500 Hz RX switching is not supported by this backend",
            )
        if applied:
            self._trace(f"[RX] Multi-slot 500 Hz RX active: {', '.join(f'{f:.0f} Hz' for f in applied)}")
        else:
            self._trace("[RX] Multi-slot 500 Hz RX disabled (single-carrier 1500 Hz mode).")
        if self.on_status_update is not None:
            self.on_status_update(self.get_status())
        return True, list(applied), None

    def busy_settings(self) -> dict[str, Any]:
        """fix11: BUSY sensitivity preset / extra offset the daemon is running with (for status and the GUI)."""
        with self._busy_settings_lock:
            return {
                "busy_sensitivity": self.busy_sensitivity,
                "busy_threshold_offset_db": round(float(self.busy_threshold_offset_db), 2),
            }

    def set_busy_settings(
        self, sensitivity: Any = None, extra_offset_db: Any = None, source: str = "api"
    ) -> tuple[bool, dict[str, Any], str | None]:
        """fix11: change BUSY sensitivity / extra offset live. Returns (ok, current settings, error).

        A field left out keeps its current value. The detector applies the change at its next hop and keeps its
        adaptive learning (see `ChannelBusyDetector.request_sensitivity`).
        """
        from .rig_io import BUSY_SENSITIVITY_PRESETS, busy_sensitivity_settings

        with self._busy_settings_lock:
            preset = self.busy_sensitivity if sensitivity is None else str(sensitivity).strip().lower()
            if preset not in BUSY_SENSITIVITY_PRESETS:
                cur = {"busy_sensitivity": self.busy_sensitivity, "busy_threshold_offset_db": self.busy_threshold_offset_db}
                return False, cur, f"unknown BUSY sensitivity {preset!r} (use normal or low)"
            extra = self.busy_threshold_offset_db
            if extra_offset_db is not None:
                try:
                    extra = float(extra_offset_db)
                except (TypeError, ValueError):
                    extra = float("nan")
                if not math.isfinite(extra):
                    cur = {"busy_sensitivity": self.busy_sensitivity, "busy_threshold_offset_db": self.busy_threshold_offset_db}
                    return False, cur, "extra_offset_db must be a finite number"
                extra = max(-6.0, min(12.0, extra))  # the Setup slider range
            old = {"busy_sensitivity": self.busy_sensitivity, "busy_threshold_offset_db": round(float(self.busy_threshold_offset_db), 2)}
            self.busy_sensitivity = preset
            self.busy_threshold_offset_db = extra
            new = {"busy_sensitivity": preset, "busy_threshold_offset_db": round(float(extra), 2)}
            settings = busy_sensitivity_settings(preset, extra)
            det = getattr(getattr(self.backend, "_detector", None), "busy_detector", None)
            applied = det is not None and hasattr(det, "request_sensitivity")
            if applied:
                # inside the lock (fix11 review): concurrent calls reach the detector in the order they
                # updated the engine, so the reported settings always match the detector's.
                det.request_sensitivity(
                    float(settings["offset_db"]), int(settings["votes_needed"]), int(settings["votes_window"])
                )
        changed = old != new
        if changed:
            self._trace(
                f"[BUSY] Sensitivity {old['busy_sensitivity']} {old['busy_threshold_offset_db']:+.1f} dB -> "
                f"{preset} {extra:+.1f} dB (thresholds {float(settings['offset_db']):+.1f} dB, "
                f"{int(settings['votes_needed'])}-of-{int(settings['votes_window'])} hops)"
            )
        if self.logger is not None:
            try:
                self.logger.log_event(
                    "busy_settings_changed",
                    source=source,
                    old=old,
                    new=new,
                    changed=changed,
                    applied_to_detector=applied,
                    offset_db=round(float(settings["offset_db"]), 2),
                    votes=f"{int(settings['votes_needed'])}-of-{int(settings['votes_window'])}",
                )
            except Exception:
                pass
        return True, new, None

    def set_tx_expire(self, seconds: Any, source: str = "api") -> float | None:
        """fix11: change the pending-TX auto-expire live (None / 0 = never). Returns the effective setting."""
        old = self._expire_setting()
        with self._lock:
            self.tx_expire_sec = self._normalize_tx_expire(0.0 if seconds is None else seconds)
        new = self._expire_setting()
        if old != new:
            self._trace(f"[TX] Auto-expire pending TX: {old if old is not None else 'never'} -> {new if new is not None else 'never'}")
        if self.logger is not None:
            try:
                self.logger.log_event("tx_expire_changed", source=source, old=old, new=new, changed=old != new)
            except Exception:
                pass
        return new

    def set_ignore_busy(self, enabled: bool) -> bool:
        """Let the operator transmit although the busy detector reports activity (e.g. heavy local noise).

        Returns False and stays off in `--unattended` mode, where no operator is there to listen first.
        """
        changed = False
        with self._lock:
            if enabled and self.unattended:
                self._trace("[BUSY] Override refused: not available in --unattended mode.")
                return False
            changed = bool(enabled) != self.ignore_busy
            self.ignore_busy = bool(enabled)
        # Always echo, even when unchanged, so the operator can see the request arrived.
        self._trace(
            f"[BUSY] Operator override {'ON: listen before transmitting!' if enabled else 'OFF'}"
            + ("" if changed else " (already set)")
        )
        if changed and self.logger is not None:
            self.logger.log_event("busy_override", enabled=bool(enabled))
        # Turning the override OFF drops items queued under it: _service_tx_queue cancels any item whose
        # ctx_ignore_busy is set once ignore_busy is False ("BUSY override turned off").
        if changed and self.on_status_update is not None:
            self.on_status_update(self.get_status())
        return True

    def _queued_tx_items(self) -> list[str]:
        """Human-readable list of transmissions waiting to go out (datagrams, beacons, link data)."""
        items: list[str] = []
        with self._lock:
            for d in self._pending_dgrams_tx:
                try:
                    port = StreamID(int(d.frame.stream_id)).name
                except ValueError:
                    port = f"port {int(d.frame.stream_id)}"
                items.append(f"DGRAM/{port} seq={d.frame.seq} gear={d.gear_id}")
            for _b in self._pending_beacons_tx:
                items.append("BEACON")
            for c in self._pending_control_tx:
                if not c.session_bound:
                    items.append(f"{self._control_kind(c.frame)} seq={c.frame.seq} gear={c.gear_id}")
            if (self.state == "CONNECTING" or (self.state == "CONNECTED" and not self._session_is_narrow())) and (
                (self._in_flight is not None and not self._in_flight.is_probe)
                or bool(self._retry_subframes)
                or any(len(st.tx_buf) > 0 for st in self._streams.values())
            ):
                what = self._in_flight.frame.ftype.name if self._in_flight is not None else "DATA"
                items.append(f"{what} (link with {self.peer_addr.format() if self.peer_addr else 'peer'})")
        return items

    @staticmethod
    def _normalize_tx_expire(value: Any) -> float:
        """Seconds a held transmission may wait before it is dropped; 0.0 means never expire.

        Blank, negative, zero, NaN and infinite values all mean "never expire".
        """
        try:
            v = float(value)
        except (TypeError, ValueError):
            return 0.0
        if v != v or v <= 0.0 or v == float("inf"):
            return 0.0
        return max(1.0, v)  # sub-second expiry is never intended; the GUI enforces >= 1 s too

    def _expire_setting(self) -> float | None:
        """The expiry in use for logs: seconds, or None when messages never auto-expire."""
        return self.tx_expire_sec if self.tx_expire_sec > 0.0 else None

    def _track_busy_hold(self, now: float, held: bool) -> None:
        """Log when listen-before-talk starts, keeps, or ends holding queued transmissions."""
        queued = self._queued_tx_items() if held or self._busy_hold_started > 0.0 else []
        holding = held and bool(queued)
        levels = busy_levels(self.backend) if holding or self._busy_hold_started > 0.0 else {}
        if holding and self._busy_hold_started <= 0.0:
            self._busy_hold_started = now
            self._busy_hold_logged = now
            self._busy_hold_items = queued
            self._busy_hold_log("TX held by BUSY", 0.0, queued, levels)
        elif holding and now - self._busy_hold_logged >= 5.0:
            self._busy_hold_logged = now
            self._busy_hold_items = queued
            self._busy_hold_log("TX still held by BUSY", now - self._busy_hold_started, queued, levels)
        elif not holding and self._busy_hold_started > 0.0:
            held_sec = now - self._busy_hold_started
            if held:
                reason = "nothing queued any more"
            elif self.ignore_busy:
                reason = "released by operator override"
            else:
                reason = "channel clear"
            items = self._busy_hold_items
            self._busy_hold_started = 0.0
            self._busy_hold_items = []
            self._busy_hold_log(f"TX hold ended ({reason})", held_sec, items, levels)

    def _busy_hold_log(self, what: str, held_sec: float, items: list[str], levels: dict[str, Any]) -> None:
        desc = "; ".join(items[:4]) + (f"; +{len(items) - 4} more" if len(items) > 4 else "")
        override = "on" if self.ignore_busy else "off"
        self._trace(f"[BUSY] {what}: {desc} — held {held_sec:.1f}s, override {override}{format_busy_levels(levels)}")
        if self.logger is not None:
            self.logger.log_event(
                "tx_busy_hold",
                what=what,
                queued=items,
                held_sec=round(held_sec, 2),
                ignore_busy=bool(self.ignore_busy),
                expire_sec=self._expire_setting(),
                **levels,
            )

    def busy_hold_status(self) -> dict[str, Any]:
        if self._busy_hold_started <= 0.0:
            return {"tx_waiting_busy": False, "tx_waiting_desc": None, "tx_waiting_sec": None}
        queued = self._queued_tx_items()
        desc = "; ".join(queued[:3]) + (f"; +{len(queued) - 3} more" if len(queued) > 3 else "")
        return {
            "tx_waiting_busy": True,
            "tx_waiting_desc": desc or None,
            "tx_waiting_sec": round(max(0.0, time.monotonic() - self._busy_hold_started), 1),
        }

    # ------------------------------------------------------------------
    # Pending TX queue: busy-hold expiry, stale-context drop, operator TX Hold, per-item status
    # ------------------------------------------------------------------

    def _dial_cached_hz(self) -> float | None:
        """Last known CAT dial without touching rigctld (falls back to manual freq only without CAT)."""
        sim_cat = getattr(self.backend, "simulated_cat_freq_hz", None)
        if sim_cat is not None and sim_cat > 0:
            return float(sim_cat)
        cat = getattr(self.backend, "_cat", None)
        if cat is not None:
            f = getattr(cat, "_freq_hz", None)
            if f is not None and f > 0:
                return float(f)
            if getattr(getattr(cat, "ptt", None), "supports_cat", False):
                return None
        f = getattr(self.backend, "_manual_freq_hz", None)
        return float(f) if f else None

    def _check_busy_context(self) -> None:
        """QSY of >= 100 Hz (or a band change) or a wide/narrow change: the busy detector's learned noise
        baselines belong to the old channel, so drop them and use the fixed thresholds until relearned."""
        dial, narrow = self._dial_cached_hz(), bool(self.narrow_only)
        prev = self._busy_ctx
        if prev is None:
            self._busy_ctx = (dial, narrow)
            det = getattr(getattr(self.backend, "_detector", None), "busy_detector", None)
            key = _busy_band_key(dial, narrow)
            if key is not None and det is not None and hasattr(det, "request_band_context"):
                # fix11: remember which band the initial learning belongs to (no reset here).
                det.request_band_context(key, initial=True)
            return
        # Compare with the dial the baseline was learned on (not last tick's), so tuning in small steps
        # still triggers once it adds up to 100 Hz. A CAT blip (dial unknown) keeps the anchor.
        p_dial, p_narrow = prev
        if p_dial is None and dial is not None:
            p_dial = dial
            self._busy_ctx = (dial, p_narrow)
            # fix11 (review): CAT reported no dial on the first tick; record the starting band now.
            det = getattr(getattr(self.backend, "_detector", None), "busy_detector", None)
            key = _busy_band_key(dial, p_narrow)
            if key is not None and det is not None and hasattr(det, "request_band_context"):
                det.request_band_context(key, initial=True)
        moved = dial is not None and p_dial is not None and abs(dial - p_dial) >= BUSY_RELEARN_QSY_HZ
        if moved or narrow != p_narrow:
            new_dial = dial if dial is not None else p_dial
            self._busy_ctx = (new_dial, narrow)
            reset = getattr(self.backend, "reset_busy_baseline", None)
            if callable(reset):
                try:
                    # fix11: pass the band so the detector can park / restore per-band learned noise models.
                    if "band" in inspect.signature(reset).parameters:
                        reset(band=_busy_band_key(new_dial, narrow))
                    else:
                        reset()
                except Exception:
                    pass
            why = f"QSY {p_dial / 1e6:.4f} -> {dial / 1e6:.4f} MHz" if moved else "mode changed (wide/narrow)"  # type: ignore[operator]
            self._trace(f"[BUSY] {why}: relearning the noise baseline (or restoring this band's)")
            if self.logger is not None:
                # fix11: logged for every dial change the engine sees, whatever made it (GUI QSY, CAT poll after
                # an external rigctl F / radio knob), so sweeps and band changes show up in the session log.
                try:
                    self.logger.log_event(
                        "dial_changed",
                        old_freq_hz=None if p_dial is None else round(float(p_dial), 1),
                        new_freq_hz=None if new_dial is None else round(float(new_dial), 1),
                        old_band=_busy_band_key(p_dial, p_narrow),
                        new_band=_busy_band_key(new_dial, narrow),
                        reason="qsy" if moved else "mode",
                    )
                except Exception:
                    pass

    def _tx_context(self) -> tuple[float | None, bool, bool]:
        return (self._dial_cached_hz(), bool(self.ignore_busy), bool(self.narrow_only))

    def _emit_status(self) -> None:
        cb = self.on_status_update
        if cb is not None:
            try:
                cb(self.get_status())
            except Exception:
                pass

    @staticmethod
    def _port_name(stream_id: int) -> str:
        try:
            return StreamID(int(stream_id)).name
        except ValueError:
            return f"port {int(stream_id)}"

    @staticmethod
    def _control_kind(frame: L2Frame) -> str:
        return f"CTRL/{frame.ftype.name}"

    def _queue_control_tx(
        self,
        frame: L2Frame,
        gear_id: str,
        carrier_hz: float,
        *,
        session_bound: bool = False,
        is_interrogation_reply: bool = False,
        expect_peer_followup: bool = False,
        ends_disconnect: bool = False,
        is_periodic_id: bool = False,
    ) -> None:
        with self._lock:
            ctx_dial, ctx_ignore, ctx_narrow = self._tx_context()
            self._pending_control_tx.append(
                PendingControl(
                    frame=frame,
                    gear_id=gear_id,
                    carrier_hz=float(carrier_hz),
                    session_bound=session_bound,
                    is_interrogation_reply=is_interrogation_reply,
                    expect_peer_followup=expect_peer_followup,
                    ends_disconnect=ends_disconnect,
                    is_periodic_id=is_periodic_id,
                    ctx_dial_hz=ctx_dial,
                    ctx_ignore_busy=ctx_ignore,
                    ctx_narrow=ctx_narrow,
                )
            )
            self._tx_event_seq += 1

    def _dgram_label(self, d: PendingDatagram) -> str:
        return f"DGRAM/{self._port_name(d.frame.stream_id)} seq={d.frame.seq} gear={d.gear_id}"

    def _record_tx_item(
        self,
        state: str,
        *,
        kind: str,
        seq: int,
        gear: str,
        size: int,
        reason: str = "",
        held_sec: float = 0.0,
        dur_sec: float | None = None,
    ) -> None:
        """Record a per-item TX state change for the GUI (status) and the session JSONL."""
        from datetime import datetime, timezone

        rec = {
            "utc": datetime.now(timezone.utc).strftime("%H:%M:%SZ"),
            "state": state,
            "item_kind": kind,
            "seq": int(seq),
            "gear": gear,
            "bytes": int(size),
            "held_sec": round(float(held_sec), 1),
            "dur_sec": None if dur_sec is None else round(float(dur_sec), 2),
            "reason": reason,
            "expire_sec": self._expire_setting(),
        }
        with self._lock:
            self._tx_history.append(rec)
            if len(self._tx_history) > 200:
                del self._tx_history[: len(self._tx_history) - 200]
            self._tx_event_seq += 1
        if self.logger is not None:
            self.logger.log_event("tx_item", **rec)

    def _drop_pending_item(
        self,
        item: PendingDatagram | PendingBeacon | PendingControl,
        state: str,
        reason: str,
        now: float,
    ) -> None:
        held = (now - item.held_since) if item.held_since is not None else 0.0
        if isinstance(item, PendingDatagram):
            kind, seq, gear, size = (
                f"DGRAM/{self._port_name(item.frame.stream_id)}",
                item.frame.seq,
                item.gear_id,
                len(item.frame.payload),
            )
        elif isinstance(item, PendingBeacon):
            kind, seq, gear, size = "BEACON", item.seq_num, "G0" if item.narrow_mode else "G1", 0
        else:
            kind, seq, gear, size = (
                self._control_kind(item.frame),
                item.frame.seq,
                item.gear_id,
                len(item.frame.payload),
            )
            with self._lock:
                if (item.frame.ftype == FrameType.DISCONNECT or item.ends_disconnect) and self.state == "DISCONNECTING":
                    self._finish_disconnect_to_idle_locked()
                    self._emit_state()
                elif item.frame.ftype == FrameType.ID_FRAME:
                    # § 97.119: never disarm the ID timer because a queued ID was dropped. It stays due
                    # (tx_since_last_id is untouched); re-queue after a short back-off.
                    self._id_retry_after = max(self._id_retry_after, now + ID_DROP_RETRY_SEC)
        self._trace(f"[TX QUEUE] {state.upper()}: {kind} seq={seq} — {reason}")
        self._record_tx_item(state, kind=kind, seq=seq, gear=gear, size=size, reason=reason, held_sec=held)

    def _service_tx_queue(self, now: float, busy_held: bool) -> None:
        """Expire or drop held/stale queued transmissions; runs before and after RX on every tick."""
        blocked = busy_held or self.tx_hold
        drops: list[tuple[PendingDatagram | PendingBeacon | PendingControl, str, str]] = []
        cw_disc_emit_state = False
        with self._lock:
            dial, cur_ignore, cur_narrow = self._tx_context()
            for queue_ in (self._pending_dgrams_tx, self._pending_beacons_tx, self._pending_control_tx):
                keep = []
                for item in queue_:
                    is_ctrl = isinstance(item, PendingControl)
                    if is_ctrl:
                        item_blocked = self.tx_hold or (
                            self._burst_active_near(item.carrier_hz, is_narrow_gear(item.gear_id))
                            if item.session_bound
                            else busy_held
                        )
                    else:
                        item_blocked = blocked
                    if item.ctx_dial_hz is None and dial is not None and item.held_since is None:
                        item.ctx_dial_hz = dial
                    if cur_ignore and not item.ctx_ignore_busy:
                        item.ctx_ignore_busy = True
                    if item_blocked and item.held_since is None:
                        item.held_since = now
                        if item.ctx_dial_hz is None:
                            item.ctx_dial_hz = dial
                        item.ctx_ignore_busy = item.ctx_ignore_busy or cur_ignore
                        item.ctx_narrow = cur_narrow
                        wait_reason = "TX Hold" if self.tx_hold else "channel busy"
                        if isinstance(item, PendingDatagram):
                            self._record_tx_item(
                                "waiting",
                                kind=f"DGRAM/{self._port_name(item.frame.stream_id)}",
                                seq=item.frame.seq,
                                gear=item.gear_id,
                                size=len(item.frame.payload),
                                reason=wait_reason,
                            )
                        elif isinstance(item, PendingBeacon):
                            self._record_tx_item(
                                "waiting",
                                kind="BEACON",
                                seq=item.seq_num,
                                gear="G0" if item.narrow_mode else "G1",
                                size=0,
                                reason=wait_reason,
                            )
                        else:
                            self._tx_event_seq += 1
                    reason = ""
                    state = ""
                    if item.held_since is not None:
                        held = now - item.held_since
                        timeout = self.tx_expire_sec
                        if timeout > 0.0 and held >= timeout:
                            state = "expired"
                            reason = f"channel stayed busy {timeout:.0f} s" if not self.tx_hold else f"TX Hold / busy for {timeout:.0f} s"
                        elif is_ctrl and (item.ends_disconnect or item.frame.ftype == FrameType.DISCONNECT):
                            cap = DISCONNECT_MAX_HOLD_SEC if item.ends_disconnect else STALE_DISCONNECT_MAX_HOLD_SEC
                            if held >= cap:
                                # Bounded even with auto-expire off: otherwise a DISCONNECT held by BUSY/TX Hold
                                # leaves the engine in DISCONNECTING forever. Dropping it ends the session locally.
                                state = "expired"
                                reason = f"DISCONNECT held {cap:.0f} s; session closed locally"
                    if not state:
                        if (
                            item.ctx_dial_hz is not None
                            and dial is not None
                            and abs(dial - item.ctx_dial_hz) >= 100.0
                        ):
                            state = "canceled"
                            reason = f"frequency changed ({item.ctx_dial_hz / 1e6:.4f} -> {dial / 1e6:.4f} MHz)"
                        elif item.ctx_narrow != cur_narrow:
                            state = "canceled"
                            reason = "mode changed (wide/narrow)"
                        elif item.ctx_ignore_busy and not cur_ignore:
                            state = "canceled"
                            reason = "BUSY override turned off"
                    if state:
                        drops.append((item, state, reason))
                    else:
                        keep.append(item)
                queue_[:] = keep
            # Expire pending CW ID even under tx_hold so DISCONNECTING never wedges.
            if self._pending_cw_id is not None and now > self._pending_cw_id[3]:
                is_disc_cw = bool(self._pending_cw_id[4])
                self._pending_cw_id = None
                if is_disc_cw and self.state == "DISCONNECTING":
                    self._finish_disconnect_to_idle_locked()
                    cw_disc_emit_state = True
        if cw_disc_emit_state:
            self._emit_state()
        for item, state, reason in drops:
            self._drop_pending_item(item, state, reason, now)  # also traces the drop
        if drops:
            self._emit_status()

    def set_tx_hold(self, enabled: bool) -> bool:
        """Operator TX Hold: while on, nothing new is keyed and queued items stay pending (any auto-expire timer keeps running).

        Turning it on during a burst aborts that burst and drops PTT.
        """
        enabled = bool(enabled)
        with self._lock:
            changed = enabled != self.tx_hold
            self.tx_hold = enabled
            inhibit = getattr(self.backend, "set_tx_inhibit", None)
            if inhibit is not None:
                inhibit(enabled)
        if changed:
            self._trace(f"[TX QUEUE] TX Hold {'ON: nothing will key; queued items stay pending' if enabled else 'OFF'}")
            if self.logger is not None:
                self.logger.log_event("tx_hold", enabled=enabled)
            if enabled:
                abort = getattr(self.backend, "abort_tx", None)
                if abort is not None and self.backend.is_tx_active():
                    try:
                        abort()
                        self._trace("[TX QUEUE] TX Hold aborted the burst in progress and dropped PTT")
                    except Exception as exc:  # never let an abort failure crash the API thread
                        self._trace(f"[TX QUEUE] TX Hold abort failed: {exc}")
        return self.tx_hold

    def is_calibrating_tx(self) -> bool:
        return bool(self._calibrating_tx)

    def set_dial_freq_hz(self, freq_hz: float) -> tuple[bool, str, float | None]:
        """QSY transceiver via CAT when active, or update manual dial frequency otherwise.

        Refuses while transmitting or calibrating TX so PTT never hot-switches VFO.
        On success, resets the adaptive busy-detector baseline if QSY >= 100 Hz and
        drops any stale held queued TX bound to the previous channel.
        Returns `(ok, detail, current_dial_freq_hz)` where `detail` is `"cat"`,
        `"manual"`, or a human-readable refusal/error message.
        """
        if self._calibrating_tx or self.backend.is_tx_active():
            return False, "Cannot QSY while transmitting or calibrating TX", self.backend.get_dial_freq_hz()
        ok, detail = self.backend.set_dial_freq_hz(freq_hz)
        actual = self.backend.get_dial_freq_hz()
        if ok:
            self._check_busy_context()
            self._service_tx_queue(time.monotonic(), busy_held=False)
            shown = actual if actual is not None else float(freq_hz)
            self._trace(f"[QSY] Tuned to {shown / 1e6:.4f} MHz ({detail})")
            if self.logger is not None:
                self.logger.log_event("qsy", freq_hz=round(float(shown), 1), source=detail)
            return True, detail, actual
        self._trace(f"[QSY] Refused/failed ({float(freq_hz) / 1e6:.4f} MHz): {detail}")
        return False, detail, actual

    def set_tx_gain(self, gain: float) -> float:
        """Update digital TX gain live on the backend (clamped to 0.05..1.00)."""
        setter = getattr(self.backend, "set_tx_gain", None)
        if callable(setter):
            applied = float(setter(gain))
        else:
            applied = max(0.05, min(1.0, float(gain)))
            self.backend.tx_gain = applied
        self._trace(f"[TX] Digital TX gain set to {applied:.2f}")
        self._emit_status()
        return applied

    def start_calibrate_tx(
        self,
        mode: str = "burst_g4",
        *,
        duration_sec: float | None = None,
        gain: float | None = None,
    ) -> tuple[bool, dict[str, Any]]:
        """Start continuous live TX calibration (`burst_g4` or `tone`) bounded by `PttWatchdog`."""
        if self.unattended:
            return False, {"error": "CALIBRATE_TX is disabled in --unattended mode"}
        if self.tx_hold:
            return False, {"error": "CALIBRATE_TX is blocked while TX Hold is enabled"}
        m = str(mode or "burst_g4").strip().lower()
        if m not in ("burst_g4", "tone"):
            return False, {"error": f"Unsupported CALIBRATE_TX mode: {mode!r}"}
        with self._lock:
            if self._stopping:
                return False, {"error": "Modem is stopping"}
            if self._calibrating_tx or self.backend.is_tx_active():
                return False, {"error": "Transmitter is already active"}
        cal_gear = "N1" if self.narrow_only else "G4"
        dec = evaluate_tx_policy(
            unattended=False,
            narrow_locked=self.narrow_locked,
            dial_hz=self.backend.get_dial_freq_hz(),
            has_live_cat=self.backend.has_live_cat_freq(),
            gear_id=cal_gear,
            carrier_hz=float(USB_CARRIER_HZ),
            tx_kind="dgram",
            is_interrogation_reply=False,
        )
        if not dec.allowed:
            return False, {"error": dec.reason}
        if gain is not None:
            setter = getattr(self.backend, "set_tx_gain", None)
            if callable(setter):
                setter(gain)
            else:
                self.backend.tx_gain = max(0.05, min(1.0, float(gain)))
        wd_fn = getattr(self.backend, "get_tx_timeout_sec", None)
        wd_sec = float(wd_fn()) if callable(wd_fn) else 25.0
        req_dur = min(15.0, wd_sec) if duration_sec is None else float(duration_sec)
        max_sec = max(1.0, min(req_dur, wd_sec))
        loop_audio, cal_gear = build_calibration_waveform(
            m,
            callsign=self.local_addr.format(),
            narrow_only=self.narrow_only,
            phy=self.phy,
        )
        with self._lock:
            if self._stopping or self.tx_hold or self._calibrating_tx or self.backend.is_tx_active():
                return False, {"error": "Transmitter is already active"}
            self._calibrating_tx = True
            self._cal_mode = m

        def _cal_worker() -> None:
            res: dict[str, Any] = {"keyed": False, "aborted": True, "elapsed_sec": 0.0, "timed_out": False}
            try:
                self._trace(
                    f"[CALIBRATE] Live TX started (mode={m}, gear={cal_gear}, max={max_sec:.1f}s, "
                    f"tx_gain={float(getattr(self.backend, 'tx_gain', 1.0)):.2f})"
                )
                if self.on_ptt_change is not None:
                    try:
                        self.on_ptt_change(True)
                    except Exception:
                        pass
                self._emit_status()
                cont = getattr(self.backend, "transmit_continuous", None)
                if callable(cont):
                    res = cont(loop_audio, max_sec=max_sec)
                else:
                    self.backend.transmit(np.zeros(1, dtype=np.complex64), loop_audio)
                    res = {
                        "keyed": bool(getattr(self.backend, "was_tx_keyed", lambda: True)()),
                        "aborted": bool(getattr(self.backend, "was_tx_aborted", lambda: False)()),
                        "elapsed_sec": round(len(loop_audio) / AUDIO_FS_HZ, 2),
                        "timed_out": False,
                    }
            except Exception as exc:
                self._trace(f"[CALIBRATE] TX error: {exc}")
            finally:
                with self._lock:
                    self._calibrating_tx = False
                    self._cal_mode = None
                if self.on_ptt_change is not None:
                    try:
                        self.on_ptt_change(False)
                    except Exception:
                        pass
                # § 97.119: any RF emission arms the 10-minute ID timer without crediting an explicit ID.
                if res.get("keyed"):
                    self.id_tracker.record_tx(included_explicit_id=False)
                self._trace(
                    f"[CALIBRATE] Live TX stopped (mode={m}, elapsed={res.get('elapsed_sec', 0.0):.2f}s, "
                    f"timed_out={bool(res.get('timed_out', False))})"
                )
                self._emit_status()

        th = threading.Thread(target=_cal_worker, name="ohf-calibrate-tx", daemon=True)
        self._cal_thread = th
        th.start()
        return True, {
            "mode": m,
            "gear": cal_gear,
            "duration_sec": round(max_sec, 2),
            "max_sec": round(max_sec, 2),
            "tx_gain": round(float(getattr(self.backend, "tx_gain", 1.0)), 3),
        }

    def stop_calibrate_tx(self) -> None:
        """Immediately halt live calibration TX (or any active TX) and drop PTT."""
        abort_fn = getattr(self.backend, "abort_tx", None)
        if callable(abort_fn):
            abort_fn()
        th = self._cal_thread
        if th is not None and th is not threading.current_thread() and th.is_alive():
            th.join(timeout=1.5)

    def cancel_pending_tx(self, seq: int | None = None, kind: str | None = None) -> int:
        """Cancel one queued transmission (by seq and optional kind) or every pending transmission."""
        now = time.monotonic()
        removed: list[PendingDatagram | PendingBeacon | PendingControl] = []
        norm_kind = kind.strip().upper() if kind else None
        with self._lock:
            if seq is None:
                removed.extend(self._pending_dgrams_tx)
                removed.extend(self._pending_beacons_tx)
                removed.extend(self._pending_control_tx)
                self._pending_dgrams_tx.clear()
                self._pending_beacons_tx.clear()
                self._pending_control_tx.clear()
            else:
                target = int(seq)
                if norm_kind is None or norm_kind.startswith("DGRAM"):
                    keep_d = []
                    for d in self._pending_dgrams_tx:
                        d_kind = f"DGRAM/{self._port_name(d.frame.stream_id)}".upper()
                        kind_ok = norm_kind is None or norm_kind in ("DGRAM", d_kind)
                        if d.frame.seq == target and kind_ok and not removed:
                            removed.append(d)
                        else:
                            keep_d.append(d)
                    self._pending_dgrams_tx[:] = keep_d
                if (norm_kind is None and not removed) or norm_kind == "BEACON":
                    keep_b = []
                    for b in self._pending_beacons_tx:
                        if b.seq_num == target and not removed:
                            removed.append(b)
                        else:
                            keep_b.append(b)
                    self._pending_beacons_tx[:] = keep_b
                if (norm_kind is None and not removed) or (
                    norm_kind is not None and norm_kind != "BEACON" and not norm_kind.startswith("DGRAM")
                ):
                    keep_c = []
                    for c in self._pending_control_tx:
                        c_kind = self._control_kind(c.frame).upper()
                        kind_ok = norm_kind is None or c_kind == norm_kind
                        if c.frame.seq == target and kind_ok and not removed:
                            removed.append(c)
                        else:
                            keep_c.append(c)
                    self._pending_control_tx[:] = keep_c
        for item in removed:
            self._drop_pending_item(item, "canceled", "canceled by operator", now)
        if removed:
            self._emit_status()
        return len(removed)

    def clear_tx_queue(self, reason: str) -> int:
        return self._clear_tx_queue_reason(reason)

    def _clear_tx_queue_reason(self, reason: str) -> int:
        now = time.monotonic()
        with self._lock:
            removed: list[PendingDatagram | PendingBeacon | PendingControl] = (
                list(self._pending_dgrams_tx) + list(self._pending_beacons_tx) + list(self._pending_control_tx)
            )
            self._pending_dgrams_tx.clear()
            self._pending_beacons_tx.clear()
            self._pending_control_tx.clear()
            self._active_tx_item = None
        for item in removed:
            self._drop_pending_item(item, "canceled", reason, now)
        return len(removed)

    def tx_queue_status(self) -> dict[str, Any]:
        now = time.monotonic()
        pending: list[dict[str, Any]] = []
        with self._lock:
            if self._active_tx_item is not None:
                pending.append(dict(self._active_tx_item))
            for d in self._pending_dgrams_tx:
                held = (now - d.held_since) if d.held_since is not None else 0.0
                waiting = d.held_since is not None
                left = None
                if waiting and self.tx_expire_sec > 0.0:
                    left = max(0.0, self.tx_expire_sec - held)
                pending.append(
                    {
                        "kind": f"DGRAM/{self._port_name(d.frame.stream_id)}",
                        "seq": int(d.frame.seq),
                        "gear": d.gear_id,
                        "bytes": len(d.frame.payload),
                        "state": "waiting" if waiting else "queued",
                        "reason": ("TX Hold" if self.tx_hold else "channel busy") if waiting else "",
                        "held_sec": round(held, 1),
                        "expires_in_sec": None if left is None else round(left, 1),
                    }
                )
            for b in self._pending_beacons_tx:
                held = (now - b.held_since) if b.held_since is not None else 0.0
                left = None
                if b.held_since is not None and self.tx_expire_sec > 0.0:
                    left = max(0.0, self.tx_expire_sec - held)
                pending.append(
                    {
                        "kind": "BEACON",
                        "seq": int(b.seq_num),
                        "gear": "G0" if b.narrow_mode else "G1",
                        "bytes": 0,
                        "state": "waiting" if b.held_since is not None else "queued",
                        "reason": ("TX Hold" if self.tx_hold else "channel busy") if b.held_since is not None else "",
                        "held_sec": round(held, 1),
                        "expires_in_sec": None if left is None else round(left, 1),
                    }
                )
            for c in self._pending_control_tx:
                held = (now - c.held_since) if c.held_since is not None else 0.0
                waiting = c.held_since is not None
                left = None
                if waiting and self.tx_expire_sec > 0.0:
                    left = max(0.0, self.tx_expire_sec - held)
                pending.append(
                    {
                        "kind": self._control_kind(c.frame),
                        "seq": int(c.frame.seq),
                        "gear": c.gear_id,
                        "bytes": len(c.frame.payload),
                        "state": "waiting" if waiting else "queued",
                        "reason": ("TX Hold" if self.tx_hold else "channel busy") if waiting else "",
                        "held_sec": round(held, 1),
                        "expires_in_sec": None if left is None else round(left, 1),
                    }
                )
            history = list(self._tx_history[-50:])
        return {
            "tx_hold": bool(self.tx_hold),
            "tx_expire_sec": self._expire_setting(),
            "tx_pending": pending,
            "tx_history": history,
        }

    def is_tx_held(self) -> bool:
        """True if listen-before-talk is holding back transmissions right now."""
        if self.ignore_busy:
            return self.backend.is_burst_active()
        return self.backend.is_rx_active()

    def is_burst_active(self) -> bool:
        """True while an active Open-HF preamble/burst capture is in progress."""
        return bool(self.backend.is_burst_active())

    def _session_is_narrow(self) -> bool:
        """True while this session runs on a 500 Hz narrow slot rather than the Wide passband."""
        return bool(self.narrow_only or is_narrow_gear(self.control_gear))

    def _burst_active_near(self, carrier_hz: float, narrow: bool) -> bool:
        near = getattr(self.backend, "is_burst_active_near", None)
        if near is None:
            return bool(self.backend.is_burst_active())
        return bool(near(float(carrier_hz), bool(narrow)))

    def _session_burst_active(self) -> bool:
        """An incoming burst overlapping *our* session band (#62): a QSO on another narrow slot of the
        same passband must not hold our SACKs, teardown, or DATA."""
        with self._lock:
            carrier, narrow = float(self.session_carrier_hz), self._session_is_narrow()
        return self._burst_active_near(carrier, narrow)

    def _connected_data_held(self) -> bool:
        """Hold for Connected-session DATA (#62). A narrow session ignores passband BUSY and defers only
        to a burst on its own slot; a Wide session fills the passband, so it keeps full LBT."""
        with self._lock:
            narrow = self._session_is_narrow()
        return self._session_burst_active() if narrow else self.is_tx_held()

    def _eot_id_owed(self) -> bool:
        """True if ending the session now owes a § 97.119 EOT ID (mirrors `_queue_eot_id_locked`)."""
        if self.cw_id_enabled:
            return bool(self._session_had_tx or self.id_tracker.id_due_eot())
        return bool(self.id_tracker.id_due_eot())

    def is_tx_active(self) -> bool:
        """True while PTT/TX audio playback is actively keyed."""
        return bool(self.backend.is_tx_active())

    def configure_beacon(
        self,
        grid: str = "",
        pwr_dbm: int = 37,
        interval_sec: float = 0.0,
        caps: int = 0,
        narrow_mode: bool = True,
        carrier_hz: float = USB_CARRIER_HZ,
    ) -> dict[str, Any]:
        """Configure optional LBT-gated periodic Header-Only Micro-Beacons (interval_sec <= 0 disables)."""
        with self._lock:
            iv = max(0.0, float(interval_sec))
            self._beacon_cfg.update(
                {
                    "enabled": iv > 0.0,
                    "grid": grid.strip(),
                    "pwr_dbm": max(0, min(63, int(pwr_dbm))),
                    "caps": int(caps) & 0xFF,
                    "interval_sec": iv,
                    "narrow_mode": bool(narrow_mode),
                    "carrier_hz": float(carrier_hz),
                    "next_tx_mono": time.monotonic() + iv * random.uniform(0.9, 1.1) if iv > 0.0 else 0.0,
                }
            )
            return dict(self._beacon_cfg)

    def send_beacon_now(
        self,
        grid: str | None = None,
        pwr_dbm: int | None = None,
        caps: int | None = None,
        narrow_mode: bool | None = None,
        carrier_hz: float | None = None,
    ) -> int:
        """Queue an immediate L1 Header-Only Micro-Beacon (2.60 s Narrow G0 / 0.44 s Wide)."""
        with self._lock:
            self._beacon_seq = (self._beacon_seq + 1) & 0xFF
            bseq = self._beacon_seq
            use_narrow = bool(narrow_mode if narrow_mode is not None else self._beacon_cfg.get("narrow_mode", True))
            ctx_dial, ctx_ignore, ctx_narrow = self._tx_context()
            self._pending_beacons_tx.append(
                PendingBeacon(
                    grid=(grid if grid is not None else str(self._beacon_cfg.get("grid", ""))).strip(),
                    pwr_dbm=max(0, min(63, int(pwr_dbm if pwr_dbm is not None else self._beacon_cfg.get("pwr_dbm", 37)))),
                    caps=(int(caps) if caps is not None else int(self._beacon_cfg.get("caps", 0))) & 0xFF,
                    seq_num=bseq,
                    narrow_mode=use_narrow,
                    carrier_hz=float(carrier_hz if carrier_hz is not None else self._beacon_cfg.get("carrier_hz", USB_CARRIER_HZ)),
                    ctx_dial_hz=ctx_dial,
                    ctx_ignore_busy=ctx_ignore,
                    ctx_narrow=ctx_narrow,
                )
            )
        self._record_tx_item("queued", kind="BEACON", seq=bseq, gear="G0" if use_narrow else "G1", size=0)
        return bseq

    def get_heard(self, max_age_sec: float | None = None) -> list[dict[str, Any]]:
        """Return passive Heard List sorted by most recently heard."""
        now = time.monotonic()
        with self._lock:
            items = list(self._heard.values())
        if max_age_sec is not None:
            items = [h for h in items if (now - h.last_seen_mono) <= max_age_sec]
        items.sort(key=lambda h: h.last_seen_mono, reverse=True)
        return [h.to_dict() for h in items]

    def send_station_id(
        self,
        text: str = "",
        *,
        session_bound: bool = False,
        ends_disconnect: bool = False,
        is_interrogation_reply: bool = False,
        is_periodic_id: bool = False,
    ) -> None:
        """Queue an explicit 47 CFR § 97.119 cleartext ID_FRAME."""
        with self._lock:
            dst = self.peer_addr or CallsignAddress.parse("CQ")
            frame = L2Frame(
                ftype=FrameType.ID_FRAME,
                src=self.local_addr,
                dst=dst,
                seq=self._alloc_seq(),
                session_id=self.session_id if self.state == "CONNECTED" else 0,
                flags=make_flags(eot_id=True),
                meta={"id": text or f"DE {self.local_addr.format()} OPEN-HF-2800"},
            )
            self._queue_control_tx(
                frame,
                self.control_gear,
                self.session_carrier_hz,
                session_bound=session_bound,
                is_interrogation_reply=is_interrogation_reply,
                ends_disconnect=ends_disconnect,
                is_periodic_id=is_periodic_id,
            )

    def _record_tx_quality(self, peer_evm: float | None, gear_id: str, peer: str) -> None:
        """Feed a peer's EVM report on our burst to the transmitter check; log reports and first confirmation."""
        valid_wide = (
            gear_id in WIDE_GEARS
            and peer_evm is not None
            and math.isfinite(float(peer_evm))
            and (-64.0 < float(peer_evm) < 0.0)
        )
        newly_confirmed = self.tx_quality.record(peer_evm, gear_id, peer)
        if not valid_wide and not newly_confirmed:
            return
        st = self.tx_quality.status()
        cat_status = getattr(self.backend, "cat_status", None)
        cat = cat_status() if callable(cat_status) else {}
        dial_hz = self.backend.get_dial_freq_hz()
        dial_rounded = round(float(dial_hz)) if dial_hz is not None else None
        if self.logger is not None and valid_wide and peer_evm is not None:
            self.logger.log_event(
                "tx_check_report",
                peer=peer,
                gear=gear_id,
                evm_db=round(float(peer_evm), 1),
                best_evm_db=st["best_evm_db"],
                reports=st["reports"],
                state=st["state"],
                cat_rig_model=cat.get("cat_rig_model"),
                cat_rig_name=cat.get("cat_rig_name"),
                dial_freq_hz=dial_rounded,
            )
        if newly_confirmed:
            self._trace(
                f"[TX-CHECK] Transmitter confirmed clean: {peer} measured {st['best_evm_db']} dB EVM on {gear_id} "
                "(splatter about -31.5 dBc or better)"
            )
            if self.logger is not None:
                self.logger.log_event(
                    "tx_check_confirmed",
                    peer=peer,
                    gear=gear_id,
                    evm_db=st["best_evm_db"],
                    reports=st["reports"],
                    cat_rig_model=cat.get("cat_rig_model"),
                    cat_rig_name=cat.get("cat_rig_name"),
                    dial_freq_hz=dial_rounded,
                )

    def get_status(self) -> dict[str, Any]:
        dial_hz = self.backend.get_dial_freq_hz()
        cat_status = getattr(self.backend, "cat_status", None)
        cat = cat_status() if cat_status is not None else {}
        rx_health_fn = getattr(self.backend, "rx_health", None)
        rx_health = (
            rx_health_fn()
            if callable(rx_health_fn)
            else {
                "rx_audio_drops": 0,
                "rx_queue_depth": 0,
                "rx_scans_shed": 0,
                "rx_scans_shed_recent": 0,
            }
        )
        with self._lock:
            tx_q_bytes = sum(len(s.tx_buf) for s in self._streams.values()) + sum(
                len(sf.raw_data) for sf in self._retry_subframes
            )
            g = self.acm.current_gear
            return {
                "callsign": self.local_addr.format(),
                "state": self.state,
                "peer": self.peer_addr.format() if self.peer_addr else None,
                "session_id": self.session_id,
                "last_disconnect_reason": self.last_disconnect_reason,
                "tx_gear": g.gear_id,
                "tx_bps": g.net_bps,
                "narrow_only": self.narrow_only,
                "narrow_locked": self.narrow_locked,
                # Same keys as ohf-modemd's LinkStatus; this reference always enforces us-fcc.
                "profile_id": PROFILE_ID,
                "profile_name": PROFILE_NAME,
                "enforce_bandplan": False,
                "bandplan_advisory": None,
                "unattended": self.unattended,
                "regulatory_blocks": self.regulatory_blocks,
                "channel_busy": self.backend.is_channel_busy(),
                "ignore_busy": self.ignore_busy,
                **self.busy_settings(),
                "session_carrier_hz": round(self.session_carrier_hz, 1),
                "narrow_slots_hz": self.backend.get_narrow_slots_hz(),
                "monitor_dgrams": self.monitor_dgrams,
                "accept_inbound_connects": bool(self.accept_inbound_connects),
                "dial_freq_hz": round(dial_hz, 1) if dial_hz is not None else None,
                **cat,
                **rx_health,
                "rx_snr_db": round(self.last_rx_snr_db, 2) if self.last_rx_snr_db is not None else None,
                "rx_evm_db": round(self.last_rx_evm_db, 2) if self.last_rx_evm_db is not None else None,
                "tx_check": self.tx_quality.status(),
                "rx_cfo_hz": round(self.last_rx_cfo_hz, 2),
                "hum_freq_hz": round(self.last_hum_freq_hz, 2),
                "delay_spread_ms": round(self.last_delay_spread_ms, 3),
                "doppler_coherence": round(self.last_doppler_coherence, 3),
                "tx_queue_bytes": tx_q_bytes,
                **self.busy_hold_status(),
                **self.tx_queue_status(),
                "pending_dgrams": len(self._pending_dgrams_tx),
                "pending_beacons": len(self._pending_beacons_tx),
                "heard_count": len(self._heard),
                "in_flight_seq": self._in_flight.seq if self._in_flight else None,
                "in_flight_rv": self._in_flight.rv if self._in_flight else None,
                "frames_tx": self.frames_tx,
                "frames_rx": self.frames_rx,
                "harq_repairs_tx": self.harq_repairs_tx,
                "harq_repairs_rx": self.harq_repairs_rx,
                "bytes_tx_app": self.bytes_tx_app,
                "bytes_rx_app": self.bytes_rx_app,
                "bytes_tx_wire": self.bytes_tx_wire,
                "stream_tx_acked": {str(sid): s.tx_acked_offset for sid, s in self._streams.items()},
                "stream_tx_queued": {str(sid): len(s.tx_buf) for sid, s in self._streams.items()},
                "stream_tx_unacked": {str(sid): self.stream_tx_unacked_bytes(sid) for sid in self._streams},
                "capabilities": list(self.capabilities),
                "peer_capabilities": list(self.peer_capabilities),
                "beacon_enabled": bool(self._beacon_cfg.get("enabled", False)),
                "beacon_grid": str(self._beacon_cfg.get("grid", "")),
                "beacon_interval_sec": float(self._beacon_cfg.get("interval_sec", 0.0)),
                "id_count": self.id_tracker.id_count,
                "id_due_in_sec": round(self.id_tracker.seconds_until_id_due(), 1),
                "cw_id_enabled": bool(self.cw_id_enabled),
                "cw_id_tx_count": int(self.cw_id_tx_count),
                "calibrating_tx": bool(self._calibrating_tx),
                "tx_gain": round(float(getattr(self.backend, "tx_gain", 1.0)), 3),
                "rx_channel_seq": int(self.rx_channel_seq),
                "rx_doppler_hz": round(float(self.last_rx_doppler_hz), 2),
                "rx_blanked_frac": round(float(self.last_rx_blanked_frac), 4),
                "rx_h_profile_db": list(self.last_rx_h_profile_db),
                "rx_h_profile_wide": bool(self.last_rx_h_profile_wide),
                "peer_report_seq": int(self.peer_report_seq),
                "peer_rx_snr_db": round(float(self.last_peer_rx_snr_db), 2) if self.last_peer_rx_snr_db is not None else None,
                "peer_rx_evm_db": round(float(self.last_peer_rx_evm_db), 2) if self.last_peer_rx_evm_db is not None else None,
                "peer_tx_gear": self.last_peer_tx_gear,
            }

    def is_tx_idle(self) -> bool:
        with self._lock:
            return (
                self._in_flight is None
                and not self._retry_subframes
                and not self._pending_control_tx
                and not self._pending_dgrams_tx
                and not self._pending_beacons_tx
                and all(len(s.tx_buf) == 0 for s in self._streams.values())
            )

    # ------------------------------------------------------------------
    # Internal Event Loop & Protocol Machine
    # ------------------------------------------------------------------

    def _alloc_seq(self) -> int:
        s = self._next_seq
        self._next_seq = (self._next_seq + 1) & 0xFFFF
        if self._next_seq == 0:
            self._next_seq = 1
        return s

    @staticmethod
    def _alloc_session_id() -> int:
        return random.randint(1, 0xFFFF)

    def _set_in_flight(
        self,
        frame: L2Frame,
        gear_id: str,
        raw_payload_len: int = 0,
        raw_data: bytes = b"",
        was_fin: bool = False,
        subframes: list[SubframeState] | None = None,
    ) -> None:
        wire = pack_l2_frame(frame)
        now = time.monotonic()
        if subframes is not None:
            subs = list(subframes)
            total_raw = sum(len(sf.raw_data) for sf in subs)
            raw_d = subs[0].raw_data if len(subs) == 1 else b""
            fin_f = subs[-1].was_fin if len(subs) == 1 else any(sf.was_fin for sf in subs)
        elif frame.ftype == FrameType.DATA and raw_data:
            subs = [
                SubframeState(
                    stream_id=frame.stream_id,
                    stream_offset=frame.stream_offset,
                    raw_data=raw_data,
                    was_fin=was_fin,
                    urgent=frame.is_urgent,
                    epoch=frame.tx_epoch,
                )
            ]
            total_raw = raw_payload_len or len(raw_data)
            raw_d = raw_data
            fin_f = was_fin
        else:
            subs = []
            total_raw = raw_payload_len
            raw_d = raw_data
            fin_f = was_fin
        self._in_flight = InFlightFrame(
            seq=frame.seq,
            frame=frame,
            wire_bytes=wire,
            gear_id=gear_id,
            rv=0,
            attempts=0,
            last_tx_time=0.0,
            raw_payload_len=total_raw,
            raw_data=raw_d,
            was_fin=fin_f,
            subframes=subs,
            created_time=now,
            retry_timeout_sec=self.ack_timeout_sec,
        )

    def _rec_gear_for_peer(self, rec: str, use_narrow: bool) -> str:
        """A wide-session rec_gear of N1 means nothing to a peer without the N1 bridge (its wide ladder has
        no N1, so it would hold its gear): recommend G0 as before. Matches Rust `rec_gear_for_peer_locked`."""
        if rec == "N1" and not use_narrow and not self.narrow_only and not self.peer_wide_n1_bridge:
            return "G0"
        return rec

    def _compute_retry_timeout_locked(self, is_data_like: bool, is_probe: bool) -> float:
        """Compute ACK-timeout wait before retrying a frame (matches Rust `compute_retry_timeout_locked`).

        Uses caller-vs-responder separation + small random jitter on connected DATA/DATA_BURST
        frames so two stations that collide once in half-duplex never stay locked in repeated
        synchronized collisions.
        """
        base = self.ack_timeout_sec
        if (not is_data_like) or is_probe or self.state != "CONNECTED":
            return base
        if self.connect_originator == "local":
            return base
        return base + 0.30 * base + random.uniform(0.0, 0.20 * base)

    def _emit_state(self) -> None:
        if self.on_state_change is not None:
            self.on_state_change(self.state, self.peer_addr.format() if self.peer_addr else None)
        if self.on_status_update is not None:
            self.on_status_update(self.get_status())

    def _trace(self, msg: str) -> None:
        if self.on_trace is not None:
            self.on_trace(msg)

    def _flush_deferred_traces(self) -> None:
        """Emit trace lines queued while `_lock` was held. Call with the lock released."""
        with self._lock:
            msgs, self._deferred_traces = self._deferred_traces, []
        for m in msgs:
            self._trace(m)

    def _check_tx_allowed(
        self,
        *,
        tx_kind: str,
        gear_id: str,
        carrier_hz: float,
        stream_id: int | None = None,
        is_interrogation_reply: bool = False,
    ) -> TxPolicyDecision:
        dec = evaluate_tx_policy(
            unattended=self.unattended,
            narrow_locked=self.narrow_locked,
            dial_hz=self.backend.get_dial_freq_hz(),
            has_live_cat=self.backend.has_live_cat_freq(),
            gear_id=gear_id,
            carrier_hz=carrier_hz,
            tx_kind=tx_kind,
            stream_id=stream_id,
            is_interrogation_reply=is_interrogation_reply,
        )
        if not dec.allowed:
            with self._lock:
                self.regulatory_blocks += 1
            self._trace(f"[REGULATORY] {dec.reason}")
            if self.logger is not None:
                self.logger.log_event(
                    "regulatory_block",
                    tx_kind=tx_kind,
                    gear=gear_id,
                    carrier_hz=round(carrier_hz, 1),
                    dial_freq_hz=self.backend.get_dial_freq_hz(),
                    reason=dec.reason,
                )
        return dec

    def _transmit_wire(
        self,
        wire_bytes: bytes,
        gear_id: str,
        seq_num: int,
        rv: int = 0,
        explicit_id: bool = False,
        label: str = "FRAME",
        carrier_hz: float = USB_CARRIER_HZ,
        stream_id: int | None = None,
        pre_tx_gate: Callable[[], bool] | None = None,
        is_interrogation_reply: bool = False,
    ) -> bool:
        if not is_narrow_gear(gear_id):
            carrier_hz = USB_CARRIER_HZ
        lbl = label.upper()
        tx_kind = lbl.lower()
        if is_interrogation_reply or lbl in ("CONN_ACK", "CONN_BUSY", "SACK"):
            is_reply = True
        elif lbl in ("DATA", "DATA_BURST", "DISCONNECT", "STREAM_RESUME"):
            is_reply = self.connect_originator == "remote"
        elif lbl == "ID_FRAME":
            is_reply = (self.connect_originator == "remote") or ((time.monotonic() - self._last_interrogation_mono) <= 600.0)
        else:
            is_reply = False
        # Inspect L2 header stream_id if not explicitly passed
        eff_stream_id = stream_id
        if eff_stream_id is None and len(wire_bytes) >= 4 and lbl in ("DATA", "DATA_BURST", "DGRAM"):
            eff_stream_id = int(wire_bytes[3])
        dec = self._check_tx_allowed(
            tx_kind=tx_kind,
            gear_id=gear_id,
            carrier_hz=carrier_hz,
            stream_id=eff_stream_id,
            is_interrogation_reply=is_reply,
        )
        if not dec.allowed:
            return False

        tx_res = self.phy.encode_harq_burst(
            payload=wire_bytes,
            gear_id=gear_id,
            callsign=self.local_addr.format(),
            seq_num=seq_num,
            rv=rv,
            carrier_hz=carrier_hz,
        )
        if self.tx_hold or self._stopping:
            return False
        if not self._wait_rx_turnaround_guard():
            return False
        if pre_tx_gate is not None and not pre_tx_gate():
            return False
        if self.tx_hold or self._stopping:
            return False
        # Close any BUSY hold now, as LBT-cleared sending starts: the run loop only checks again after this
        # (blocking) transmission, so "TX hold ended" would otherwise count the air time as held.
        if pre_tx_gate is not None or label in ("DATA", "DATA_BURST", "CONNECT"):
            self._track_busy_hold(time.monotonic(), False)

        slot_s = f" @{carrier_hz:.0f}Hz" if abs(carrier_hz - USB_CARRIER_HZ) > 1.0 else ""
        self._trace(f"[TX] {label} seq={seq_num} gear={gear_id} rv={rv}{slot_s} ({len(wire_bytes)} B, {tx_res.duration_sec:.2f}s)")
        if self.logger is not None:
            self.logger.log_event(
                "tx",
                ftype=label,
                seq=seq_num,
                gear=gear_id,
                rv=rv,
                carrier_hz=round(carrier_hz, 1),
                wire_bytes=len(wire_bytes),
                dur_sec=round(tx_res.duration_sec, 3),
                obw99_hz=round(tx_res.spectrum.obw_99_hz, 1),
                papr_db=round(tx_res.papr_999_db, 2),
            )
        if self.on_ptt_change is not None:
            self.on_ptt_change(True)
        try:
            self.backend.transmit(tx_res.baseband_iq, tx_res.usb_audio)
        finally:
            if self.on_ptt_change is not None:
                self.on_ptt_change(False)
        was_aborted = self._account_tx(explicit_id=explicit_id)
        if not was_aborted:
            self.bytes_tx_wire += len(wire_bytes)
            if rv > 0:
                self.harq_repairs_tx += 1
        if self.on_status_update is not None:
            self.on_status_update(self.get_status())
        return not was_aborted

    def _account_tx(self, explicit_id: bool) -> bool:
        """Update TX counters and the § 97.119 ID tracker after `backend.transmit()`. Returns was_aborted.

        - Completed burst: counted, and an explicit ID in it is credited.
        - Aborted before PTT keyed (TX Hold, Stop, inhibit): nothing went out, nothing is recorded.
        - Aborted after PTT keyed: some RF may have gone out, so the ID timer is armed
          (record_tx without ID credit), but the burst is not counted and its ID is never credited.
        """
        was_aborted = bool(getattr(self.backend, "was_tx_aborted", lambda: False)())
        if not was_aborted:
            self.frames_tx += 1
            if self.state in ("CONNECTING", "CONNECTED", "DISCONNECTING"):
                self._session_had_tx = True
            self.id_tracker.record_tx(included_explicit_id=explicit_id)
            return False
        keyed = bool(getattr(self.backend, "was_tx_keyed", lambda: False)())
        if keyed:
            if self.state in ("CONNECTING", "CONNECTED", "DISCONNECTING"):
                self._session_had_tx = True
            self.id_tracker.record_tx(included_explicit_id=False)
        return True

    def _transmit_cw_id(self, reason: str, text: str) -> bool:
        """Synthesize and transmit a raised-cosine audio CW station ID (§ 97.119(b)(1))."""
        if self._stopping or self.tx_hold or self._calibrating_tx:
            return False
        if self.unattended:
            dial_hz = self.backend.get_dial_freq_hz()
            if not self.backend.has_live_cat_freq() or dial_hz is None or dial_hz <= 0:
                self.regulatory_blocks += 1
                self._trace("[REGULATORY] CW ID blocked in --unattended mode: live CAT dial frequency is unknown.")
                return False
        try:
            cw_audio = generate_cw_audio(
                text,
                fs_hz=AUDIO_FS_HZ,
                tone_hz=self.cw_id_tone_hz,
                wpm=self.cw_id_wpm,
            )
        except Exception as exc:
            self._trace(f"[ID] CW ID synthesis failed for {text!r}: {exc}")
            return False

        self._trace(
            f"[ID] Sending CW ID '{text}' ({self.cw_id_wpm:.0f} WPM @ {self.cw_id_tone_hz:.0f} Hz, reason={reason})"
        )
        if self.on_ptt_change is not None:
            self.on_ptt_change(True)
        completed = False
        try:
            tx_cw = getattr(self.backend, "transmit_cw", None)
            if callable(tx_cw):
                completed = bool(tx_cw(cw_audio))
            else:
                self.backend.transmit(np.empty(0, dtype=np.complex128), cw_audio)
                completed = not bool(getattr(self.backend, "was_tx_aborted", lambda: False)())
        finally:
            if self.on_ptt_change is not None:
                self.on_ptt_change(False)

        if completed:
            with self._lock:
                self.id_tracker.record_id_sent()
                self.cw_id_tx_count += 1
            if self.logger is not None:
                self.logger.log_event(
                    "cw_id_tx",
                    text=text,
                    reason=reason,
                    wpm=round(self.cw_id_wpm, 1),
                    tone_hz=round(self.cw_id_tone_hz, 1),
                    duration_sec=round(len(cw_audio) / float(AUDIO_FS_HZ), 2),
                )
        else:
            keyed = bool(getattr(self.backend, "was_tx_keyed", lambda: False)())
            if keyed:
                with self._lock:
                    self.id_tracker.record_tx(included_explicit_id=False)
        if self.on_status_update is not None:
            self.on_status_update(self.get_status())
        return completed

    def _transmit_beacon(self, bcn: PendingBeacon, pre_tx_gate: Callable[[], bool] | None = None) -> bool:
        bcn_gear = "G0" if bcn.narrow_mode else "G1"
        eff_carrier = bcn.carrier_hz if bcn.narrow_mode else USB_CARRIER_HZ
        dec = self._check_tx_allowed(
            tx_kind="beacon",
            gear_id=bcn_gear,
            carrier_hz=eff_carrier,
            is_interrogation_reply=False,
        )
        if not dec.allowed:
            return False

        tx_res = self.phy.encode_beacon(
            callsign=self.local_addr.format(),
            grid=bcn.grid,
            pwr_dbm=bcn.pwr_dbm,
            caps=bcn.caps,
            seq_num=bcn.seq_num,
            narrow_mode=bcn.narrow_mode,
            carrier_hz=eff_carrier,
        )
        if self.tx_hold or self._stopping:
            return False
        if not self._wait_rx_turnaround_guard():
            return False
        if pre_tx_gate is not None and not pre_tx_gate():
            return False
        if self.tx_hold or self._stopping:
            return False
        # Close any BUSY hold now, as LBT-cleared sending starts: the run loop only checks again after this
        # (blocking) transmission, so "TX hold ended" would otherwise count the air time as held.
        if pre_tx_gate is not None or label in ("DATA", "DATA_BURST", "CONNECT"):
            self._track_busy_hold(time.monotonic(), False)

        mode_s = "G0/500Hz" if bcn.narrow_mode else "G1/Wide"
        self._trace(
            f"[TX] BEACON seq={bcn.seq_num} {mode_s} @{eff_carrier:.0f}Hz grid={bcn.grid or '-'} pwr={bcn.pwr_dbm}dBm ({tx_res.duration_sec:.2f}s)"
        )
        if self.logger is not None:
            self.logger.log_event(
                "tx",
                ftype="BEACON",
                seq=bcn.seq_num,
                gear=tx_res.header.gear_id,
                carrier_hz=round(eff_carrier, 1),
                grid=bcn.grid,
                pwr_dbm=bcn.pwr_dbm,
                caps=bcn.caps,
                dur_sec=round(tx_res.duration_sec, 3),
                obw99_hz=round(tx_res.spectrum.obw_99_hz, 1),
            )
        if self.on_ptt_change is not None:
            self.on_ptt_change(True)
        try:
            self.backend.transmit(tx_res.baseband_iq, tx_res.usb_audio)
        finally:
            if self.on_ptt_change is not None:
                self.on_ptt_change(False)
        was_aborted = self._account_tx(explicit_id=True)
        if self.on_status_update is not None:
            self.on_status_update(self.get_status())
        return not was_aborted

    def _compress_subframe(self, sf: SubframeState) -> tuple[bytes, int]:
        st = self._streams.get(sf.stream_id)
        if st is None or st.compressible:
            return compress_payload(sf.raw_data, prefer_zstd=(has_zstd() and self.peer_supports_zstd))
        return sf.raw_data, COMP_NONE

    @staticmethod
    def _can_share_burst(chosen: list[SubframeState], stream_id: int, epoch: int) -> bool:
        """Whether a chunk of `stream_id` may join the subframes already chosen for this burst."""
        for sf in chosen:
            if sf.stream_id == stream_id:
                if sf.epoch != epoch:
                    return False  # the receiver drops a new transfer's data until the previous one is complete
            elif _SOLO_STREAMS & {sf.stream_id, stream_id}:
                return False
        return True

    def _pick_next_data_frame(self) -> tuple[L2Frame, str, list[SubframeState]] | None:
        """Priority scheduler with multi-subframe DATA_BURST aggregation (#11).

        URGENT interactive streams (e.g., chat) always preempt bulk files and go out immediately as
        single DATA frames for minimum turnaround latency. Bulk streams aggregate up to
        `gear.max_subframes` independently CRC-32-checked subframes per burst (~3.5-5.5 s over) so
        goodput reaches ~60-65%+ of PHY burst rate instead of 20-26% stop-and-wait.
        """
        if self.state != "CONNECTED" or self.peer_addr is None:
            return None
        gear = self.acm.current_gear
        max_raw = gear.max_chunk_bytes
        max_subs = max(1, min(MAX_BURST_SUBFRAMES, gear.max_subframes))

        # 1. Strict preemption: URGENT selective-retry subframe first
        for idx, sf in enumerate(self._retry_subframes):
            if sf.urgent:
                self._retry_subframes.pop(idx)
                if len(sf.raw_data) > max_raw:
                    head = SubframeState(
                        stream_id=sf.stream_id,
                        stream_offset=sf.stream_offset,
                        raw_data=sf.raw_data[:max_raw],
                        was_fin=False,
                        urgent=True,
                        epoch=sf.epoch,
                    )
                    tail = SubframeState(
                        stream_id=sf.stream_id,
                        stream_offset=sf.stream_offset + max_raw,
                        raw_data=sf.raw_data[max_raw:],
                        was_fin=sf.was_fin,
                        urgent=True,
                        epoch=sf.epoch,
                    )
                    self._retry_subframes.insert(idx, tail)
                    sf = head
                comp_bytes, alg = self._compress_subframe(sf)
                frame = L2Frame(
                    ftype=FrameType.DATA,
                    src=self._session_local_addr(),
                    dst=self.peer_addr,
                    seq=self._alloc_seq(),
                    stream_id=sf.stream_id,
                    session_id=self.session_id,
                    flags=make_flags(comp_alg=alg, fin=sf.was_fin, urgent=True, tx_epoch=sf.epoch),
                    stream_offset=sf.stream_offset,
                    payload=comp_bytes,
                )
                return frame, gear.gear_id, [sf]

        # 2. Strict preemption: URGENT live stream data (interactive chat) -> immediate single DATA
        urgent_streams = sorted(
            (s for s in self._streams.values() if s.urgent and len(s.tx_buf) > 0),
            key=lambda s: s.stream_id,
        )
        if urgent_streams:
            st = urgent_streams[0]
            raw_chunk = bytes(st.tx_buf[:max_raw])
            del st.tx_buf[: len(raw_chunk)]
            fin = st.tx_closed and len(st.tx_buf) == 0
            offset = st.tx_offset
            st.tx_offset += len(raw_chunk)
            self.bytes_tx_app += len(raw_chunk)
            sf = SubframeState(
                stream_id=st.stream_id,
                stream_offset=offset,
                raw_data=raw_chunk,
                was_fin=fin,
                urgent=True,
                epoch=st.tx_epoch,
            )
            comp_bytes, alg = self._compress_subframe(sf)
            frame = L2Frame(
                ftype=FrameType.DATA,
                src=self._session_local_addr(),
                dst=self.peer_addr,
                seq=self._alloc_seq(),
                stream_id=sf.stream_id,
                session_id=self.session_id,
                flags=make_flags(comp_alg=alg, fin=fin, urgent=True, tx_epoch=sf.epoch),
                stream_offset=offset,
                payload=comp_bytes,
            )
            return frame, gear.gear_id, [sf]

        # 3. Bulk streams + selective retries: pack up to max_subs subframes into DATA or DATA_BURST
        chosen: list[SubframeState] = []
        while len(chosen) < max_subs:
            if self._retry_subframes:
                if not self._can_share_burst(chosen, self._retry_subframes[0].stream_id, self._retry_subframes[0].epoch):
                    break
                sf = self._retry_subframes.pop(0)
                if len(sf.raw_data) > max_raw:
                    head = SubframeState(
                        stream_id=sf.stream_id,
                        stream_offset=sf.stream_offset,
                        raw_data=sf.raw_data[:max_raw],
                        was_fin=False,
                        urgent=sf.urgent,
                        epoch=sf.epoch,
                    )
                    tail = SubframeState(
                        stream_id=sf.stream_id,
                        stream_offset=sf.stream_offset + max_raw,
                        raw_data=sf.raw_data[max_raw:],
                        was_fin=sf.was_fin,
                        urgent=sf.urgent,
                        epoch=sf.epoch,
                    )
                    self._retry_subframes.insert(0, tail)
                    chosen.append(head)
                else:
                    chosen.append(sf)
                continue

            bulk_streams = sorted(
                (
                    s
                    for s in self._streams.values()
                    if not s.urgent and len(s.tx_buf) > 0 and self._can_share_burst(chosen, s.stream_id, s.tx_epoch)
                ),
                key=lambda s: s.stream_id,
            )
            if not bulk_streams:
                break
            st = bulk_streams[0]
            raw_chunk = bytes(st.tx_buf[:max_raw])
            del st.tx_buf[: len(raw_chunk)]
            fin = st.tx_closed and len(st.tx_buf) == 0
            offset = st.tx_offset
            st.tx_offset += len(raw_chunk)
            self.bytes_tx_app += len(raw_chunk)
            chosen.append(
                SubframeState(
                    stream_id=st.stream_id,
                    stream_offset=offset,
                    raw_data=raw_chunk,
                    was_fin=fin,
                    urgent=False,
                    epoch=st.tx_epoch,
                )
            )

        if not chosen:
            return None

        if len(chosen) == 1:
            sf = chosen[0]
            comp_bytes, alg = self._compress_subframe(sf)
            frame = L2Frame(
                ftype=FrameType.DATA,
                src=self._session_local_addr(),
                dst=self.peer_addr,
                seq=self._alloc_seq(),
                stream_id=sf.stream_id,
                session_id=self.session_id,
                flags=make_flags(comp_alg=alg, fin=sf.was_fin, urgent=sf.urgent, tx_epoch=sf.epoch),
                stream_offset=sf.stream_offset,
                payload=comp_bytes,
            )
            return frame, gear.gear_id, chosen

        wire_subs: list[SubFrame] = []
        for sf in chosen:
            comp_bytes, alg = self._compress_subframe(sf)
            wire_subs.append(
                SubFrame(
                    stream_id=sf.stream_id,
                    flags=make_flags(comp_alg=alg, fin=sf.was_fin, urgent=sf.urgent, tx_epoch=sf.epoch),
                    stream_offset=sf.stream_offset,
                    payload=comp_bytes,
                )
            )
        frame = L2Frame(
            ftype=FrameType.DATA_BURST,
            src=self._session_local_addr(),
            dst=self.peer_addr,
            seq=self._alloc_seq(),
            stream_id=chosen[0].stream_id,
            session_id=self.session_id,
            flags=make_flags(),
            subframes=wire_subs,
        )
        return frame, gear.gear_id, chosen

    def _rechunk_in_flight_for_current_gear(self, inf: InFlightFrame) -> InFlightFrame | None:
        """Queue all unacked subframes for exact-offset re-chunking to fit the downshifted gear (#4, #11)."""
        subs = list(inf.subframes)
        if not subs and inf.raw_data and inf.frame.ftype == FrameType.DATA:
            subs = [
                SubframeState(
                    stream_id=inf.frame.stream_id,
                    stream_offset=inf.frame.stream_offset,
                    raw_data=inf.raw_data,
                    was_fin=inf.was_fin,
                    urgent=inf.frame.is_urgent,
                    epoch=inf.frame.tx_epoch,
                )
            ]
        if not subs:
            return None
        # Prepend onto selective-retry queue; _pick_next_data_frame splits any chunk > new_gear.max_chunk_bytes
        self._retry_subframes[0:0] = subs
        self._in_flight = None
        nxt = self._pick_next_data_frame()
        if nxt is None:
            return None
        frm, g, chosen = nxt
        self._set_in_flight(frm, gear_id=g, subframes=chosen)
        return self._in_flight

    def _probe_silent_peer(self) -> bool:
        """Check a long-silent session peer with an empty DATA frame: a live peer SACKs it, a dead one frees us (#3).

        Returns True when a liveness probe is active (just started or already running), so the caller
        is not prematurely rejected with CONN_BUSY before we know whether the silent peer is dead.
        """
        if self.state != "CONNECTED" or self.peer_addr is None:
            return False
        if self._in_flight is not None:
            return bool(self._in_flight.is_probe)  # active probe -> hold off CONN_BUSY; active data -> truly busy
        if (time.monotonic() - self._last_peer_rx_mono) < PEER_SILENT_PROBE_SEC:
            return False
        if self._retry_subframes or any(len(s.tx_buf) > 0 for s in self._streams.values()):
            return False  # queued data is about to test the link anyway
        frame = L2Frame(
            ftype=FrameType.DATA,
            src=self._session_local_addr(),
            dst=self.peer_addr,
            seq=self._alloc_seq(),
            stream_id=int(StreamID.RAW_CQ),
            session_id=self.session_id,
            flags=make_flags(),
        )
        self._set_in_flight(frame, gear_id=self.control_gear)
        assert self._in_flight is not None
        self._in_flight.is_probe = True
        self._trace(f"[L2] {self.peer_addr.format()} silent — probing before accepting other callers")
        return True

    def _run_loop(self) -> None:
        while self._running:
            try:
                self._run_tick()
            except Exception as exc:
                self._trace(f"[ERR] L2 loop exception (recovered): {exc}")
                time.sleep(0.05)

    def _run_tick(self) -> None:
            self._check_busy_context()
            self._track_busy_hold(time.monotonic(), self.is_tx_held())
            self._service_tx_queue(time.monotonic(), self.is_tx_held())
            # 1. Process any incoming RF bursts first (half-duplex courtesy + fast SACK handling)
            pkt = self.backend.receive(timeout_sec=0.05)
            if pkt is not None:
                self._handle_rx_packet(pkt)

            # Re-service queue after receive/decode so items that expired or became stale during RX never key.
            self._service_tx_queue(time.monotonic(), self.is_tx_held())
            self._service_abort_retries(time.monotonic())

            # Operator TX Hold or active live calibration: normal L2 TX must not key concurrently.
            if self.tx_hold or self._calibrating_tx:
                return

            # 2. Enforce § 97.119 periodic 10-minute ID timer (active links only — never key up while IDLE)
            now = time.monotonic()
            with self._lock:
                if self.state in ("CONNECTING", "CONNECTED") and self.id_tracker.id_due_periodic() and now >= self._id_retry_after:
                    if self.cw_id_enabled:
                        if self._pending_cw_id is None:
                            self._queue_cw_id_locked("periodic", delay_sec=0.0, ttl_sec=30.0)
                    elif not any(c.frame.ftype == FrameType.ID_FRAME for c in self._pending_control_tx):
                        self.send_station_id(session_bound=(self.state == "CONNECTED"), is_periodic_id=True)

            # 3. Drain immediate control frames (SACK, CONN_ACK, CONN_BUSY, STREAM_RESUME, ID_FRAME, DISCONNECT)
            ctrl_item: PendingControl | None = None
            held_now = self.is_tx_held()
            with self._lock:
                for cand in self._pending_control_tx:
                    if (
                        (not self._burst_active_near(cand.carrier_hz, is_narrow_gear(cand.gear_id)))
                        if cand.session_bound
                        else (not held_now)
                    ):
                        ctrl_item = cand
                        break
            if ctrl_item is not None:
                frm = ctrl_item.frame
                g = ctrl_item.gear_id
                c_hz = ctrl_item.carrier_hz
                is_id = frm.ftype in (
                    FrameType.ID_FRAME,
                    FrameType.DISCONNECT,
                    FrameType.CONNECT,
                    FrameType.CONN_ACK,
                    FrameType.CONN_BUSY,
                )
                ctrl_gate_passed = False
                ctrl_held_or_gone = False

                def _ctrl_gate() -> bool:
                    nonlocal ctrl_gate_passed, ctrl_held_or_gone
                    self._service_tx_queue(time.monotonic(), self.is_tx_held())
                    with self._lock:
                        if ctrl_item not in self._pending_control_tx:
                            ctrl_held_or_gone = True
                            return False
                        if (
                            self._stopping
                            or self.tx_hold
                            or (
                                self._burst_active_near(c_hz, is_narrow_gear(g))
                                if ctrl_item.session_bound
                                else self.is_tx_held()
                            )
                        ):
                            ctrl_held_or_gone = True
                            return False
                        self._pending_control_tx.remove(ctrl_item)
                        self._tx_event_seq += 1
                        ctrl_gate_passed = True
                    return True

                sent_ctrl = self._transmit_wire(
                    pack_l2_frame(frm),
                    gear_id=g,
                    seq_num=frm.seq,
                    rv=0,
                    explicit_id=is_id,
                    label=frm.ftype.name,
                    carrier_hz=c_hz,
                    pre_tx_gate=_ctrl_gate,
                    is_interrogation_reply=ctrl_item.is_interrogation_reply,
                )
                held_mid_encode = (
                    not sent_ctrl and not ctrl_held_or_gone and (self.tx_hold or self._stopping)
                )
                if held_mid_encode and ctrl_gate_passed and not self._stopping:
                    # TX Hold landed after the gate took the frame: put it back, still held.
                    with self._lock:
                        if ctrl_item not in self._pending_control_tx:
                            self._pending_control_tx.insert(0, ctrl_item)
                            self._tx_event_seq += 1
                elif not ctrl_gate_passed and not ctrl_held_or_gone and not held_mid_encode:
                    # Refused before the gate for another reason (e.g. regulatory policy): drop it.
                    with self._lock:
                        if ctrl_item in self._pending_control_tx:
                            self._pending_control_tx.remove(ctrl_item)
                            self._tx_event_seq += 1
                if sent_ctrl and frm.ftype == FrameType.SACK and ctrl_item.expect_peer_followup:
                    yield_sec = float(getattr(self.backend, "post_sack_yield_sec", lambda: 0.0)())
                    if yield_sec > 0.0:
                        with self._lock:
                            self._sack_yield_until = time.monotonic() + yield_sec
                if not sent_ctrl and frm.ftype == FrameType.ID_FRAME and not self.tx_hold:
                    # Avoid 20 Hz retry spam when CAT is offline and ID_FRAME is due
                    with self._lock:
                        self._id_retry_after = time.monotonic() + 5.0
                if (frm.ftype == FrameType.DISCONNECT or ctrl_item.ends_disconnect) and not held_mid_encode and (ctrl_gate_passed or not ctrl_held_or_gone):
                    with self._lock:
                        if self.state == "DISCONNECTING":
                            if (
                                frm.ftype == FrameType.DISCONNECT
                                and self.cw_id_enabled
                                and sent_ctrl
                                and not self._stopping
                                and not self.tx_hold
                            ):
                                self._reset_session_state()
                                self._purge_session_control_tx_locked()
                                self.peer_addr = None
                                self.active_called_addr = None
                                self.connect_originator = ""
                                self.session_carrier_hz = USB_CARRIER_HZ
                                self._queue_cw_id_locked("disconnect", delay_sec=0.0, ttl_sec=DISCONNECT_MAX_HOLD_SEC)
                            else:
                                self._finish_disconnect_to_idle_locked()
                                self._emit_state()
                return

            # 3a. Drain queued audio CW ID (disconnect EOT, 10-min periodic expiry, or manual CW ID)
            cw_job: tuple[str, str, float, float, bool] | None = None
            cw_expired_emit = False
            now_cw = time.monotonic()
            with self._lock:
                if self._pending_cw_id is not None:
                    cw_reason, cw_text, cw_not_before, cw_expires, cw_ends_disc = self._pending_cw_id
                    if now_cw > cw_expires:
                        self._pending_cw_id = None
                        if cw_ends_disc and self.state == "DISCONNECTING":
                            self._finish_disconnect_to_idle_locked()
                            cw_expired_emit = True
                    elif now_cw >= cw_not_before:
                        if cw_reason != "peer_disconnect" or not self._session_burst_active():
                            cw_job = self._pending_cw_id
                            self._pending_cw_id = None
            if cw_expired_emit:
                self._emit_state()
            if cw_job is not None:
                sent_cw = self._transmit_cw_id(cw_job[0], cw_job[1])
                if not sent_cw and cw_job[0] == "periodic" and not self.tx_hold:
                    with self._lock:
                        self._id_retry_after = time.monotonic() + 5.0
                if cw_job[4]:
                    emit_idle = False
                    with self._lock:
                        if self.state == "DISCONNECTING":
                            self._finish_disconnect_to_idle_locked()
                            emit_idle = True
                    if emit_idle:
                        self._emit_state()
                return

            # 3b. Dead-peer watchdog MUST advance even while channel is continuously busy (#5),
            # starting ONLY when we actually have data waiting to transmit (never dropping healthy idle sessions!).
            # VARA HF / PACTOR LBT semantics: CONNECTING defers to full passband BUSY, while an already-CONNECTED
            # narrow link only defers to a burst on its own slot (Wide sessions keep full LBT, #62).
            now = time.monotonic()
            held_now = self.is_tx_held()
            conn_held_now = self._connected_data_held()
            with self._lock:
                wants_tx = self.state in ("CONNECTING", "CONNECTED") and (
                    (self._in_flight is not None and not self._in_flight.is_probe)
                    or bool(self._retry_subframes)
                    or any(len(s.tx_buf) > 0 for s in self._streams.values())
                )
                data_held_now = conn_held_now if self.state == "CONNECTED" else held_now
                if wants_tx and data_held_now:
                    if self._busy_tx_wait_since <= 0.0:
                        self._busy_tx_wait_since = now
                    busy_dead_sec = max(self.max_link_timeouts * self.ack_timeout_sec * 2.0, self.ack_timeout_sec * 3.0)
                    if (now - self._busy_tx_wait_since) >= busy_dead_sec:
                        peer_s = self.peer_addr.format() if self.peer_addr else "peer"
                        eot_skipped = self._eot_id_owed()
                        self._trace(
                            f"[WATCHDOG] Peer {peer_s} unreachable while channel busy for {now - self._busy_tx_wait_since:.1f}s — auto-disconnecting to IDLE"
                        )
                        if self.logger is not None:
                            self.logger.log_event(
                                "dead_peer_busy_timeout",
                                peer=peer_s,
                                silent_sec=round(now - self._busy_tx_wait_since, 2),
                                eot_id_skipped=eot_skipped,
                            )
                        # Channel has been occupied for busy_dead_sec — drop directly to IDLE without
                        # queuing a delayed EOT ID_FRAME onto an already-busy frequency.
                        if eot_skipped:
                            # § 97.119 audit trail: the owed EOT ID is deliberately not sent (#62).
                            self._trace(
                                "[ID] EOT station ID skipped: channel occupied "
                                f"{now - self._busy_tx_wait_since:.0f} s (dead_peer_busy_timeout)"
                            )
                        self._finish_disconnect_to_idle_locked()
                        self.last_disconnect_reason = "timeout"
                        self._emit_state()
                        return
                else:
                    self._busy_tx_wait_since = 0.0

            # Listen-Before-Talk (LBT): hold off connectionless datagrams and beacons while channel is busy.
            # Connected narrow-session DATA below bypasses passive passband BUSY (VARA HF / PACTOR semantics, #62).
            lbt_held = self.is_tx_held()

            # 4. Drain connectionless FEC-only datagrams (with LBT + optional contention backoff + Chase RV)
            dgram_item: PendingDatagram | None = None
            if not lbt_held:
                with self._lock:
                    if self._in_flight is None and self._pending_dgrams_tx:
                        if now >= self._pending_dgrams_tx[0].ready_at:
                            dgram_item = self._pending_dgrams_tx[0]
            if dgram_item is not None:
                kind = f"DGRAM/{self._port_name(dgram_item.frame.stream_id)}"
                size = len(dgram_item.frame.payload)
                held = 0.0
                dgram_started = False
                dgram_deferred_or_gone = False
                t0 = time.monotonic()

                def _dgram_gate() -> bool:
                    nonlocal held, dgram_started, dgram_deferred_or_gone, t0
                    self._service_tx_queue(time.monotonic(), self.is_tx_held())
                    with self._lock:
                        if dgram_item not in self._pending_dgrams_tx:
                            dgram_deferred_or_gone = True
                            return False
                        if self._stopping or self.tx_hold or self.is_tx_held() or self._in_flight is not None:
                            dgram_deferred_or_gone = True
                            return False
                        self._pending_dgrams_tx.remove(dgram_item)
                        held = (time.monotonic() - dgram_item.held_since) if dgram_item.held_since is not None else 0.0
                        self._active_tx_item = {
                            "kind": kind,
                            "seq": int(dgram_item.frame.seq),
                            "gear": dgram_item.gear_id,
                            "bytes": size,
                            "state": "sending",
                            "reason": "",
                            "held_sec": round(held, 1),
                            "expires_in_sec": None,
                        }
                        dgram_started = True
                        t0 = time.monotonic()
                    self._record_tx_item("sending", kind=kind, seq=dgram_item.frame.seq, gear=dgram_item.gear_id, size=size, held_sec=held)
                    self._emit_status()
                    return True

                tx_exc: Exception | None = None
                sent = False
                try:
                    sent = self._transmit_wire(
                        pack_l2_frame(dgram_item.frame),
                        gear_id=dgram_item.gear_id,
                        seq_num=dgram_item.frame.seq,
                        rv=dgram_item.rv,
                        explicit_id=True,
                        label="DGRAM",
                        carrier_hz=dgram_item.carrier_hz,
                        pre_tx_gate=_dgram_gate,
                    )
                except Exception as exc:
                    tx_exc = exc
                finally:
                    with self._lock:
                        self._active_tx_item = None

                if dgram_started:
                    aborted = bool(getattr(self.backend, "was_tx_aborted", lambda: False)())
                    if tx_exc is not None:
                        end_state = "failed"
                        end_reason = f"TX error: {tx_exc}"
                    elif sent and not aborted:
                        end_state = "sent"
                        end_reason = ""
                    else:
                        end_state = "canceled"
                        end_reason = "aborted by TX Hold" if self.tx_hold else ("modem stopped" if self._stopping else "TX aborted")
                    self._record_tx_item(
                        end_state,
                        kind=kind,
                        seq=dgram_item.frame.seq,
                        gear=dgram_item.gear_id,
                        size=size,
                        held_sec=held,
                        dur_sec=time.monotonic() - t0,
                        reason=end_reason,
                    )
                    self._emit_status()
                elif not dgram_deferred_or_gone and not self.tx_hold and not self._stopping:
                    removed_reg = False
                    with self._lock:
                        if dgram_item in self._pending_dgrams_tx:
                            self._pending_dgrams_tx.remove(dgram_item)
                            held = (time.monotonic() - dgram_item.held_since) if dgram_item.held_since is not None else 0.0
                            removed_reg = True
                    if removed_reg:
                        self._record_tx_item(
                            "failed",
                            kind=kind,
                            seq=dgram_item.frame.seq,
                            gear=dgram_item.gear_id,
                            size=size,
                            held_sec=held,
                            reason="TX not allowed (regulatory)" if tx_exc is None else f"TX error: {tx_exc}",
                        )
                        self._emit_status()
                if tx_exc is not None:
                    raise tx_exc
                return

            # 4b. Drain queued or scheduled periodic L1 Header-Only Micro-Beacons (LBT-safe, IDLE-only for periodic)
            beacon_item: PendingBeacon | None = None
            queued_beacon = False
            if not lbt_held:
                with self._lock:
                    if self._in_flight is None and self._pending_beacons_tx:
                        beacon_item = self._pending_beacons_tx[0]
                        queued_beacon = True
                    elif (
                        self.state == "IDLE"
                        and self.accept_inbound_connects
                        and self._in_flight is None
                        and self._beacon_cfg.get("enabled", False)
                        and now >= float(self._beacon_cfg.get("next_tx_mono", 0.0))
                        and not self.backend.is_rx_active()  # scheduled beacons never use the operator's busy override
                    ):
                        iv = float(self._beacon_cfg["interval_sec"])
                        self._beacon_cfg["next_tx_mono"] = now + iv * random.uniform(0.9, 1.1)
                        self._beacon_seq = (self._beacon_seq + 1) & 0xFF
                        beacon_item = PendingBeacon(
                            grid=str(self._beacon_cfg.get("grid", "")),
                            pwr_dbm=int(self._beacon_cfg.get("pwr_dbm", 37)),
                            caps=int(self._beacon_cfg.get("caps", 0)),
                            seq_num=self._beacon_seq,
                            narrow_mode=bool(self._beacon_cfg.get("narrow_mode", True)),
                            carrier_hz=float(self._beacon_cfg.get("carrier_hz", USB_CARRIER_HZ)),
                        )
            if beacon_item is not None:
                bcn_gear = "G0" if beacon_item.narrow_mode else "G1"
                bcn_held = 0.0
                bcn_started = False
                bcn_deferred_or_gone = False
                t0 = time.monotonic()

                def _bcn_gate() -> bool:
                    nonlocal bcn_held, bcn_started, bcn_deferred_or_gone, t0
                    self._service_tx_queue(time.monotonic(), self.is_tx_held())
                    with self._lock:
                        if queued_beacon:
                            if beacon_item not in self._pending_beacons_tx:
                                bcn_deferred_or_gone = True
                                return False
                            if self._stopping or self.tx_hold or self.is_tx_held() or self._in_flight is not None:
                                bcn_deferred_or_gone = True
                                return False
                            self._pending_beacons_tx.remove(beacon_item)
                            bcn_held = (time.monotonic() - beacon_item.held_since) if beacon_item.held_since is not None else 0.0
                            self._active_tx_item = {
                                "kind": "BEACON",
                                "seq": int(beacon_item.seq_num),
                                "gear": bcn_gear,
                                "bytes": 0,
                                "state": "sending",
                                "reason": "",
                                "held_sec": round(bcn_held, 1),
                                "expires_in_sec": None,
                            }
                        else:
                            if self._stopping or self.tx_hold or self.backend.is_rx_active() or self._in_flight is not None:
                                bcn_deferred_or_gone = True
                                return False
                        bcn_started = True
                        t0 = time.monotonic()
                    if queued_beacon:
                        self._record_tx_item("sending", kind="BEACON", seq=beacon_item.seq_num, gear=bcn_gear, size=0, held_sec=bcn_held)
                        self._emit_status()
                    return True

                bcn_exc: Exception | None = None
                sent_bcn = False
                try:
                    sent_bcn = self._transmit_beacon(beacon_item, pre_tx_gate=_bcn_gate)
                except Exception as exc:
                    bcn_exc = exc
                finally:
                    with self._lock:
                        self._active_tx_item = None

                if queued_beacon:
                    if bcn_started:
                        aborted = bool(getattr(self.backend, "was_tx_aborted", lambda: False)())
                        if bcn_exc is not None:
                            end_state = "failed"
                            end_reason = f"TX error: {bcn_exc}"
                        elif sent_bcn and not aborted:
                            end_state = "sent"
                            end_reason = ""
                        else:
                            end_state = "canceled"
                            end_reason = "aborted by TX Hold" if self.tx_hold else ("modem stopped" if self._stopping else "TX aborted")
                        self._record_tx_item(
                            end_state,
                            kind="BEACON",
                            seq=beacon_item.seq_num,
                            gear=bcn_gear,
                            size=0,
                            held_sec=bcn_held,
                            dur_sec=time.monotonic() - t0,
                            reason=end_reason,
                        )
                        self._emit_status()
                    elif not bcn_deferred_or_gone and not self.tx_hold and not self._stopping:
                        removed_bcn = False
                        with self._lock:
                            if beacon_item in self._pending_beacons_tx:
                                self._pending_beacons_tx.remove(beacon_item)
                                bcn_held = (time.monotonic() - beacon_item.held_since) if beacon_item.held_since is not None else 0.0
                                removed_bcn = True
                        if removed_bcn:
                            self._record_tx_item(
                                "failed",
                                kind="BEACON",
                                seq=beacon_item.seq_num,
                                gear=bcn_gear,
                                size=0,
                                held_sec=bcn_held,
                                reason="TX not allowed (regulatory)" if bcn_exc is None else f"TX error: {bcn_exc}",
                            )
                            self._emit_status()
                if bcn_exc is not None:
                    raise bcn_exc
                return

            # 5. Schedule next reliable DATA / DATA_BURST frame or retransmit/timeout active in-flight frame.
            # VARA HF / PACTOR LBT semantics: outbound CONNECT obeys full passband BUSY (`lbt_held`),
            # whereas an already-CONNECTED narrow ARQ link only defers to a burst on its own slot; a Wide
            # session fills the passband, so it keeps full LBT (`_connected_data_held`, #62).
            with self._lock:
                is_connected = self.state == "CONNECTED"
            if self._connected_data_held() if is_connected else lbt_held:
                return
            to_tx: tuple[bytes, str, int, int, bool, str, float] | None = None
            with self._lock:
                yielding_after_sack = self._sack_yield_until > 0.0 and now < self._sack_yield_until
                if not yielding_after_sack and self._in_flight is None:
                    nxt = self._pick_next_data_frame()
                    if nxt is not None:
                        frm, g, chosen = nxt
                        self._set_in_flight(frm, gear_id=g, subframes=chosen)
                if self._in_flight is not None:
                    inf = self._in_flight
                    is_data_frame = inf.frame.ftype in (FrameType.DATA, FrameType.DATA_BURST)
                    if (inf.blocked_until > 0.0 and now < inf.blocked_until) or (yielding_after_sack and is_data_frame):
                        pass
                    elif inf.attempts == 0 or inf.nack_ready or (now - inf.last_tx_time) >= inf.retry_timeout_sec:
                        probe_limit = min(PEER_PROBE_ATTEMPTS, self.max_harq_attempts)
                        probe_failed = inf.is_probe and inf.attempts >= probe_limit
                        is_data_like = inf.frame.ftype in (FrameType.DATA, FrameType.DATA_BURST)
                        attempt_limit = (
                            min(self.max_harq_attempts, SILENT_CYCLE_HARQ_ATTEMPTS)
                            if (
                                is_data_like
                                and not inf.is_probe
                                and self._consecutive_link_timeouts > 0
                                and not inf.had_harq_nack
                                and not inf.peer_has_rv0
                            )
                            else self.max_harq_attempts
                        )
                        if probe_failed or inf.attempts >= attempt_limit:
                            self._consecutive_link_timeouts += 1
                            min_gear_id = self.acm.ladder[self.acm.min_idx].gear_id
                            # DATA only gives up after a cycle at the survival floor (#4); the final cycle
                            # below jumps straight there, so this costs at most one extra cycle.
                            at_survival_floor = (not is_data_like) or (inf.gear_id == min_gear_id)
                            if probe_failed or (at_survival_floor and self._consecutive_link_timeouts >= self.max_link_timeouts):
                                peer_s = self.peer_addr.format() if self.peer_addr else "peer"
                                self._trace(
                                    f"[WATCHDOG] Peer {peer_s} unresponsive after {self._consecutive_link_timeouts} cycles (tried {inf.gear_id}) — auto-disconnecting to IDLE"
                                )
                                if self.logger is not None:
                                    self.logger.log_event(
                                        "dead_peer_timeout",
                                        peer=peer_s,
                                        cycles=self._consecutive_link_timeouts,
                                        last_gear=inf.gear_id,
                                    )
                                self._end_session_after_eot_locked()
                                self.last_disconnect_reason = "timeout"
                                self._emit_state()
                                return
                            # Exhausted HARQ attempts: jump straight to survival floor on final cycle, else step down ACM
                            final_cycle = self._consecutive_link_timeouts >= max(0, self.max_link_timeouts - 1)
                            if final_cycle:
                                self.acm.reset_to(min_gear_id)
                                new_gear = min_gear_id
                            else:
                                new_gear = self.acm.update_from_feedback(acked=False)
                            if is_data_like:
                                rechunked = self._rechunk_in_flight_for_current_gear(inf)
                                if rechunked is not None:
                                    inf = rechunked
                                else:
                                    inf.gear_id = new_gear
                                    inf.rv = 0
                                    inf.attempts = 0
                                    inf.nack_ready = False
                                    inf.peer_has_rv0 = False
                                    inf.had_harq_nack = False
                                    inf.frame.seq = self._alloc_seq()
                                    inf.seq = inf.frame.seq
                                    inf.wire_bytes = pack_l2_frame(inf.frame)
                            else:
                                # Control frame (e.g. CONNECT): drop to survival min_gear on final attempt if needed
                                inf.gear_id = min_gear_id if final_cycle else self.control_gear
                                inf.rv = 0
                                inf.attempts = 0
                                inf.nack_ready = False
                                inf.peer_has_rv0 = False
                                inf.had_harq_nack = False
                                inf.frame.seq = self._alloc_seq()
                                inf.seq = inf.frame.seq
                                inf.wire_bytes = pack_l2_frame(inf.frame)
                        elif inf.nack_ready:
                            # Explicit HARQ NACK already set exact requested inf.rv (0..3, honoring next_rv=0 per #1)!
                            inf.nack_ready = False
                        elif inf.attempts > 0 and is_data_like:
                            # Timeout without SACK (#1): if peer has not confirmed RV0 via NACK, send self-decodable
                            # RV3/RV0 instead of parity-only RV1 (fixes both lost RV0 and lost SACK in 1 retry!).
                            if not inf.peer_has_rv0:
                                inf.rv = 3 if inf.rv == 0 else 0
                            else:
                                inf.rv = 3 if inf.rv >= 2 else (inf.rv + 1)
                        if inf.is_probe and inf.attempts == probe_limit - 1:
                            # Last probe goes out at the most robust gear, so a faded peer is not mistaken for a dead one
                            inf.gear_id = self.acm.ladder[self.acm.min_idx].gear_id
                            inf.rv = 0
                        inf.attempts += 1
                        inf.last_tx_time = now
                        inf.retry_timeout_sec = self._compute_retry_timeout_locked(is_data_like, inf.is_probe)
                        is_id = inf.frame.ftype in (FrameType.CONNECT, FrameType.DISCONNECT, FrameType.ID_FRAME)
                        to_tx = (
                            inf.wire_bytes,
                            inf.gear_id,
                            inf.seq,
                            inf.rv,
                            is_id,
                            inf.frame.ftype.name,
                            self.session_carrier_hz,
                        )

            if to_tx is not None:
                sent = self._transmit_wire(*to_tx)
                # Stamp post-TX time so ack_timeout measures pure peer turnaround (not our own TX duration!)
                with self._lock:
                    if not sent and self._in_flight is not None and self._in_flight.seq == to_tx[2]:
                        inf = self._in_flight
                        if self.tx_hold or self._stopping:
                            inf.attempts = max(0, inf.attempts - 1)
                        elif inf.frame.ftype == FrameType.CONNECT:
                            # Unsolicited CONNECT blocked by regulatory policy — return cleanly to IDLE
                            self._finish_disconnect_to_idle_locked()
                            self._emit_state()
                        else:
                            # DATA blocked (e.g., temporary CAT dropout): KEEP queued and retry without losing bytes!
                            now_b = time.monotonic()
                            inf.attempts = max(0, inf.attempts - 1)
                            if inf.blocked_since <= 0.0:
                                inf.blocked_since = now_b
                            inf.blocked_until = now_b + 0.5
                            max_block_sec = max(self.max_link_timeouts * self.ack_timeout_sec * 2.0, 15.0)
                            if (now_b - inf.blocked_since) >= max_block_sec:
                                peer_s = self.peer_addr.format() if self.peer_addr else "peer"
                                self._trace(
                                    f"[REGULATORY] Session with {peer_s} aborted: TX remained blocked for {now_b - inf.blocked_since:.1f}s"
                                )
                                self._finish_disconnect_to_idle_locked()
                                self.last_disconnect_reason = "regulatory_abort"
                                self._emit_state()
                    elif self._in_flight is not None and self._in_flight.seq == to_tx[2]:
                        self._in_flight.blocked_until = 0.0
                        self._in_flight.blocked_since = 0.0
                        self._in_flight.last_tx_time = time.monotonic()

    def _reply_and_rec_gear(self, rx_res: HARQRxResult, use_narrow: bool, wide_reply: str) -> tuple[str, str]:
        """Pick (gear for our reply, TX gear to recommend to the peer) from how well we heard the peer's burst."""
        est, evm = rx_res.est_snr_db, rx_res.evm_db
        tau_ms = float(getattr(rx_res, "delay_spread_ms", 0.0))
        dop_coh = float(getattr(rx_res, "doppler_coherence", 1.0))
        heard_narrow = rx_res.header is not None and rx_res.header.narrow_mode
        if use_narrow:
            if not heard_narrow:  # wide CONNECT to a narrow station: our narrow reply will arrive stronger
                est, evm = est + NARROW_SNR_OFFSET_DB, evm - NARROW_SNR_OFFSET_DB
            if est < NARROW_EST_SNR_FOR_N1_DB:
                return "G0", "G0"
            return "N1", recommend_narrow_gear_for_snr(est, evm, delay_spread_ms=tau_ms)
        if heard_narrow:
            # 400-baud narrow burst inside a wide session:
            # - Below N1 threshold: hold G0 (80 bps).
            # - Between N1 threshold and +10 dB narrow SNR (or delay spread >= 2.25 ms, beyond wide
            #   l_post=4.58 ms): bridge with 500 Hz N1 (240 bps, 3x faster than G0 without the 7.8 dB
            #   bandwidth dilution). Upshift G0 -> N1 at >= +6.5 dB effSNR; hold an already-clean N1
            #   burst with hysteresis down to N1's +5.0 dB min_snr_db floor.
            # - At >= +10 dB narrow SNR with tau_rms < 2.25 ms: step back up into wide G1+.
            if est < NARROW_EST_SNR_FOR_G1_DB or tau_ms >= 2.25:
                n1_idx = self.acm.index_map.get("N1")
                n1_allowed = n1_idx is not None and self.acm.min_idx <= n1_idx <= self.acm.max_idx
                if n1_allowed:
                    heard_n1 = bool(rx_res.header is not None and rx_res.header.gear_id == "N1")
                    n_rec = recommend_narrow_gear_for_snr(est, evm, delay_spread_ms=tau_ms)
                    if (est >= NARROW_EST_SNR_FOR_N1_DB and n_rec != "G0") or (
                        heard_n1 and bool(rx_res.payload_ok) and est >= 5.0
                    ):
                        return "N1", "N1"
                return "G0", "G0"
            est, evm = est - NARROW_SNR_OFFSET_DB, evm + NARROW_SNR_OFFSET_DB
        return wide_reply, self.acm.recommend_gear_for_snr(
            est,
            evm,
            delay_spread_ms=tau_ms,
            doppler_coherence=dop_coh,
        )

    def _wait_rx_turnaround_guard(self) -> bool:
        """Wait out any remaining real-radio RX-to-TX turnaround guard (0.0 on sim/UDP backends)."""
        guard = float(getattr(self.backend, "rx_turnaround_guard_sec", lambda: 0.0)())
        if guard <= 0.0:
            return True
        with self._lock:
            last_rx = self._last_rx_burst_mono
        if last_rx > 0.0:
            target = last_rx + guard
            while True:
                if self.tx_hold or self._stopping:
                    return False
                rem = target - time.monotonic()
                if rem <= 0.0:
                    break
                time.sleep(min(0.02, rem))
        return not (self.tx_hold or self._stopping)

    def _send_sack(
        self,
        dst: CallsignAddress,
        ack_seq: int,
        ok: bool,
        next_rv: int,
        rx_res: HARQRxResult,
        reply_narrow: bool | None = None,
        carrier_hz: float = USB_CARRIER_HZ,
        session_id: int = 0,
        ack_bitmap: int | None = None,
        sub_count: int = 0,
        force_robust: bool = False,
        expect_peer_followup: bool = False,
    ) -> None:
        use_narrow = self.narrow_only if reply_narrow is None else bool(reply_narrow)
        # Compact 32-byte L2 v2 binary SACK fits in a single G2 codeword (0.56 s) when wide ACK arrives at +8 dB+
        # AND our own TX ACM toward this peer is at G2+ (#39: never transmit HARQ NACKs at G2, and step down
        # immediately on peer NACK / duplicate-seq feedback over asymmetric HF paths).
        heard_narrow = bool(rx_res.header is not None and rx_res.header.narrow_mode)
        g2_idx = self.acm.index_map.get("G2")
        fast_ok = (
            bool(ok)
            and not force_robust
            and rx_res.est_snr_db >= 8.0
            and g2_idx is not None
            and self.acm.max_idx >= g2_idx
            and self.acm.current_idx >= g2_idx
            and not heard_narrow
        )
        ack_gear, rec_gear = self._reply_and_rec_gear(rx_res, use_narrow, "G2" if fast_ok else self.control_gear)
        rec_gear = self._rec_gear_for_peer(rec_gear, use_narrow)
        sess_bound = bool(session_id != 0 or (self.state == "CONNECTED" and self.peer_addr == dst))
        # Asymmetric HF path optimization: if the incoming burst was weak/narrow (G0/N1) but our
        # OWN outbound path toward this peer has proven wide G1+ (or N1) headroom via peer SACKs,
        # send our SACK at G1 (1.09 s) or N1 (2.7 s) instead of burning 7.94 s on G0.
        now_m = time.monotonic()
        fresh_outbound = (
            self._outbound_report_mono is not None
            and (now_m - self._outbound_report_mono) <= SACK_UPGRADE_MAX_REPORT_AGE_SEC
            and (self._sack_upgrade_blocked_mono is None or self._outbound_report_mono > self._sack_upgrade_blocked_mono)
        )
        if sess_bound and ok and not force_robust and not use_narrow and fresh_outbound:
            out_snr = self.acm.snr_ewma_db
            if out_snr is not None and ack_gear in ("G0", "N1"):
                out_gear = self.acm.current_gear.gear_id
                out_is_wide = out_gear not in ("G0", "N1", "N2", "N3")
                if rx_res.delay_spread_ms < 2.25 and out_is_wide and out_snr >= 3.0:
                    ack_gear = self.control_gear
                elif ack_gear == "G0" and out_gear == "N1" and out_snr >= -1.5:
                    ack_gear = "N1"
        elif force_robust and heard_narrow and self._last_sent_sack is not None:
            # Our previous SACK was lost: step strictly down and stop upgrading SACKs until the peer
            # reports on our outbound path again.
            prev_g = str(self._last_sent_sack.get("gear_id", ""))
            if prev_g != "G0":
                self._sack_upgrade_blocked_mono = now_m
            prev_is_wide = prev_g not in ("G0", "N1", "N2", "N3", "")
            ack_is_wide = ack_gear not in ("G0", "N1", "N2", "N3")
            if prev_is_wide and ack_is_wide:
                ack_gear = "N1" if rx_res.est_snr_db >= NARROW_EST_SNR_FOR_N1_DB else "G0"
            elif prev_g == "N1" and ack_gear == "N1":
                ack_gear = "G0"
        meta: dict[str, Any] = {
            "ack_seq": int(ack_seq),
            "ok": bool(ok),
            "next_rv": int(next_rv),
            "sub_count": int(sub_count),
            "snr": round(float(rx_res.est_snr_db), 1),
            "evm": round(float(rx_res.evm_db), 1),
            "rec_gear": rec_gear,
        }
        if ack_bitmap is not None:
            meta["ack_bitmap"] = int(ack_bitmap) & 0xFFFF
        sack_seq = self._alloc_seq()
        sack = L2Frame(
            ftype=FrameType.SACK,
            src=self._session_local_addr(),
            dst=dst,
            seq=sack_seq,
            session_id=int(session_id) & 0xFFFF,
            flags=make_flags(narrow=use_narrow),
            meta=meta,
        )
        if sess_bound:
            self._last_sent_sack = {
                "sack_seq": sack_seq,
                "frame": sack,
                "carrier_hz": float(carrier_hz),
                "sess_bound": sess_bound,
                "gear_id": ack_gear,
                "retried": False,
            }
        self._queue_control_tx(
            sack,
            ack_gear,
            float(carrier_hz),
            session_bound=sess_bound,
            expect_peer_followup=bool(sess_bound and ((not ok) or expect_peer_followup)),
        )

    def _maybe_reply_stale_disconnect_locked(self, frame: L2Frame, rx: HARQRxResult, pkt: RxBurstPacket) -> None:
        """If we recently disconnected from (frame.src, frame.session_id) and our DISCONNECT collided
        in half-duplex (#39), send one rate-limited DISCONNECT so the peer stops retrying."""
        if self.state != "IDLE" or self.tx_hold or not self.accept_inbound_connects or frame.session_id == 0:
            return
        last = getattr(self, "_last_disconnected_session", None)
        if last is None:
            return
        peer_str, disc_sid, disc_mono = last
        now = time.monotonic()
        if now - disc_mono > 120.0:
            self._last_disconnected_session = None
            return
        if frame.src.format() != peer_str or frame.session_id != disc_sid:
            return
        if now - getattr(self, "_stale_disc_reply_mono", -1e9) < 6.0:
            return
        self._stale_disc_reply_mono = now
        use_narrow = bool((rx.header is not None and rx.header.narrow_mode) or self.narrow_only or self.narrow_locked)
        reply_gear, _ = self._reply_and_rec_gear(rx, use_narrow, self.control_gear)
        reply_slot = float(pkt.carrier_hz) if (rx.header is not None and rx.header.narrow_mode) else USB_CARRIER_HZ
        disc = L2Frame(
            ftype=FrameType.DISCONNECT,
            src=self.local_addr,
            dst=frame.src,
            seq=self._alloc_seq(),
            session_id=disc_sid,
            flags=make_flags(eot_id=True, narrow=use_narrow),
            meta={"id": f"DE {self.local_addr.format()} SK"},
        )
        self._trace(
            f"[L2] Stale DATA from recently disconnected {peer_str} (sid=0x{disc_sid:04x}) — re-sending DISCONNECT ({reply_gear})"
        )
        self._queue_control_tx(
            disc,
            reply_gear,
            reply_slot,
            session_bound=False,
            is_interrogation_reply=True,
        )

    def _deliver_stream_subframe_locked(
        self,
        *,
        seq: int,
        sub_idx: int,
        stream_id: int,
        stream_offset: int,
        payload: bytes,
        comp_alg: int,
        is_fin: bool,
        is_urgent: bool,
        tx_epoch: int = 0,
    ) -> list[tuple[int, int, bytes, bool]]:
        """Decompress, deduplicate, reassemble, and return contiguous in-order deliveries. Must hold self._lock."""
        dedup_key = (int(seq), int(sub_idx))
        if dedup_key in self._rx_delivered_seqs:
            return []
        try:
            raw_data = decompress_payload(payload, comp_alg)
        except Exception:
            return []
        self._rx_delivered_seqs[dedup_key] = None
        if len(self._rx_delivered_seqs) > 1024:
            keep = list(self._rx_delivered_seqs.keys())[-512:]
            self._rx_delivered_seqs = dict.fromkeys(keep)

        # Never let an incoming frame overwrite the local application's stream settings
        st = self._streams.get(stream_id) or self.open_stream(stream_id, urgent=is_urgent)
        off = int(stream_offset)
        ep = int(tx_epoch) & 1
        # A different epoch on an open stream means the sender aborted and restarted (its abort
        # frame was lost): it only flips after the previous transfer was fully ACKed (we are then
        # closed) or after an abort. Mirrors Rust `deliver_stream_data_locked`.
        if st.rx_closed or ep != st.rx_epoch:
            if st.rx_closed and ep == st.rx_epoch:
                # Re-chunked or duplicate retry of the JUST-COMPLETED transfer (our FIN SACK was lost):
                # caller already SACKed this frame, so ignore without re-delivering!
                return []
            # Fresh transfer starting on a previously completed stream (tx_epoch flipped, e.g. second file on Stream #2)
            st.rx_offset = 0
            st.rx_closed = False
            st.rx_aborted = False
            st.rx_fin_offset = None
            st.rx_ooo.clear()
            st.rx_epoch = ep
            # Receiving data on `ep` proves the peer already moved on, so stop retrying any RX abort for `ep`.
            self._unacked_aborts = [
                u
                for u in self._unacked_aborts
                if not (
                    u.frame.stream_id == stream_id
                    and u.frame.meta.get("side") == "rx"
                    and u.frame.meta.get("epoch") == ep
                )
            ]

        if is_fin:
            fin_end = off + len(raw_data)
            st.rx_fin_offset = fin_end if st.rx_fin_offset is None else max(st.rx_fin_offset, fin_end)

        # A re-chunked retry (#4) can start inside data we already have: keep only its new part
        # (or just its FIN, when every byte already arrived in an earlier frame without one).
        skip = st.rx_offset - off
        if 0 < skip < len(raw_data) or (skip == len(raw_data) > 0 and is_fin and not st.rx_closed):
            raw_data = raw_data[skip:]
            off = st.rx_offset
        if off >= st.rx_offset and (raw_data or is_fin):  # empty frames without FIN are liveness probes
            if off not in st.rx_ooo or len(raw_data) > len(st.rx_ooo[off]):
                prev_len = len(st.rx_ooo.get(off, b""))
                cur_total = sum(len(v) for v in st.rx_ooo.values())
                if off == st.rx_offset or (cur_total - prev_len + len(raw_data)) <= MAX_RX_OOO_BYTES_PER_STREAM:
                    st.rx_ooo[off] = raw_data
                else:
                    # Already SACKed, so the sender will not resend it: make the loss visible.
                    self._deferred_traces.append(
                        f"[L2] Stream #{stream_id} out-of-order buffer full ({cur_total} B, cap "
                        f"{MAX_RX_OOO_BYTES_PER_STREAM} B): dropped {len(raw_data)} B at offset {off} "
                        f"(expecting {st.rx_offset})"
                    )

        delivered: list[tuple[int, int, bytes, bool]] = []
        # Deliver contiguous in-order chunks starting at st.rx_offset
        while st.rx_offset in st.rx_ooo:
            chunk = st.rx_ooo.pop(st.rx_offset)
            cur_off = st.rx_offset
            st.rx_offset += len(chunk)
            self.bytes_rx_app += len(chunk)
            # Re-chunked retries can leave pieces that start inside the data just delivered: keep only their new part
            for old_off in [o for o in st.rx_ooo if o < st.rx_offset]:
                rest = st.rx_ooo.pop(old_off)[st.rx_offset - old_off :]
                if len(rest) > len(st.rx_ooo.get(st.rx_offset, b"")):
                    st.rx_ooo[st.rx_offset] = rest
            chunk_fin = st.rx_fin_offset is not None and st.rx_offset >= st.rx_fin_offset
            if chunk_fin:
                st.rx_closed = True
                # A completed transfer is not an aborted one: a retransmit of its final burst
                # (our FIN SACK lost) must get a SACK, never a STREAM_RESUME abort.
                st.rx_aborted = False
                st.rx_fin_offset = None
            delivered.append((st.stream_id, cur_off, chunk, chunk_fin))
        return delivered

    def _record_heard_and_spot(
        self,
        src_call: str,
        rx: HARQRxResult,
        pkt: RxBurstPacket,
        ftype_name: str,
        dst_str: str = "",
        grid: str = "",
        pwr_dbm: int | None = None,
        caps: int = 0,
        stream_id: int | None = None,
        emit_spot: bool = True,
    ) -> dict[str, Any]:
        """Update passive Heard List and optionally emit a unified propagation SPOT_RX event."""
        now_mono = time.monotonic()
        now_utc = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        dial_hz = self.backend.get_dial_freq_hz()
        carrier_hz = float(pkt.carrier_hz)
        rf_freq_hz = (dial_hz + carrier_hz + float(rx.total_cfo_hz)) if (dial_hz is not None and dial_hz > 0) else None
        heard_narrow = rx.header is not None and rx.header.narrow_mode
        wide_est = rx.est_snr_db - NARROW_SNR_OFFSET_DB if heard_narrow else rx.est_snr_db
        wide_evm = rx.evm_db + NARROW_SNR_OFFSET_DB if heard_narrow else rx.evm_db
        narrow_est = rx.est_snr_db if heard_narrow else rx.est_snr_db + NARROW_SNR_OFFSET_DB
        narrow_evm = rx.evm_db if heard_narrow else rx.evm_db - NARROW_SNR_OFFSET_DB
        rec_wide = (
            self.acm.recommend_gear_for_snr(
                wide_est,
                wide_evm,
                delay_spread_ms=rx.delay_spread_ms,
                doppler_coherence=rx.doppler_coherence,
            )
            if not self.narrow_only
            else "G2"
        )
        rec_narrow = recommend_narrow_gear_for_snr(
            narrow_est, narrow_evm, delay_spread_ms=rx.delay_spread_ms
        )
        gear_id = rx.header.gear_id if rx.header is not None else "G0"
        cs_key = src_call.strip().upper()

        with self._lock:
            prev = self._heard.get(cs_key)
            self._heard[cs_key] = HeardStation(
                callsign=cs_key,
                last_seen_utc=now_utc,
                last_seen_mono=now_mono,
                snr_db=float(rx.est_snr_db),
                evm_db=float(rx.evm_db),
                cfo_hz=float(rx.total_cfo_hz),
                carrier_hz=carrier_hz,
                rf_freq_hz=rf_freq_hz,
                gear_id=gear_id,
                rec_wide_gear=rec_wide,
                rec_narrow_gear=rec_narrow,
                delay_spread_ms=float(rx.delay_spread_ms),
                doppler_coherence=float(rx.doppler_coherence),
                grid=grid or (prev.grid if prev is not None else ""),
                pwr_dbm=pwr_dbm if pwr_dbm is not None else (prev.pwr_dbm if prev is not None else None),
                caps=caps if caps else (prev.caps if prev is not None else 0),
                last_ftype=ftype_name,
                last_dst=dst_str,
                rx_count=(prev.rx_count + 1) if prev is not None else 1,
            )
            cutoff_heard = now_mono - HEARD_TTL_SEC
            stale_keys = [k for k, h in self._heard.items() if h.last_seen_mono < cutoff_heard]
            for k in stale_keys:
                del self._heard[k]
            while len(self._heard) > MAX_HEARD_STATIONS:
                oldest_key = min(self._heard.items(), key=lambda kv: kv[1].last_seen_mono)[0]
                del self._heard[oldest_key]

        spot = {
            "ts_utc": now_utc,
            "rx_call": self.local_addr.format(),
            "src": cs_key,
            "dst": dst_str,
            "ftype": ftype_name,
            "stream_id": stream_id,
            "gear": gear_id,
            "mode": "OHF500" if (rx.header is not None and rx.header.narrow_mode) else "OHF2800",
            "rf_freq_hz": round(rf_freq_hz, 1) if rf_freq_hz is not None else None,
            "dial_freq_hz": round(dial_hz, 1) if dial_hz is not None else None,
            "carrier_hz": round(carrier_hz, 1),
            "cfo_hz": round(float(rx.total_cfo_hz), 2),
            "snr_db": round(float(rx.est_snr_db), 2),
            "evm_db": round(float(rx.evm_db), 2),
            "delay_spread_ms": round(float(rx.delay_spread_ms), 3),
            "coherence": round(float(rx.doppler_coherence), 3),
            "tx_grid": grid,
            "tx_pwr_dbm": pwr_dbm,
            "caps": caps,
        }
        if emit_spot and self.on_spot_rx is not None:
            self.on_spot_rx(spot)
        if self.on_burst_telemetry is not None:
            try:
                self.on_burst_telemetry(rx, spot)
            except Exception:
                pass
        return spot

    def _handle_rx_packet(self, pkt: RxBurstPacket) -> None:
        try:
            self._handle_rx_packet_inner(pkt)
        finally:
            cb = self.on_rx_burst_done
            if cb is not None:
                cb()

    def _handle_rx_packet_inner(self, pkt: RxBurstPacket) -> None:
        with self._lock:
            self._last_rx_burst_mono = float(pkt.timestamp) if (pkt.timestamp and pkt.timestamp > 0.0) else time.monotonic()
        if pkt.is_baseband:
            rx = self.phy.decode_harq_baseband(pkt.samples, mode=pkt.mode_hint, carrier_hz=pkt.carrier_hz)
            rx.carrier_hz = float(pkt.carrier_hz)
            rx_peak = float(np.max(np.abs(pkt.samples))) if len(pkt.samples) else 0.0
            rx_rms = float(np.sqrt(np.mean(np.abs(pkt.samples) ** 2))) if len(pkt.samples) else 0.0
        else:
            rx = self.phy.decode_harq_usb_audio(
                pkt.samples,
                fs_audio=pkt.fs_hz,
                carrier_hz=pkt.carrier_hz,
                mode=pkt.mode_hint,
            )
            rx_peak = float(np.max(np.abs(pkt.samples))) if len(pkt.samples) else 0.0
            rx_rms = float(np.sqrt(np.mean(pkt.samples ** 2))) if len(pkt.samples) else 0.0

        if not rx.detected or not rx.header_ok or rx.header is None:
            if rx.detected:
                z = rx.sync.metric_z if rx.sync else 0.0
                self._trace(f"[RX] Preamble Z={z:.1f} | Hdr=FAIL | CFO={rx.total_cfo_hz:+.1f}Hz SNR={rx.est_snr_db:+.1f}dB peak={rx_peak:.3f}")
                if self.logger is not None:
                    wav_p = self.logger.maybe_save_failed_wav(pkt.samples, pkt.fs_hz, pkt.is_baseband, reason="hdrfail")
                    self.logger.log_event(
                        "rx",
                        detected=True,
                        hdr_ok=False,
                        pay_ok=False,
                        z=round(z, 1),
                        cfo_hz=round(rx.total_cfo_hz, 2),
                        snr_db=round(rx.est_snr_db, 2),
                        rx_peak=round(rx_peak, 4),
                        rx_rms=round(rx_rms, 4),
                        saved_wav=wav_p,
                    )
            return

        with self._lock:
            self.last_rx_snr_db = rx.est_snr_db
            self.last_rx_evm_db = rx.evm_db
            self.last_rx_cfo_hz = rx.total_cfo_hz
            self.last_delay_spread_ms = rx.delay_spread_ms
            self.last_doppler_coherence = rx.doppler_coherence
            self.rx_channel_seq += 1
            self.last_rx_doppler_hz = float(getattr(rx, "est_doppler_hz", 0.0))
            self.last_rx_blanked_frac = float(getattr(rx, "blanked_fraction", 0.0))
            ch_prof = getattr(rx, "ch_h_profile_db", None)
            if ch_prof:
                self.last_rx_h_profile_db = [round(float(v), 1) for v in ch_prof]
                self.last_rx_h_profile_wide = gear_is_wide(rx.header.gear_id)
            if rx.hum_freq_hz > 0.0:
                self.last_hum_freq_hz = rx.hum_freq_hz
            if rx.harq_combined and rx.payload_ok:
                self.harq_repairs_rx += 1

        # Case 0: L1 Header-Only Micro-Beacon (n_payload_blocks == 0)!
        if rx.header.is_beacon and rx.header.beacon is not None:
            binfo: BeaconInfo = rx.header.beacon
            with self._lock:
                self.frames_rx += 1
            self._trace(
                f"[RX] BEACON {rx.header.callsign} ({rx.header.gear_id} @{pkt.carrier_hz:.0f}Hz seq={binfo.beacon_seq}) | "
                f"grid={binfo.grid or '-'} pwr={binfo.pwr_dbm}dBm caps={binfo.caps_names()} | "
                f"SNR={rx.est_snr_db:+.1f}dB tau={rx.delay_spread_ms:.2f}ms coh={rx.doppler_coherence:.2f}"
            )
            spot = self._record_heard_and_spot(
                src_call=rx.header.callsign,
                rx=rx,
                pkt=pkt,
                ftype_name="BEACON",
                dst_str="BEACON",
                grid=binfo.grid,
                pwr_dbm=binfo.pwr_dbm,
                caps=binfo.caps,
                stream_id=int(StreamID.TELEMETRY),
                emit_spot=True,
            )
            if self.logger is not None:
                self.logger.log_event(
                    "rx",
                    detected=True,
                    hdr_ok=True,
                    pay_ok=True,
                    ftype="BEACON",
                    src=rx.header.callsign,
                    gear=rx.header.gear_id,
                    seq=binfo.beacon_seq,
                    grid=binfo.grid,
                    pwr_dbm=binfo.pwr_dbm,
                    caps=binfo.caps,
                    snr_db=round(rx.est_snr_db, 2),
                    evm_db=round(rx.evm_db, 2),
                    delay_spread_ms=round(rx.delay_spread_ms, 3),
                    coherence=round(rx.doppler_coherence, 3),
                    **({"h_profile_db": getattr(rx, "ch_h_profile_db", ())} if getattr(rx, "ch_h_profile_db", ()) else {}),
                    doppler_hz=round(float(getattr(rx, "est_doppler_hz", 0.0)), 2),
                    blanked_frac=round(float(getattr(rx, "blanked_fraction", 0.0)), 4),
                    **({"noise_var": float(getattr(rx, "est_noise_var", 0.0))} if float(getattr(rx, "est_noise_var", 0.0)) > 0.0 else {}),
                    cfo_hz=round(rx.total_cfo_hz, 2),
                    carrier_hz=round(pkt.carrier_hz, 1),
                )
            if self.on_beacon_rx is not None:
                self.on_beacon_rx(
                    {
                        **spot,
                        "beacon_seq": binfo.beacon_seq,
                        "caps_names": binfo.caps_names(),
                    }
                )
            if self.on_status_update is not None:
                self.on_status_update(self.get_status())
            return

        # Case A: Header decoded cleanly, but outer Payload CRC-32 FAILED!
        # First check if this is a partially intact DATA_BURST (#11) whose directory CRC-16 and >=1
        # subframe CRC-32s passed -> salvage good subframes immediately and SACK with selective bitmap!
        if not rx.payload_ok:
            if rx.raw_decoded_bytes:
                p_hdr, p_bm, p_sc, p_valid = unpack_partial_data_burst(rx.raw_decoded_bytes)
                if p_hdr is not None and p_bm != 0 and p_sc > 0 and p_hdr.seq == rx.header.seq_num:
                    p_to_us = self._is_addressed_to_us(p_hdr.dst)
                    delivered_p: list[tuple[int, int, bytes, bool]] = []
                    salvaged_ok = False
                    reply_slot_p = USB_CARRIER_HZ
                    sess_id_p = 0
                    with self._lock:
                        sess_ok_p = self.session_id == 0 or p_hdr.session_id == self.session_id
                        if (
                            p_to_us
                            and self.state == "CONNECTED"
                            and self.peer_addr is not None
                            and p_hdr.src == self.peer_addr
                            and sess_ok_p
                        ):
                            salvaged_ok = True
                            self.frames_rx += 1
                            self._consecutive_link_timeouts = 0
                            self._last_peer_rx_mono = time.monotonic()
                            self._busy_tx_wait_since = 0.0
                            reply_slot_p = self.session_carrier_hz
                            sess_id_p = self.session_id
                            for sub_i, sf in p_valid:
                                delivered_p.extend(
                                    self._deliver_stream_subframe_locked(
                                        seq=p_hdr.seq,
                                        sub_idx=sub_i,
                                        stream_id=sf.stream_id,
                                        stream_offset=sf.stream_offset,
                                        payload=sf.payload,
                                        comp_alg=sf.comp_alg,
                                        is_fin=sf.is_fin,
                                        is_urgent=sf.is_urgent,
                                        tx_epoch=sf.tx_epoch,
                                    )
                                )
                    self._flush_deferred_traces()
                    if salvaged_ok:
                        self.backend.notify_peer_frame_decoded()
                        # Clear PHY HARQ buffer entry: selective SACK moves sender to fresh seq for missing subframes
                        self.phy.clear_harq_entry(rx.header.callsign, rx.header.seq_num)
                        all_ok = len(p_valid) == p_sc
                        self._record_heard_and_spot(
                            src_call=p_hdr.src.format(),
                            rx=rx,
                            pkt=pkt,
                            ftype_name="DATA_BURST",
                            dst_str=p_hdr.dst.format(),
                            stream_id=p_hdr.stream_id,
                            emit_spot=True,
                        )
                        self._trace(
                            f"[RX] DATA_BURST PARTIAL {p_hdr.src.format()}->{p_hdr.dst.format()} "
                            f"({rx.header.gear_id} seq={p_hdr.seq}) salvaged {len(p_valid)}/{p_sc} "
                            f"(bitmap=0x{p_bm:04x}) -> selective SACK"
                        )
                        if self.logger is not None:
                            self.logger.log_event(
                                "rx",
                                detected=True,
                                hdr_ok=True,
                                pay_ok=all_ok,
                                ftype="DATA_BURST_PARTIAL",
                                src=p_hdr.src.format(),
                                dst=p_hdr.dst.format(),
                                gear=rx.header.gear_id,
                                seq=p_hdr.seq,
                                salvaged=len(p_valid),
                                sub_count=p_sc,
                                ack_bitmap=p_bm,
                                snr_db=round(rx.est_snr_db, 2),
                                evm_db=round(rx.evm_db, 2),
                                **({"h_profile_db": rx.ch_h_profile_db} if rx.ch_h_profile_db else {}),
                                doppler_hz=round(rx.est_doppler_hz, 2),
                                blanked_frac=round(rx.blanked_fraction, 4),
                                **({"noise_var": rx.est_noise_var} if rx.est_noise_var > 0.0 else {}),
                            )
                        self._send_sack(
                            p_hdr.src,
                            ack_seq=p_hdr.seq,
                            ok=all_ok,
                            next_rv=0,
                            rx_res=rx,
                            carrier_hz=reply_slot_p,
                            session_id=sess_id_p,
                            ack_bitmap=p_bm,
                            sub_count=p_sc,
                            expect_peer_followup=True,
                        )
                        for sid, off, chunk, fin in delivered_p:
                            if self.on_stream_data is not None:
                                self.on_stream_data(sid, off, chunk, fin)
                        if self.on_status_update is not None:
                            self.on_status_update(self.get_status())
                        return

            self._record_heard_and_spot(
                src_call=rx.header.callsign,
                rx=rx,
                pkt=pkt,
                ftype_name="HDR_ONLY",
                emit_spot=False,
            )
            self._trace(
                f"[RX] Hdr=OK ({rx.header.callsign} {rx.header.gear_id} seq={rx.header.seq_num} rv={rx.rv}) | "
                f"Pay=CRC_FAIL -> NACK next_rv={rx.next_rv_needed} | SNR={rx.est_snr_db:+.1f}dB EVM={rx.evm_db:.1f}dB CFO={rx.total_cfo_hz:+.1f}Hz peak={rx_peak:.3f}"
            )
            if self.logger is not None:
                wav_p = self.logger.maybe_save_failed_wav(
                    pkt.samples, pkt.fs_hz, pkt.is_baseband, reason=f"crcfail_rv{rx.rv}", gear_id=rx.header.gear_id, seq=rx.header.seq_num
                )
                self.logger.log_event(
                    "rx",
                    detected=True,
                    hdr_ok=True,
                    pay_ok=False,
                    src=rx.header.callsign,
                    gear=rx.header.gear_id,
                    seq=rx.header.seq_num,
                    rv=rx.rv,
                    next_rv=rx.next_rv_needed,
                    snr_db=round(rx.est_snr_db, 2),
                    evm_db=round(rx.evm_db, 2),
                    delay_spread_ms=round(rx.delay_spread_ms, 3),
                    coherence=round(rx.doppler_coherence, 3),
                    **({"h_profile_db": getattr(rx, "ch_h_profile_db", ())} if getattr(rx, "ch_h_profile_db", ()) else {}),
                    doppler_hz=round(float(getattr(rx, "est_doppler_hz", 0.0)), 2),
                    blanked_frac=round(float(getattr(rx, "blanked_fraction", 0.0)), 4),
                    **({"noise_var": float(getattr(rx, "est_noise_var", 0.0))} if float(getattr(rx, "est_noise_var", 0.0)) > 0.0 else {}),
                    cfo_hz=round(rx.total_cfo_hz, 2),
                    sro_ppm=round(rx.sro_ppm, 1),
                    hum_hz=round(rx.hum_freq_hz, 2),
                    hum_gain_db=round(rx.hum_gain_db, 2),
                    rx_peak=round(rx_peak, 4),
                    rx_rms=round(rx_rms, 4),
                    saved_wav=wav_p,
                )
            # Only NACK frames from our actively connected peer (never random CQ/beacons or idle leftovers)
            with self._lock:
                peer = self.peer_addr if self.state == "CONNECTED" else None
                reply_slot = self.session_carrier_hz
                sess_id = self.session_id
            if peer is not None and rx.header.callsign.upper() == peer.format().upper():
                self._send_sack(
                    peer,
                    ack_seq=rx.header.seq_num,
                    ok=False,
                    next_rv=rx.next_rv_needed,
                    rx_res=rx,
                    carrier_hz=reply_slot,
                    session_id=sess_id,
                    ack_bitmap=0,
                    sub_count=0,
                )
            return

        # Case B: Payload CRC-32 PASSED -> unpack L2Frame
        try:
            frame = unpack_l2_frame(rx.payload)
        except Exception:
            return
        hum_s = f" Hum={rx.hum_freq_hz:.0f}Hz" if rx.hum_freq_hz > 0 else ""
        comb_s = f" HARQ({rx.harq_rv_count}RVs)" if rx.harq_combined else ""
        self._trace(
            f"[RX] {frame.ftype.name} {frame.src.format()}->{frame.dst.format()} "
            f"({rx.header.gear_id} @{pkt.carrier_hz:.0f}Hz seq={frame.seq} rv={rx.rv}{comb_s}) | "
            f"SNR={rx.est_snr_db:+.1f}dB EVM={rx.evm_db:.1f}dB tau={rx.delay_spread_ms:.2f}ms CFO={rx.total_cfo_hz:+.1f}Hz peak={rx_peak:.3f}{hum_s}"
        )
        if self.logger is not None:
            self.logger.log_event(
                "rx",
                detected=True,
                hdr_ok=True,
                pay_ok=True,
                ftype=frame.ftype.name,
                src=frame.src.format(),
                dst=frame.dst.format(),
                stream_id=frame.stream_id,
                gear=rx.header.gear_id,
                carrier_hz=round(pkt.carrier_hz, 1),
                seq=frame.seq,
                rv=rx.rv,
                harq_rvs=rx.harq_rv_count,
                payload_bytes=len(rx.payload),
                snr_db=round(rx.est_snr_db, 2),
                evm_db=round(rx.evm_db, 2),
                delay_spread_ms=round(rx.delay_spread_ms, 3),
                coherence=round(rx.doppler_coherence, 3),
                **({"h_profile_db": rx.ch_h_profile_db} if rx.ch_h_profile_db else {}),
                doppler_hz=round(rx.est_doppler_hz, 2),
                blanked_frac=round(rx.blanked_fraction, 4),
                **({"noise_var": rx.est_noise_var} if rx.est_noise_var > 0.0 else {}),
                cfo_hz=round(rx.total_cfo_hz, 2),
                sro_ppm=round(rx.sro_ppm, 1),
                hum_hz=round(rx.hum_freq_hz, 2),
                hum_gain_db=round(rx.hum_gain_db, 2),
                rx_peak=round(rx_peak, 4),
                rx_rms=round(rx_rms, 4),
            )

        # Extract optional telemetry grid/power for Heard List + unified SPOT_RX
        tx_grid = ""
        tx_pwr_dbm: int | None = None
        if frame.ftype == FrameType.DGRAM and frame.stream_id == int(StreamID.TELEMETRY) and frame.payload:
            try:
                t_obj = cbor_loads(frame.payload)
                if isinstance(t_obj, dict):
                    tx_grid = str(t_obj.get("grid", "")).strip()
                    if "pwr_dbm" in t_obj:
                        tx_pwr_dbm = int(t_obj["pwr_dbm"])
            except Exception:
                pass

        spot = self._record_heard_and_spot(
            src_call=frame.src.format(),
            rx=rx,
            pkt=pkt,
            ftype_name=frame.ftype.name,
            dst_str=frame.dst.format(),
            grid=tx_grid,
            pwr_dbm=tx_pwr_dbm,
            stream_id=frame.stream_id,
            emit_spot=True,
        )

        # Filter addressing: accept frames addressed to us (primary or MYCALL alias), broadcast/anycast, or promiscuous DGRAM monitor!
        addressed_to_us = self._is_addressed_to_us(frame.dst)
        if frame.ftype == FrameType.DGRAM:
            if not addressed_to_us and not frame.dst.broadcast and not self.monitor_dgrams:
                return
            now_mono = time.monotonic()
            dedup_key = (frame.src.format(), frame.seq)
            with self._lock:
                self.frames_rx += 1
                # Evict stale dedup entries
                if len(self._rx_dgram_dedup) > 256:
                    cutoff = now_mono - self.dgram_dedup_ttl_sec
                    self._rx_dgram_dedup = {k: ts for k, ts in self._rx_dgram_dedup.items() if ts >= cutoff}
                prev_ts = self._rx_dgram_dedup.get(dedup_key)
                is_dup = (prev_ts is not None) and ((now_mono - prev_ts) <= self.dgram_dedup_ttl_sec)
                self._rx_dgram_dedup[dedup_key] = now_mono

            # Stateless 1-shot ACK for FLAG_ACK_REQ datagrams (re-ACK even on Chase retry duplicate!)
            if (
                frame.is_ack_req
                and not self.tx_hold
                and self.accept_inbound_connects
                and (addressed_to_us or (frame.dst.broadcast and self.auto_ack_anycast_dgrams))
            ):
                self._last_interrogation_mono = time.monotonic()
                force_n = rx.header.narrow_mode or self.narrow_only or self.narrow_locked
                if self.unattended:
                    dial_hz = self.backend.get_dial_freq_hz()
                    if not self.backend.has_live_cat_freq() or dial_hz is None:
                        force_n = True
                    elif not in_acds_wide_subband(dial_hz, pkt.carrier_hz, "G2"):
                        force_n = True
                self._send_sack(
                    frame.src,
                    ack_seq=frame.seq,
                    ok=True,
                    next_rv=0,
                    rx_res=rx,
                    reply_narrow=force_n,
                    carrier_hz=pkt.carrier_hz,
                )

            if not is_dup:
                if self.on_dgram_rx is not None:
                    self.on_dgram_rx(frame.src, frame.stream_id, frame.payload, rx.est_snr_db)
                if self.on_dgram_rx_meta is not None:
                    self.on_dgram_rx_meta(
                        {
                            "src": frame.src.format(),
                            "dst": frame.dst.format(),
                            "addressed_to_us": addressed_to_us,
                            "broadcast": frame.dst.broadcast,
                            "stream_id": frame.stream_id,
                            "seq": frame.seq,
                            "gear": rx.header.gear_id,
                            "rv": rx.rv,
                            "harq_combined": rx.harq_combined,
                            "ack_req": frame.is_ack_req,
                            "snr_db": round(float(rx.est_snr_db), 2),
                            "evm_db": round(float(rx.evm_db), 2),
                            "cfo_hz": round(float(rx.total_cfo_hz), 2),
                            "carrier_hz": round(float(pkt.carrier_hz), 1),
                            "rf_freq_hz": spot["rf_freq_hz"],
                            "delay_spread_ms": round(float(rx.delay_spread_ms), 3),
                            "coherence": round(float(rx.doppler_coherence), 3),
                            "ts_utc": spot["ts_utc"],
                            "payload": frame.payload,
                        }
                    )
            if self.on_status_update is not None:
                self.on_status_update(self.get_status())
            return

        if not addressed_to_us and not frame.dst.broadcast:
            return

        with self._lock:
            self.frames_rx += 1
            sess_matches = self.session_id == 0 or frame.session_id == self.session_id
            is_from_peer = (
                self.peer_addr is not None
                and frame.src == self.peer_addr
                and (frame.ftype == FrameType.CONNECT or sess_matches)
            )
            if is_from_peer:
                self._consecutive_link_timeouts = 0
                self._last_peer_rx_mono = time.monotonic()
                self._busy_tx_wait_since = 0.0
        if is_from_peer:
            # Skip busy hang timer when the signal just heard was our own session peer (#5)
            self.backend.notify_peer_frame_decoded()

        if frame.ftype == FrameType.ID_FRAME:
            if self.on_status_update is not None:
                self.on_status_update(self.get_status())
            return

        if frame.ftype == FrameType.CONNECT:
            if not addressed_to_us:
                return
            with self._lock:
                if not self.accept_inbound_connects:
                    return
                if self.tx_hold:
                    self._trace(f"[TX-HOLD] Ignored inbound CONNECT from {frame.src.format()} while TX Hold is ON")
                    return
                rx_slot_hz = float(pkt.carrier_hz) if rx.header.narrow_mode else USB_CARRIER_HZ
                # Issue #3: Never let a third station hijack an active CONNECTING / CONNECTED session!
                # Send a rate-limited explicit CONN_BUSY so the caller returns to IDLE immediately
                # instead of burning connect retries, AND probe our peer if silent >= 30 s.
                if self.state in ("CONNECTED", "CONNECTING") and self.peer_addr is not None and frame.src != self.peer_addr:
                    if self._probe_silent_peer():
                        self._trace(
                            f"[L2] Deferred CONNECT from {frame.src.format()}: probing silent peer {self.peer_addr.format()}"
                        )
                        return
                    self._trace(
                        f"[L2] Busy ({self.state} with {self.peer_addr.format()}) — rejecting CONNECT from {frame.src.format()} with CONN_BUSY"
                    )
                    caller_key = frame.src.format()
                    now_b = time.monotonic()
                    if (now_b - self._busy_reply_sent.get(caller_key, -1e9)) >= CONN_BUSY_COOLDOWN_SEC:
                        self._busy_reply_sent[caller_key] = now_b
                        if len(self._busy_reply_sent) > 64:
                            cutoff = now_b - 60.0
                            self._busy_reply_sent = {k: ts for k, ts in self._busy_reply_sent.items() if ts >= cutoff}
                        force_n_busy = rx.header.narrow_mode or self.narrow_only or self.narrow_locked
                        allow_busy_tx = True
                        if self.unattended:
                            dial_hz = self.backend.get_dial_freq_hz()
                            if not self.backend.has_live_cat_freq() or dial_hz is None or dial_hz <= 0:
                                allow_busy_tx = False
                            elif not in_acds_wide_subband(dial_hz, rx_slot_hz, "G1"):
                                force_n_busy = True
                                if not in_acds_narrow_subband(dial_hz, rx_slot_hz, "N1"):
                                    allow_busy_tx = False
                        if allow_busy_tx:
                            self._last_interrogation_mono = now_b
                            busy_gear, _ = self._reply_and_rec_gear(rx, force_n_busy, self.control_gear)
                            busy_frame = L2Frame(
                                ftype=FrameType.CONN_BUSY,
                                src=frame.dst,
                                dst=frame.src,
                                seq=self._alloc_seq(),
                                session_id=frame.session_id,
                                flags=make_flags(eot_id=True, narrow=force_n_busy),
                                meta={
                                    "ack_seq": frame.seq,
                                    "reason": "busy",
                                    "peer": self.peer_addr.format(),
                                },
                            )
                            self._queue_control_tx(busy_frame, busy_gear, rx_slot_hz, session_bound=False)
                    return

                # Bind connected narrow session to the slot where CONNECT arrived (#6); wide always uses 1500 Hz
                is_dup_connect = (
                    self.state == "CONNECTED"
                    and self.peer_addr is not None
                    and frame.src == self.peer_addr
                    and (
                        (frame.session_id != 0 and frame.session_id == self.session_id)
                        or (frame.session_id == 0 and self._last_connect_seq == frame.seq)
                    )
                )

                # In --unattended mode, verify live CAT frequency and recalculate § 97.221(b) vs § 97.221(c)(2) on EVERY call
                # Check regulatory policy BEFORE clearing any active DISCONNECTING EOT state so a rejected call never wedges teardown.
                force_session_narrow = False
                if self.unattended:
                    dial_hz = self.backend.get_dial_freq_hz()
                    if not self.backend.has_live_cat_freq() or dial_hz is None or dial_hz <= 0:
                        self.regulatory_blocks += 1
                        self._trace(
                            "[REGULATORY] Inbound CONNECT ignored in --unattended mode: "
                            "live CAT dial frequency is unknown or stale."
                        )
                        return
                    allow_wide = (
                        not self.narrow_locked
                        and not self._base_narrow_only
                        and not rx.header.narrow_mode
                        and in_acds_wide_subband(dial_hz, rx_slot_hz, "G1")
                    )
                    if not allow_wide:
                        if not in_acds_narrow_subband(dial_hz, rx_slot_hz, "N1"):
                            self.regulatory_blocks += 1
                            self._trace(
                                f"[REGULATORY] Inbound CONNECT ignored at {dial_hz / 1e6:.4f} MHz in --unattended mode: "
                                "outside US HF RTTY/data subbands authorized under § 97.221."
                            )
                            return
                        force_session_narrow = True
                else:
                    effective_base_narrow = self.narrow_only if is_dup_connect else self._base_narrow_only
                    if (
                        self.narrow_locked
                        or frame.is_narrow
                        or (rx.header.narrow_mode and abs(rx_slot_hz - USB_CARRIER_HZ) > 50.0)
                    ) and not effective_base_narrow:
                        force_session_narrow = True

                if not is_dup_connect:
                    if self._pending_cw_id is not None and self._pending_cw_id[4]:
                        self._pending_cw_id = None
                    self._pending_control_tx = [c for c in self._pending_control_tx if not c.ends_disconnect]
                    self._restore_base_narrow_mode()
                if force_session_narrow and not self.narrow_only:
                    self._session_forced_narrow = True
                    self.narrow_only = True
                    self.acm = ACMController(initial_gear="N1", min_gear="G0", max_gear="N3", narrow_only=True)
                    self.control_gear = "N1"

                if not is_dup_connect:
                    # Issue #2: Reset all stream offsets/state cleanly at every new session start!
                    crossed_id = self.session_id if self.state == "CONNECTING" and frame.src == self.peer_addr else 0
                    self._reset_session_state()
                    self.session_id = frame.session_id if frame.session_id != 0 else self._alloc_session_id()
                    if crossed_id:
                        # We called each other at the same time: both ends settle on the lower ID
                        self.session_id = min(self.session_id, crossed_id)
                    self.last_disconnect_reason = ""
                self.backend.notify_peer_frame_decoded()
                self._last_interrogation_mono = time.monotonic()
                self._last_peer_rx_mono = self._last_interrogation_mono
                self.peer_addr = frame.src
                self.active_called_addr = frame.dst
                self.connect_originator = "remote"
                self.session_carrier_hz = rx_slot_hz
                self._last_connect_seq = frame.seq
                self.state = "CONNECTED"
                peer_comp = frame.meta.get("comp", ["zlib"])
                self.peer_supports_zstd = isinstance(peer_comp, list) and ("zstd" in peer_comp)
                p_caps = frame.meta.get("caps", [])
                self.peer_capabilities = _peer_caps_with_flags(frame)
                self.peer_wide_n1_bridge = bool(frame.flags & FLAG_WIDE_N1_BRIDGE)
                reply_gear, rec_gear = self._reply_and_rec_gear(rx, self.narrow_only, self.control_gear)
                self.acm.update_from_feedback(peer_recommended_gear=rec_gear, acked=True, rv_used=0)
                reply = L2Frame(
                    ftype=FrameType.CONN_ACK,
                    src=self._session_local_addr(),
                    dst=frame.src,
                    seq=self._alloc_seq(),
                    session_id=self.session_id,
                    flags=make_flags(eot_id=True, narrow=self.narrow_only) | FLAG_WIDE_N1_BRIDGE | FLAG_STREAM_ABORT_CAP,
                    meta={
                        "ack_seq": frame.seq,
                        "snr": int(round(float(rx.est_snr_db))),
                        "evm": int(round(float(rx.evm_db))),
                        "rec_gear": self._rec_gear_for_peer(rec_gear, self.narrow_only),
                        "comp": supported_comp_names(),
                        "caps": list(self.capabilities),
                    },
                )
                self._queue_control_tx(reply, reply_gear, self.session_carrier_hz, session_bound=True)
                self._emit_state()
            return

        if frame.ftype == FrameType.CONN_BUSY:
            if not addressed_to_us:
                return
            with self._lock:
                sess_ok = self.session_id == 0 or frame.session_id == self.session_id
                seq_ok = (
                    self._in_flight is None
                    or frame.meta.get("ack_seq") == self._in_flight.seq
                    or (self.session_id != 0 and frame.session_id == self.session_id)
                )
                if (
                    self.state == "CONNECTING"
                    and self.peer_addr is not None
                    and frame.src == self.peer_addr
                    and sess_ok
                    and seq_ok
                ):
                    reason = str(frame.meta.get("reason", "busy"))
                    busy_peer = str(frame.meta.get("peer", ""))
                    self._trace(
                        f"[L2] {frame.src.format()} rejected CONNECT ({reason}"
                        f"{f' with {busy_peer}' if busy_peer else ''}) — returning to IDLE"
                    )
                    if self.logger is not None:
                        self.logger.log_event(
                            "conn_busy",
                            dst=frame.src.format(),
                            reason=reason,
                            busy_peer=busy_peer,
                        )
                    self._reset_session_state()
                    self.last_disconnect_reason = reason
                    self.state = "IDLE"
                    self.peer_addr = None
                    self.connect_originator = ""
                    self.session_carrier_hz = USB_CARRIER_HZ
                    self._restore_base_narrow_mode()
                    self._emit_state()
            return

        if frame.ftype == FrameType.CONN_ACK:
            if not addressed_to_us:
                return
            with self._lock:
                if (
                    self.state == "CONNECTING"
                    and self.peer_addr is not None
                    and frame.src == self.peer_addr
                    and self._in_flight is not None
                    and (frame.meta.get("ack_seq") == self._in_flight.seq or (self.session_id != 0 and frame.session_id == self.session_id))
                ):
                    if frame.session_id != 0:
                        self.session_id = frame.session_id  # differs from ours if the peer was calling us too
                    self._in_flight = None
                    self.state = "CONNECTED"
                    if frame.is_narrow and not self.narrow_only:
                        # Responder requires 500 Hz narrow (e.g. --narrow-only or §97.221(c)(2) gateway): lock this session narrow
                        self._session_forced_narrow = True
                        self.narrow_only = True
                        self.acm = ACMController(initial_gear="N1", min_gear="G0", max_gear="N3", narrow_only=True)
                        self.control_gear = "N1"
                    peer_comp = frame.meta.get("comp", ["zlib"])
                    self.peer_supports_zstd = isinstance(peer_comp, list) and ("zstd" in peer_comp)
                    p_caps = frame.meta.get("caps", [])
                    self.peer_capabilities = _peer_caps_with_flags(frame)
                    self.peer_wide_n1_bridge = bool(frame.flags & FLAG_WIDE_N1_BRIDGE)
                    self.acm.update_from_feedback(
                        rx_snr_db=frame.meta.get("snr"),
                        rx_evm_db=frame.meta.get("evm"),
                        peer_recommended_gear=frame.meta.get("rec_gear"),
                        acked=True,
                        rv_used=0,
                    )
                    # Immediately jump to peer's recommended gear on connect if SNR is clean!
                    rec = frame.meta.get("rec_gear")
                    if rec:
                        self.acm.update_from_feedback(peer_recommended_gear=rec, acked=True, rv_used=0)
                    self._emit_state()
            return

        if frame.ftype == FrameType.DISCONNECT:
            if not addressed_to_us:
                return
            with self._lock:
                # Issue #3: Ignore DISCONNECT from any third station, while IDLE, or from a stale session_id
                sess_ok = self.session_id == 0 or frame.session_id == self.session_id
                if self.state == "IDLE" or self.peer_addr is None or frame.src != self.peer_addr or not sess_ok:
                    self._trace(
                        f"[L2] Ignored DISCONNECT from {frame.src.format()} (sid=0x{frame.session_id:04x}, active=0x{self.session_id:04x})"
                    )
                    return
                self._end_session_after_eot_locked(cw_delay_sec=0.15)
                self.last_disconnect_reason = "peer_disconnect"
                self._emit_state()
            return

        if frame.ftype == FrameType.STREAM_RESUME:
            if not addressed_to_us:
                return
            rx_off = max(0, int(frame.meta.get("rx_offset", 0)))
            is_abort = bool(frame.meta.get("abort", False))
            peer_side = str(frame.meta.get("side", "")).strip().lower()
            raw_epoch = frame.meta.get("epoch")
            peer_epoch = (int(raw_epoch) & 1) if isinstance(raw_epoch, int) and not isinstance(raw_epoch, bool) else None
            abort_local_side: str | None = None
            with self._lock:
                sess_ok = self.session_id == 0 or frame.session_id == self.session_id
                if self.state != "CONNECTED" or self.peer_addr is None or frame.src != self.peer_addr or not sess_ok:
                    return
                st = self._get_or_create_stream_locked(frame.stream_id)
                pending_tx_abort = self._pending_tx_abort_locked(frame.stream_id) if is_abort else None
                if is_abort and (frame.stream_id, frame.seq) in self._peer_abort_seqs:
                    # Re-send of an abort already applied (our SACK lost): SACK again, never re-apply.
                    abort_local_side = _DUPLICATE_ABORT
                elif (
                    is_abort
                    and peer_side == "tx"
                    and peer_epoch is not None
                    and not st.rx_closed
                    and st.rx_epoch == peer_epoch
                    and (st.rx_offset > 0 or bool(st.rx_ooo))
                ):
                    # Already receiving the peer's next transfer on `next`: ignore completely so
                    # `on_stream_abort` does not wipe the active next file in `AutoFileReceiver`.
                    self._remember_peer_abort_locked(frame.stream_id, frame.seq)
                    abort_local_side = _DUPLICATE_ABORT
                elif (
                    is_abort
                    and peer_side == "tx"
                    and peer_epoch is not None
                    and (
                        (st.rx_closed and st.rx_epoch == peer_epoch ^ 1)
                        or (not st.rx_closed and st.rx_epoch == peer_epoch)
                    )
                ):
                    # Nothing to reset: closed on next ^ 1 (completed or already aborted; re-marking a
                    # completed file as aborted would answer its retransmits with aborts), or
                    # open on `next` with no bytes received yet.
                    self._remember_peer_abort_locked(frame.stream_id, frame.seq)
                    abort_local_side = "rx"
                elif is_abort and peer_side != "tx" and pending_tx_abort is not None:
                    # Peer has not seen our newer TX abort: re-send it instead of wiping new data.
                    if not any(p.frame.seq == pending_tx_abort.seq for p in self._pending_control_tx):
                        self._queue_control_tx(
                            pending_tx_abort.frame, self.control_gear, self.session_carrier_hz, session_bound=True
                        )
                    self._remember_peer_abort_locked(frame.stream_id, frame.seq)
                    abort_local_side = _DUPLICATE_ABORT
                elif is_abort and peer_side == "tx":
                    self._remember_peer_abort_locked(frame.stream_id, frame.seq)
                    st.rx_offset = 0
                    st.rx_fin_offset = None
                    st.rx_ooo.clear()
                    st.rx_closed = True
                    st.rx_aborted = True
                    # Accept only the peer's next epoch (drops late data of the aborted file).
                    if peer_epoch is not None:
                        st.rx_epoch = peer_epoch ^ 1
                    abort_local_side = "rx"
                else:
                    st.tx_offset = rx_off
                    st.tx_acked_offset = rx_off
                    st.tx_buf.clear()
                    if is_abort:
                        # Peer aborted its incoming transfer: restart on the epoch it now accepts.
                        self._remember_peer_abort_locked(frame.stream_id, frame.seq)
                        st.tx_closed = False
                        st.tx_epoch = peer_epoch if peer_epoch is not None else ((st.tx_epoch & 1) ^ 1)
                        self._purge_stream_tx_locked(frame.stream_id)
                        abort_local_side = "tx"
                    else:
                        self._retry_subframes = [sf for sf in self._retry_subframes if sf.stream_id != frame.stream_id]
                reply_slot = self.session_carrier_hz
                sess_id = self.session_id
            if abort_local_side == _DUPLICATE_ABORT:
                self._trace(f"[L2] Ignored duplicate stream #{frame.stream_id} abort from {frame.src.format()} (already applied)")
            elif abort_local_side is not None:
                dir_lbl = "outgoing" if abort_local_side == "tx" else "incoming"
                self._trace(f"[L2] Peer {frame.src.format()} aborted {dir_lbl} stream #{frame.stream_id}")
                if self.on_stream_abort is not None:
                    self.on_stream_abort(frame.stream_id, abort_local_side, "peer")
                self._emit_status()
            elif self.on_stream_resume_req is not None:
                self.on_stream_resume_req(frame.stream_id, rx_off)
            self._send_sack(
                frame.src,
                ack_seq=frame.seq,
                ok=True,
                next_rv=0,
                rx_res=rx,
                carrier_hz=reply_slot,
                session_id=sess_id,
            )
            return

        if frame.ftype == FrameType.SACK:
            if not addressed_to_us:
                return
            ack_seq = int(frame.meta.get("ack_seq", -1))
            ok = bool(frame.meta.get("ok", False))
            next_rv = int(frame.meta.get("next_rv", 0))
            ack_bitmap = int(frame.meta.get("ack_bitmap", 0))
            sub_count = int(frame.meta.get("sub_count", 0))
            peer_snr = frame.meta.get("snr")
            peer_evm = frame.meta.get("evm")
            rec_gear = frame.meta.get("rec_gear")
            if isinstance(rec_gear, str) and rec_gear and rec_gear.upper() not in _VALID_GEAR_IDS:
                self._trace(f"[L2] Ignoring unparseable SACK rec_gear={rec_gear!r} from {frame.src.format()}")
                rec_gear = None
            dgram_ack_evt: dict[str, Any] | None = None
            tx_check_gear: str | None = None
            with self._lock:
                inf = self._in_flight
                sess_ok = self.session_id == 0 or frame.session_id == self.session_id
                if sess_ok and self.peer_addr is not None and frame.src == self.peer_addr:
                    self._unacked_aborts = [u for u in self._unacked_aborts if u.seq != ack_seq]
                if (
                    inf is not None
                    and inf.seq == ack_seq
                    and self.peer_addr is not None
                    and frame.src == self.peer_addr
                    and sess_ok
                ):
                    inf_narrow = inf.gear_id in ("G0", "N1", "N2", "N3")
                    if (not self.narrow_only) and inf_narrow:
                        acm_snr = (float(peer_snr) - NARROW_SNR_OFFSET_DB) if peer_snr is not None else None
                        acm_evm = (float(peer_evm) + NARROW_SNR_OFFSET_DB) if peer_evm is not None else None
                    else:
                        acm_snr = peer_snr
                        acm_evm = peer_evm
                    if acm_snr is not None:
                        self._outbound_report_mono = time.monotonic()
                    if ok:
                        # If a single lost burst/SACK forced a self-decodable RV3 retry (with zero NACKs),
                        # treat as RV1-equivalent hold rather than falsely stepping down ACM at high SNR (#1).
                        rv_used = 1 if (inf.attempts > 1 and not inf.had_harq_nack and inf.rv == 3) else inf.rv
                        if inf.subframes:
                            for sf in inf.subframes:
                                st = self._streams.get(sf.stream_id)
                                if st is not None:
                                    st.tx_acked_offset = max(st.tx_acked_offset, sf.stream_offset + len(sf.raw_data))
                        elif inf.frame.ftype == FrameType.DATA:
                            st = self._streams.get(inf.frame.stream_id)
                            if st is not None:
                                st.tx_acked_offset = max(st.tx_acked_offset, inf.frame.stream_offset + inf.raw_payload_len)
                        self._in_flight = None
                        tx_check_gear = inf.gear_id
                        self.acm.update_from_feedback(
                            rx_snr_db=acm_snr,
                            rx_evm_db=acm_evm,
                            peer_recommended_gear=rec_gear,
                            acked=True,
                            rv_used=rv_used,
                        )
                    elif (
                        inf.frame.ftype == FrameType.DATA_BURST
                        and sub_count == len(inf.subframes)
                        and ack_bitmap != 0
                    ):
                        # Selective SACK bitmap (#11): retain only un-ACKed subframes for immediate retry!
                        missing: list[SubframeState] = []
                        acked_n = 0
                        for idx_sf, sf in enumerate(inf.subframes):
                            if ack_bitmap & (1 << idx_sf):
                                acked_n += 1
                                st = self._streams.get(sf.stream_id)
                                if st is not None:
                                    st.tx_acked_offset = max(st.tx_acked_offset, sf.stream_offset + len(sf.raw_data))
                            else:
                                missing.append(sf)
                        if missing:
                            self._retry_subframes[0:0] = missing
                        self._in_flight = None
                        tx_check_gear = inf.gear_id
                        self._trace(
                            f"[L2] Partial SACK seq={ack_seq}: {acked_n}/{sub_count} subframes ACKed, "
                            f"retrying {len(missing)} selectively"
                        )
                        self.acm.update_from_feedback(
                            rx_snr_db=acm_snr,
                            rx_evm_db=acm_evm,
                            peer_recommended_gear=rec_gear,
                            acked=True,
                            rv_used=1,
                        )
                    else:
                        # Type-II IR-HARQ repair requested! Honor exact requested RV0..RV3 (#1: do NOT clamp next_rv=0 to 1!)
                        inf.rv = max(0, min(3, next_rv))
                        inf.peer_has_rv0 = inf.rv >= 1
                        inf.had_harq_nack = True
                        inf.nack_ready = True
                        if acm_snr is not None:
                            self.acm.update_from_feedback(rx_snr_db=acm_snr, rx_evm_db=acm_evm, acked=True, rv_used=1)
                elif ack_seq in self._recent_ack_req_dgrams:
                    # Stateless 1-shot DGRAM ACK (e.g. from an APRS iGate or QSO peer)!
                    _, dgram_gear = self._recent_ack_req_dgrams.pop(ack_seq)
                    if ok:
                        tx_check_gear = dgram_gear
                    dgram_ack_evt = {
                        "src": frame.src.format(),
                        "ack_seq": ack_seq,
                        "ok": ok,
                        "snr_db": peer_snr,
                        "evm_db": peer_evm,
                        "rec_gear": rec_gear,
                    }
                elif (
                    self.state == "CONNECTED"
                    and self.peer_addr is not None
                    and frame.src == self.peer_addr
                    and sess_ok
                    and (peer_snr is not None or rec_gear is not None)
                ):
                    # Peer sent link-quality feedback for a control frame (e.g. NACK on one of our SACKs
                    # over an asymmetric HF path, #39): apply ACM downshift so subsequent SACKs step down!
                    # The report is on our last SACK burst: put a narrow (G0/N1) SACK on the wide ACM scale.
                    sack_gear = (
                        str(self._last_sent_sack.get("gear_id", ""))
                        if self._last_sent_sack is not None and self._last_sent_sack.get("sack_seq") == ack_seq
                        else None
                    )
                    fb_snr, fb_evm = peer_snr, peer_evm
                    if (not self.narrow_only) and sack_gear in ("G0", "N1", "N2", "N3"):
                        fb_snr = (float(peer_snr) - NARROW_SNR_OFFSET_DB) if peer_snr is not None else None
                        fb_evm = (float(peer_evm) + NARROW_SNR_OFFSET_DB) if peer_evm is not None else None
                    if sack_gear is not None and fb_snr is not None:
                        self._outbound_report_mono = time.monotonic()
                    self.acm.update_from_feedback(
                        rx_snr_db=fb_snr,
                        rx_evm_db=fb_evm,
                        peer_recommended_gear=rec_gear,
                        acked=bool(ok),
                        rv_used=0 if ok else 3,
                    )
                    if (
                        not ok
                        and self._last_sent_sack is not None
                        and self._last_sent_sack["sack_seq"] == ack_seq
                        and not self._last_sent_sack["retried"]
                    ):
                        self._last_sent_sack["retried"] = True
                        orig = self._last_sent_sack["frame"]
                        fallback_gear = "G0" if rec_gear == "G0" else self.control_gear
                        retry_sack = L2Frame(
                            ftype=orig.ftype,
                            src=orig.src,
                            dst=orig.dst,
                            seq=self._alloc_seq(),
                            session_id=orig.session_id,
                            flags=orig.flags,
                            meta=dict(orig.meta),
                        )
                        self._queue_control_tx(
                            retry_sack,
                            fallback_gear,
                            float(self._last_sent_sack["carrier_hz"]),
                            session_bound=bool(self._last_sent_sack["sess_bound"]),
                        )
            if tx_check_gear is not None:
                if peer_snr is not None or peer_evm is not None:
                    with self._lock:
                        self.peer_report_seq += 1
                        self.last_peer_rx_snr_db = peer_snr
                        self.last_peer_rx_evm_db = peer_evm
                        self.last_peer_tx_gear = str(tx_check_gear)
                self._record_tx_quality(peer_evm, tx_check_gear, frame.src.format())
            if dgram_ack_evt is not None and self.on_dgram_ack is not None:
                self.on_dgram_ack(dgram_ack_evt)
            if self.on_status_update is not None:
                self.on_status_update(self.get_status())
            return

        if frame.ftype == FrameType.DATA:
            if not addressed_to_us:
                return
            with self._lock:
                # Issue #3: Ignore DATA from any station other than the active session peer or wrong session_id
                sess_ok = self.session_id == 0 or frame.session_id == self.session_id
                if self.state != "CONNECTED" or self.peer_addr is None or frame.src != self.peer_addr or not sess_ok:
                    self._maybe_reply_stale_disconnect_locked(frame, rx, pkt)
                    return
                reply_slot = self.session_carrier_hz
                sess_id = self.session_id
                is_dup = self._last_data_ack_seq == frame.seq
                if (
                    is_dup
                    and self._last_sent_sack is not None
                    and self._last_sent_sack["gear_id"] == "G2"
                    and self.acm.snr_ewma_db is None
                ):
                    if self.control_gear in self.acm.index_map:
                        self.acm.current_idx = max(
                            self.acm.min_idx,
                            min(self.acm.max_idx, self.acm.index_map[self.control_gear]),
                        )
                # Re-emit STREAM_RESUME(abort) instead of SACKing ok=true if peer is still sending
                # on an aborted RX epoch (initial abort frame lost or collided).
                ab_st = self._streams.get(frame.stream_id)
                if (
                    ab_st is not None
                    and ab_st.rx_closed
                    and ab_st.rx_aborted
                    and (int(frame.tx_epoch) & 1) == (int(ab_st.rx_epoch) & 1)
                ):
                    self._sack_yield_until = 0.0
                    self._queue_rx_abort_reply_locked(frame.stream_id, (int(ab_st.rx_epoch) & 1) ^ 1)
                    return
                self._last_data_ack_seq = frame.seq
            # Always ACK valid DATA frames (even duplicates if our previous SACK was lost!)
            self._send_sack(
                frame.src,
                ack_seq=frame.seq,
                ok=True,
                next_rv=0,
                rx_res=rx,
                carrier_hz=reply_slot,
                session_id=sess_id,
                force_robust=is_dup,
                expect_peer_followup=(not frame.is_urgent) and (not frame.is_fin),
            )
            with self._lock:
                delivered = self._deliver_stream_subframe_locked(
                    seq=frame.seq,
                    sub_idx=-1,
                    stream_id=frame.stream_id,
                    stream_offset=frame.stream_offset,
                    payload=frame.payload,
                    comp_alg=frame.comp_alg,
                    is_fin=frame.is_fin,
                    is_urgent=frame.is_urgent,
                    tx_epoch=frame.tx_epoch,
                )
            self._flush_deferred_traces()
            for sid, off, chunk, fin in delivered:
                if self.on_stream_data is not None:
                    self.on_stream_data(sid, off, chunk, fin)
            if self.on_status_update is not None:
                self.on_status_update(self.get_status())
            return

        if frame.ftype == FrameType.DATA_BURST:
            if not addressed_to_us:
                return
            with self._lock:
                sess_ok = self.session_id == 0 or frame.session_id == self.session_id
                if self.state != "CONNECTED" or self.peer_addr is None or frame.src != self.peer_addr or not sess_ok:
                    self._maybe_reply_stale_disconnect_locked(frame, rx, pkt)
                    return
                reply_slot = self.session_carrier_hz
                sess_id = self.session_id
                is_dup = self._last_data_ack_seq == frame.seq
                if (
                    is_dup
                    and self._last_sent_sack is not None
                    and self._last_sent_sack["gear_id"] == "G2"
                    and self.acm.snr_ewma_db is None
                ):
                    if self.control_gear in self.acm.index_map:
                        self.acm.current_idx = max(
                            self.acm.min_idx,
                            min(self.acm.max_idx, self.acm.index_map[self.control_gear]),
                        )
                aborted_streams: list[tuple[int, int]] = []
                non_aborted_count = 0
                for sf in frame.subframes:
                    ab_st = self._streams.get(sf.stream_id)
                    if (
                        ab_st is not None
                        and ab_st.rx_closed
                        and ab_st.rx_aborted
                        and (int(sf.tx_epoch) & 1) == (int(ab_st.rx_epoch) & 1)
                    ):
                        if not any(sid == sf.stream_id for sid, _ in aborted_streams):
                            aborted_streams.append((sf.stream_id, (int(ab_st.rx_epoch) & 1) ^ 1))
                    else:
                        non_aborted_count += 1
                if aborted_streams and non_aborted_count == 0:
                    self._sack_yield_until = 0.0
                    for sid, next_ep in aborted_streams:
                        self._queue_rx_abort_reply_locked(sid, next_ep)
                    return
                has_aborted_sub = bool(aborted_streams)
                for sid, next_ep in aborted_streams:
                    self._queue_rx_abort_reply_locked(sid, next_ep)
                self._last_data_ack_seq = frame.seq
            n_subs = len(frame.subframes)
            full_bm = (1 << n_subs) - 1 if n_subs > 0 else 0
            any_fin = any(sf.is_fin for sf in frame.subframes)
            self._send_sack(
                frame.src,
                ack_seq=frame.seq,
                ok=True,
                next_rv=0,
                rx_res=rx,
                carrier_hz=reply_slot,
                session_id=sess_id,
                ack_bitmap=full_bm,
                sub_count=n_subs,
                force_robust=is_dup,
                expect_peer_followup=(not any_fin) and (not has_aborted_sub),
            )
            if any_fin or has_aborted_sub:
                with self._lock:
                    self._sack_yield_until = 0.0
            delivered_b: list[tuple[int, int, bytes, bool]] = []
            with self._lock:
                for sub_i, sf in enumerate(frame.subframes):
                    delivered_b.extend(
                        self._deliver_stream_subframe_locked(
                            seq=frame.seq,
                            sub_idx=sub_i,
                            stream_id=sf.stream_id,
                            stream_offset=sf.stream_offset,
                            payload=sf.payload,
                            comp_alg=sf.comp_alg,
                            is_fin=sf.is_fin,
                            is_urgent=sf.is_urgent,
                            tx_epoch=sf.tx_epoch,
                        )
                    )
            self._flush_deferred_traces()
            for sid, off, chunk, fin in delivered_b:
                if self.on_stream_data is not None:
                    self.on_stream_data(sid, off, chunk, fin)
            if self.on_status_update is not None:
                self.on_status_update(self.get_status())
            return
