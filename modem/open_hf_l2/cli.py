"""Zero-friction CLI entrypoints for `open-hf-2800` (`ohf-daemon`, `ohf-chat`, `ohf-file`).

Lives inside the `open_hf_l2` package so both non-editable `pip install git+https://...`
wheels (Windows/macOS/Linux) AND direct `python3 modem/ohf_*.py` invocations work identically.
"""

from __future__ import annotations

import argparse
import base64
import codecs
import math
import json
import os
from pathlib import Path
import signal
import sys
import threading
import time
from typing import Any

from open_hf_bench.framing import BeaconCaps, GEAR_ID_TO_IDX

from .api_server import L2ApiClient, L2ApiServer
from .audio_devices import stable_audio_ids as stable_audio_ids
from .file_transfer import (
    AutoFileReceiver,
    FILE_STREAM_ID,
    FileTooLargeError,
    pack_file_stream_payload,
    unpack_file_stream_payload,
)
from .frames import StreamID
from .link_engine import OpenHFLinkEngine
from .phy_bridge import HARQPhyModem
from .qso_cli import cli_qso
from .regulatory import PROFILE_ID, evaluate_tx_policy, profile_arg_warnings, profile_revision
from .rig_io import parse_freq_input_hz
from .telemetry import FieldTrialLogger
from .version import __version__ as OHF_VERSION
from .telemetry_stream import (
    FLAG_BUSY,
    FLAG_NARROW_ONLY,
    FLAG_PTT,
    FLAG_RX_SYNC,
    OhftTelemetryServer,
    TAG_BEACON,
    TAG_CRC_OK,
    TAG_NARROW,
    TAG_TO_US,
)
from .rig_io import (
    BasePttDriver,
    BaseRigBackend,
    CivPtt,
    DEFAULT_NARROW_SLOTS_HZ,
    FlrigPtt,
    KenwoodCatPtt,
    PipeWireCivBackend,
    RigctldPtt,
    SerialPtt,
    SoundDeviceBackend,
    UdpAudioBackend,
    VoxPtt,
    list_sounddevice_devices,
)
from .kiss_tnc import KissTncServer
from .winlink_shim import WinlinkTncShim


CHAT_STREAM_ID = int(StreamID.CHAT)

__all__ = [
    "cli_daemon",
    "cli_chat",
    "cli_file",
    "cli_qso",
    "pack_file_stream_payload",
    "unpack_file_stream_payload",
]


# ---------------------------------------------------------------------------
# 1. `ohf-daemon` — Live Layer 2 Modem Daemon
# ---------------------------------------------------------------------------


def parse_narrow_slots_arg(raw: str) -> tuple[tuple[float, ...], list[str]]:
    """Parse ``--narrow-slots`` with the slot detector's rules (Rust ``parse_narrow_slots_arg``).

    Returns the slots kept (250..2800 Hz, duplicates within 1 Hz dropped, at most 8) and the entries dropped,
    so start-up can warn instead of losing a slot silently (or crashing on a non-numeric entry)."""
    ns = raw.strip().lower()
    if not ns:
        return (), []
    if ns in ("default", "auto", "4"):
        return tuple(float(f) for f in DEFAULT_NARROW_SLOTS_HZ), []
    kept: list[float] = []
    dropped: list[str] = []
    for tok in (t.strip() for t in ns.split(",")):
        if not tok:
            continue
        try:
            f = float(tok)
        except ValueError:
            f = math.nan
        if math.isfinite(f) and 250.0 <= f <= 2800.0 and not any(abs(x - f) < 1.0 for x in kept) and len(kept) < 8:
            kept.append(f)
        else:
            dropped.append(tok)
    return tuple(kept), dropped


def _parse_host_port(spec: str) -> tuple[str, int]:
    host, port_s = spec.rsplit(":", 1)
    return host, int(port_s)


def _parse_audio_dev(val: str | None) -> int | str | None:
    if val is None or val == "":
        return None
    try:
        return int(val)
    except ValueError:
        return val



def _build_ptt(args: argparse.Namespace) -> BasePttDriver:
    if args.ptt == "civ":
        return CivPtt(args.civ_port, baud=args.civ_baud, rig_addr=int(args.civ_addr, 0))
    if args.ptt == "kenwood":
        return KenwoodCatPtt(
            args.kenwood_port,
            baud=args.kenwood_baud,
            ptt_mode=args.kenwood_ptt_mode,
            ptt_port=args.kenwood_ptt_port,
        )
    if args.ptt == "rigctld":
        return RigctldPtt(args.rigctld_host, args.rigctld_port)
    if args.ptt == "flrig":
        return FlrigPtt(args.flrig_host, args.flrig_port)
    if args.ptt in ("rts", "dtr"):
        return SerialPtt(args.serial_port, line=args.ptt)
    return VoxPtt()


def roundtable_arg_warnings(
    talkgroups: list[str],
    relay: bool,
    auto_bands: list[str] | None = None,
    no_qsy_auto_same_band: bool = False,
) -> list[str]:
    """Warnings for Rust-only CLI flags accepted for ohf-modemd supervisor parity.

    Deliberate Rust-only difference (recorded in GEMINI.md): `#TALKGROUP` roundtable, 1-hop relay
    (StreamID.RELAY), multicast bulletins (StreamID.BULLETIN), and coordinated CAT QSY
    (FrameType.QSY_REQ/QSY_ACK) exist only in ohf-modemd. The GUI supervisor passes `--talkgroup`,
    `--auto-bands`, and `--no-qsy-auto-same-band`, so those flags must not crash this daemon.
    """
    out: list[str] = []
    groups = [g.strip() for g in talkgroups or [] if g and g.strip()]
    if groups:
        out.append(
            f"--talkgroup {', '.join(groups)} ignored: #TALKGROUP roundtable is not supported by the "
            "Python reference modem (use ohf-modemd)."
        )
    if relay:
        out.append("--relay ignored: 1-hop skip-zone relay is not supported by the Python reference modem.")
    bands = [b.strip() for b in (auto_bands or []) if b and b.strip()]
    if bands or no_qsy_auto_same_band:
        out.append(
            "--auto-bands / --no-qsy-auto-same-band ignored: coordinated CAT QSY (QSY_REQ/QSY_ACK) "
            "is not supported by the Python reference modem (use ohf-modemd)."
        )
    return out


def build_daemon_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="open-hf-2800 Phase 3 Live Layer 2 Modem Daemon")
    p.add_argument("--list-audio", action="store_true", help="List available cross-platform PortAudio devices and exit")
    p.add_argument("--list-devices-json", action="store_true", help="Emit JSON audio inputs/outputs and serial ports and exit")
    p.add_argument("--list-audio-json", action="store_true", help="Emit JSON audio inputs/outputs only (without importing pyserial) and exit")
    p.add_argument("--list-serial-json", action="store_true", help="Emit JSON serial COM ports only (without loading PortAudio) and exit")
    p.add_argument("--callsign", default="", help="Station callsign (e.g. NT7S or NT7S-1) for § 97.119 ID")
    p.add_argument(
        "--backend",
        choices=["sounddevice", "pipewire", "udp"],
        default="sounddevice",
        help="Audio/RF backend (default: sounddevice cross-platform)",
    )
    p.add_argument("--audio-in", default="", help="Input audio device index or substring (e.g. 'USB Audio')")
    p.add_argument("--audio-out", default="", help="Output audio device index or substring (e.g. 'USB Audio')")
    p.add_argument(
        "--tx-gain",
        type=float,
        default=0.5,
        help="Digital TX audio scaling (0.1..1.0, default 0.5; keep OS mixer near 100%% and set power via rig RF POWER / USB MOD)",
    )
    p.add_argument("--ptt-lead-ms", type=float, default=120.0, help="PTT key-up lead time before audio (ms)")
    p.add_argument("--ptt-tail-ms", type=float, default=120.0, help="PTT release tail time after audio (ms)")
    p.add_argument("--tx-timeout", type=float, default=25.0, help="Independent hardware-style PTT watchdog TOT in seconds (default 25.0)")
    p.add_argument("--max-link-timeouts", type=int, default=3, help="Dead-peer retry cycles before auto-disconnecting to IDLE (default 3)")
    p.add_argument("--sink", default="", help="PipeWire TX sink name (for --backend pipewire)")
    p.add_argument("--source", default="", help="PipeWire RX source name (for --backend pipewire)")
    p.add_argument("--udp-bind", default="127.0.0.1:9100", help="UDP bind host:port")
    p.add_argument("--udp-peer", default="127.0.0.1:9101", help="UDP peer host:port")
    p.add_argument(
        "--ptt",
        choices=["vox", "rigctld", "flrig", "civ", "kenwood", "rts", "dtr"],
        default="vox",
        help="PTT driver: vox, rigctld (Hamlib), flrig (XML-RPC), civ (Icom), kenwood (Kenwood/Flex/Elecraft CAT), rts/dtr (serial pin)",
    )
    p.add_argument("--rigctld-host", default="127.0.0.1", help="Hamlib rigctld host")
    p.add_argument("--rigctld-port", type=int, default=4532, help="Hamlib rigctld port")
    p.add_argument(
        "--rigctld-managed",
        action="store_true",
        help="Start and supervise rigctld ourselves on 127.0.0.1:--rigctld-port (needs --rigctld-model)",
    )
    p.add_argument("--rigctld-exe", default="", help="rigctld executable (default: bundled hamlib\\rigctld, then PATH)")
    p.add_argument("--rigctld-model", type=int, default=0, help="Hamlib model for managed rigctld (e.g. 2036 = FlexRadio SmartSDR)")
    p.add_argument("--rigctld-rig-path", default="", help="Rig path for managed rigctld: COM port, /dev/tty*, or host:port")
    p.add_argument("--rigctld-serial-speed", type=int, default=0, help="Serial baud for managed rigctld (0 = Hamlib default)")
    p.add_argument("--flrig-host", default="127.0.0.1", help="FLRIG XML-RPC host")
    p.add_argument("--flrig-port", type=int, default=12345, help="FLRIG XML-RPC port")
    p.add_argument("--serial-port", default="/dev/ttyUSB0", help="Serial port for --ptt rts|dtr (e.g. COM4 or /dev/ttyUSB0)")
    p.add_argument("--civ-port", default="/dev/ttyUSB0", help="Icom CI-V serial port (e.g. COM3 or /dev/ttyUSB0)")
    p.add_argument("--civ-baud", type=int, default=19200, help="Icom CI-V baud rate")
    p.add_argument("--civ-addr", default="0x94", help="Icom CI-V rig address in hex (0x94=IC-7300, 0xA4=IC-705)")
    p.add_argument("--kenwood-port", default="COM3" if sys.platform == "win32" else "/dev/ttyUSB0", help="Kenwood/Flex/Elecraft CAT serial port")
    p.add_argument("--kenwood-baud", type=int, default=38400, help="Kenwood/Flex/Elecraft CAT baud rate")
    p.add_argument(
        "--kenwood-ptt-mode",
        choices=["cat", "rts", "dtr"],
        default="cat",
        help="PTT method for --ptt kenwood: cat (TX;/RX;), rts, or dtr",
    )
    p.add_argument(
        "--kenwood-ptt-port",
        default="",
        help="Optional separate serial port for RTS/DTR PTT when using --ptt kenwood (e.g. Flex SmartSDR split COM ports)",
    )
    p.add_argument(
        "--calibrate-tx",
        action="store_true",
        help="Transmit one ~2.0 s G4 calibration burst (with § 97.119 ID) to adjust TX drive to 0-1 bar ALC, then exit",
    )
    p.add_argument(
        "--rx-dir",
        default="./ohf_inbox",
        help="Always-on auto-receive inbox folder for incoming Stream #2 files (pass '' to disable)",
    )
    p.add_argument(
        "--log-dir",
        default="",
        help="Directory for structured UTC JSONL field-trial logs (e.g. ./ohf_logs)",
    )
    p.add_argument(
        "--save-failed-wavs",
        action="store_true",
        help="Save failed 48 kHz burst WAVs (Hdr=FAIL / CRC_FAIL) into <log-dir>/failed_bursts/ for RF forensics",
    )
    p.add_argument(
        "--max-failed-wavs",
        type=int,
        default=100,
        help="Maximum failed-burst WAVs saved per session when --save-failed-wavs is enabled (default 100; 0 = unlimited)",
    )
    p.add_argument("--initial-gear", default="G2", help="Initial ACM gear (G0..G7 or N1..N3 with --narrow-only)")
    p.add_argument("--min-gear", default="G0", help="Minimum ACM gear")
    p.add_argument("--max-gear", default="G7", help="Maximum ACM gear")
    p.add_argument(
        "--narrow-only",
        action="store_true",
        help="Hard-lock ACM to 500 Hz Narrowband ladder (G0, N1..N3; <=500 Hz OBW; clients cannot widen)",
    )
    p.add_argument(
        "--profile",
        default=PROFILE_ID,
        help="Bandplan profile ID (accepted for ohf-modemd CLI parity; the Python reference enforces us-fcc only)",
    )
    p.add_argument(
        "--enforce-bandplan",
        action="store_true",
        help="Accepted for ohf-modemd CLI parity; voluntary bandplan enforcement is Rust-only",
    )
    p.add_argument(
        "--talkgroup",
        dest="talkgroups",
        action="append",
        default=[],
        help="#TALKGROUP to join (accepted for ohf-modemd CLI parity; roundtable/relay/bulletins are Rust-only)",
    )
    p.add_argument(
        "--relay",
        action="store_true",
        help="Attended 1-hop skip-zone relay (accepted for ohf-modemd CLI parity; Rust-only, refused with --unattended)",
    )
    p.add_argument(
        "--auto-bands",
        dest="auto_bands",
        action="append",
        default=[],
        help="Coordinated QSY antenna band whitelist (accepted for ohf-modemd CLI parity; Rust-only)",
    )
    p.add_argument(
        "--no-qsy-auto-same-band",
        action="store_true",
        help="Require operator approval for same-band coordinated QSY (accepted for ohf-modemd CLI parity; Rust-only)",
    )
    p.add_argument(
        "--unattended",
        action="store_true",
        help="Enforce FCC § 97.221 ACDS & § 97.203(d) beacon limits using live CAT frequency (refuses TX if CAT freq unknown)",
    )
    p.add_argument(
        "--ignore-busy",
        action="store_true",
        help="Operator override: transmit even if the busy detector reports activity, e.g. in heavy local noise. "
        "Listen first! Not allowed with --unattended",
    )
    p.add_argument(
        "--busy-sensitivity",
        choices=["normal", "low"],
        default="normal",
        help="BUSY detector sensitivity. normal = defaults; low = thresholds +3 dB and 7-of-9 hop persistence",
    )
    p.add_argument(
        "--cw-id",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Send raised-cosine audio CW ID (<=20 WPM) after QSO disconnect and on 10-min periodic § 97.119 expiry (default: enabled)",
    )
    p.add_argument(
        "--cw-id-wpm",
        type=float,
        default=18.0,
        help="Audio CW ID speed in WPM (clamped to 5..20 WPM per 47 CFR § 97.119(b)(1); default: 18)",
    )
    p.add_argument(
        "--cw-id-tone-hz",
        type=float,
        default=750.0,
        help="Audio CW ID tone frequency in Hz (default: 750)",
    )
    p.add_argument(
        "--busy-threshold-offset-db",
        type=float,
        default=0.0,
        help="Advanced: extra dB added to the BUSY wideband/tonal/peak thresholds on top of --busy-sensitivity",
    )
    p.add_argument(
        "--tx-expire-sec",
        "--busy-hold-timeout",
        dest="tx_expire_sec",
        type=float,
        default=0.0,
        help="Auto-expire a transmission held by BUSY or TX Hold after this many seconds (default 0 = never expire)",
    )
    p.add_argument(
        "--narrow-slots",
        default="",
        help="Enable simultaneous multi-slot 500 Hz RX: 'default' (600,1150,1700,2250 Hz) or comma-separated Hz list",
    )
    p.add_argument(
        "--monitor",
        action="store_true",
        help="Enable promiscuous DGRAM forwarding (needed for POTA/SOTA/contest S&P monitoring)",
    )
    p.add_argument(
        "--auto-ack-anycast",
        action="store_true",
        help="Send stateless 1-shot SACK for FLAG_ACK_REQ anycast DGRAMs (e.g. APRS/IGATE gateway mode)",
    )
    p.add_argument("--freq-hz", type=float, default=0.0, help="Manual dial frequency in Hz fallback for SPOT_RX / ADIF")
    p.add_argument("--grid", default="", help="Station 4- or 6-char Maidenhead grid (e.g. CN85kc) for micro-beacons")
    p.add_argument("--pwr-dbm", type=int, default=37, help="Station TX power in dBm for micro-beacons (37=5W, 50=100W)")
    p.add_argument(
        "--beacon-interval",
        type=float,
        default=0.0,
        help="Periodic LBT-gated Header-Only Micro-Beacon interval in seconds (0=off; see FCC § 97.203)",
    )
    p.add_argument(
        "--beacon-caps",
        default="",
        help="Comma-separated BeaconCaps flags (QRP,POTA,SOTA,IGATE,BBS,WINLINK,WIDE,SPOTTER)",
    )
    p.add_argument("--ack-timeout", type=float, default=6.0, help="ARQ/HARQ ACK timeout after TX completes (seconds)")
    p.add_argument("--host", default="127.0.0.1", help="Local bind host for L2 API and Winlink TNC")
    p.add_argument("--api-port", type=int, default=7350, help="Layer 2 Link API TCP port")
    p.add_argument("--telemetry-port", type=int, default=7351, help="OHFT binary waterfall/constellation TCP port (0=ephemeral, -1 to disable)")
    p.add_argument("--waterfall-fps", type=int, default=30, help="Initial OHFT waterfall FFT refresh rate (15..240 Hz, default 30)")
    p.add_argument("--supervised", action="store_true", help="Emit OHF_READY handshake on stdout and exit cleanly when stdin closes")
    p.add_argument("--tnc-ctrl-port", type=int, default=8300, help="Pat/Winlink TNC control TCP port (0 to disable)")
    p.add_argument("--tnc-data-port", type=int, default=8301, help="Pat/Winlink TNC data TCP port")
    p.add_argument(
        "--tnc-vara-version",
        default="",
        help="Optional advertised VARA HF version string for the TNC VERSION command (default: 4.9.3)",
    )
    p.add_argument("--kiss-port", type=int, default=0, help="Optional KISS-over-TCP port for APRS/AX.25/BPQ32 (e.g. 8100; 0 to disable)")
    # PSKReporter spotting is implemented in ohf-modemd only. The flags are accepted here so a
    # supervisor that launches the Python reference daemon with them does not crash at startup.
    p.add_argument("--pskreporter", dest="pskreporter", action="store_true", default=False,
                   help="(ohf-modemd only) Opt-in PSKReporter spotting; ignored with a warning here")
    p.add_argument("--no-pskreporter", dest="pskreporter", action="store_false")
    p.add_argument("--pskreporter-host", default="report.pskreporter.info", help=argparse.SUPPRESS)
    p.add_argument("--pskreporter-port", type=int, default=4739, help=argparse.SUPPRESS)
    p.add_argument("--pskreporter-mode", default="", help=argparse.SUPPRESS)
    p.add_argument("--pskreporter-antenna", default="", help=argparse.SUPPRESS)
    p.add_argument("--pskreporter-rig", default="", help=argparse.SUPPRESS)
    p.add_argument("--pskreporter-include-hdr-only", action="store_true", help=argparse.SUPPRESS)
    # Deep-SNR OHFD30/60/120 is implemented in ohf-modemd only. ohf-gui always passes
    # --ohfd/--no-ohfd, so accept (and ignore) the flags here or the Python daemon exits at startup.
    p.add_argument("--ohfd", dest="ohfd", action="store_true", default=False,
                   help="(ohf-modemd only) Deep-SNR OHFD receiver; ignored with a warning here")
    p.add_argument("--no-ohfd", dest="ohfd", action="store_false")
    p.add_argument("--ohfd-center-hz", type=float, default=2600.0, help=argparse.SUPPRESS)
    p.add_argument("--ohfd-save-captures", action="store_true", help=argparse.SUPPRESS)
    # ohf-igate fan-out sinks (APRS-IS, SondeHub Amateur, PSKReporter OHFD) live in ohf-modemd only.
    p.add_argument("--aprs-igate", dest="aprs_igate", action="store_true", default=False,
                   help=argparse.SUPPRESS)
    p.add_argument("--no-aprs-igate", dest="aprs_igate", action="store_false")
    p.add_argument("--aprs-host", default="rotate.aprs2.net", help=argparse.SUPPRESS)
    p.add_argument("--aprs-port", type=int, default=14580, help=argparse.SUPPRESS)
    p.add_argument("--aprs-passcode", default="", help=argparse.SUPPRESS)
    p.add_argument("--sondehub", dest="sondehub", action="store_true", default=False,
                   help=argparse.SUPPRESS)
    p.add_argument("--no-sondehub", dest="sondehub", action="store_false")
    p.add_argument("--sondehub-url", default="https://api.v2.sondehub.org/amateur/telemetry",
                   help=argparse.SUPPRESS)
    p.add_argument("--pskreporter-ohfd", dest="pskreporter_ohfd", action="store_true", default=False,
                   help=argparse.SUPPRESS)
    p.add_argument("--no-pskreporter-ohfd", dest="pskreporter_ohfd", action="store_false")
    return p


def _busy_startup_fields(args: argparse.Namespace) -> dict[str, Any]:
    """fix11: BUSY sensitivity preset and extra offset for the startup event and the engine's live settings."""
    preset = (getattr(args, "busy_sensitivity", None) or "normal").strip().lower()
    if preset not in ("normal", "low"):
        preset = "normal"
    try:
        extra = float(getattr(args, "busy_threshold_offset_db", 0.0) or 0.0)
    except (TypeError, ValueError):
        extra = 0.0
    if not math.isfinite(extra):
        extra = 0.0
    return {"busy_sensitivity": preset, "busy_threshold_offset_db": round(extra, 2)}


def cli_daemon(argv: list[str] | None = None) -> int:
    # Ensure redirected stdout/stderr pipes always emit valid UTF-8 on Windows venv installs
    # (prevents cp1252 em-dash/symbol bytes from closing ohf-gui's pipe and raising Errno 22).
    for _stream in (sys.stdout, sys.stderr):
        if _stream is not None and hasattr(_stream, "reconfigure"):
            try:
                _stream.reconfigure(encoding="utf-8", errors="replace")
            except Exception:
                pass

    args = build_daemon_parser().parse_args(argv)
    if args.ohfd:
        print(
            "[ohf-daemon] NOTE: Deep-SNR OHFD is only available in ohf-modemd; --ohfd ignored.",
            file=sys.stderr,
            flush=True,
        )
    for warning in profile_arg_warnings(args.profile, args.enforce_bandplan):
        print(f"[ohf-daemon] WARNING: {warning}", file=sys.stderr, flush=True)
    if args.pskreporter:
        print(
            "[ohf-daemon] WARNING: PSKReporter spotting is only implemented in ohf-modemd; "
            "the Python reference daemon ignores --pskreporter.",
            file=sys.stderr,
            flush=True,
        )
    if args.relay and args.unattended:
        # Same refusal (and exit code) as ohf-modemd.
        print("[ohf-daemon] REFUSED: --relay (1-hop skip-zone relay) is attended-only and cannot run with --unattended.", flush=True)
        return 2
    for warning in roundtable_arg_warnings(
        args.talkgroups, args.relay, args.auto_bands, args.no_qsy_auto_same_band
    ):
        print(f"[ohf-daemon] WARNING: {warning}", file=sys.stderr, flush=True)
    if args.ignore_busy and args.unattended:
        print("[ohf-daemon] REFUSED: --ignore-busy needs an operator listening and cannot run with --unattended.", flush=True)
        return 2

    if args.list_devices_json or args.list_audio_json or args.list_serial_json:
        inputs: list[dict[str, Any]] = []
        outputs: list[dict[str, Any]] = []
        ports: list[dict[str, Any]] = []
        probed_audio = False
        if args.list_devices_json or args.list_audio_json:
            probed_audio = True
            from .audio_devices import probe_audio_devices

            # "name, host API" IDs, unique per direction (same IDs as LIST_AUDIO).
            inputs, outputs, err = probe_audio_devices()
            if err:
                print(f"[ohf-daemon] Audio device probe failed: {err}", file=sys.stderr, flush=True)
        if args.list_devices_json or args.list_serial_json:
            try:
                from serial.tools import list_ports

                for p in list_ports.comports():
                    ports.append(
                        {
                            "port": str(p.device),
                            "description": str(p.description or ""),
                            "vid": p.vid,
                            "pid": p.pid,
                        }
                    )
            except Exception as exc:
                print(f"[ohf-daemon] Serial port probe failed: {exc}", file=sys.stderr, flush=True)
        print(json.dumps({"inputs": inputs, "outputs": outputs, "ports": ports}, separators=(",", ":")), flush=True)
        # On Windows, PortAudio's Pa_Terminate() during Python teardown can crash with
        # 0xc0000374 (STATUS_HEAP_CORRUPTION) on virtual audio drivers like Flex DAX (#21).
        # Exit immediately after flushing stdout for real CLI probe invocations.
        if probed_audio and sys.platform == "win32" and argv is None:
            try:
                sys.stdout.flush()
                sys.stderr.flush()
            finally:
                os._exit(0)
        return 0

    if args.list_audio:
        devs = list_sounddevice_devices()
        print(
            "Available PortAudio devices. For --audio-in / --audio-out use the quoted \"name, host API\" "
            "(stable across restarts), a unique name substring, or the index (can change when USB devices change):"
        )
        for d in devs:
            label = f"{d['name']}, {d['hostapi']}" if d.get("hostapi") else d["name"]
            print(f"  [{d['index']:2d}] \"{label}\"  (in={d['max_in']}, out={d['max_out']}, sr={int(d['default_sr'])} Hz)")
        if sys.platform == "win32" and argv is None:
            try:
                sys.stdout.flush()
                sys.stderr.flush()
            finally:
                os._exit(0)
        return 0

    if not args.callsign:
        raise SystemExit("--callsign is required (e.g. --callsign NT7S)")

    narrow_slots: tuple[float, ...] | None = None
    if args.narrow_slots.strip():
        kept_slots, dropped_slots = parse_narrow_slots_arg(args.narrow_slots)
        if dropped_slots:
            print(
                f"Warning: --narrow-slots ignored {', '.join(dropped_slots)} (each slot must be a number in "
                f"250..2800 Hz, no duplicates, at most 8 slots); monitoring {list(kept_slots)} Hz",
                file=sys.stderr,
            )
        narrow_slots = kept_slots or None
    manual_freq = args.freq_hz if args.freq_hz > 0.0 else None

    managed_rigctld = None
    # Everything after this point runs under one try/finally so any start-up failure (backend init,
    # API port in use, ...) still stops a managed rigctld instead of orphaning it (it has no Job Object
    # outside Windows).
    try:
        if args.rigctld_managed and args.ptt == "rigctld":
            from open_hf_l2.rigctld_manager import ManagedRigctld, find_rigctld

            exe = find_rigctld(args.rigctld_exe)
            if exe is None:
                print("[ohf-daemon] --rigctld-managed: rigctld not found (bundled hamlib folder or PATH); not starting it.", flush=True)
            elif args.rigctld_model <= 0:
                print("[ohf-daemon] --rigctld-managed needs --rigctld-model; not starting rigctld.", flush=True)
            else:
                args.rigctld_host = "127.0.0.1"
                managed_rigctld = ManagedRigctld(
                    exe,
                    model=args.rigctld_model,
                    rig_path=args.rigctld_rig_path,
                    listen_port=args.rigctld_port,
                    serial_speed=args.rigctld_serial_speed,
                )
                if not managed_rigctld.start():
                    print("[ohf-daemon] rigctld is not answering yet; CAT will show as disconnected until it does.", flush=True)

        from .rig_io import busy_sensitivity_settings, busy_sensitivity_summary

        busy_sens = busy_sensitivity_settings(args.busy_sensitivity, args.busy_threshold_offset_db)
        _busy_fields = _busy_startup_fields(args)
        engine_busy_preset = _busy_fields["busy_sensitivity"]
        engine_busy_extra = _busy_fields["busy_threshold_offset_db"]
        if args.busy_sensitivity != "normal" or args.busy_threshold_offset_db:
            print(f"[ohf-daemon] {busy_sensitivity_summary(args.busy_sensitivity, busy_sens)}", flush=True)

        backend: BaseRigBackend | None = None
        try:
            if args.backend == "udp":
                bh, bp = _parse_host_port(args.udp_bind)
                ph, pp = _parse_host_port(args.udp_peer)
                backend = UdpAudioBackend(bh, bp, ph, pp)
                if manual_freq is not None:
                    backend.set_manual_freq_hz(manual_freq)
            elif args.backend == "pipewire":
                if not args.sink or not args.source:
                    raise SystemExit("--sink and --source are required for --backend pipewire")
                backend = PipeWireCivBackend(
                    args.sink,
                    args.source,
                    ptt=_build_ptt(args),
                    ptt_lead_ms=args.ptt_lead_ms,
                    ptt_tail_ms=args.ptt_tail_ms,
                    tx_gain=args.tx_gain,
                    tx_timeout_sec=args.tx_timeout,
                    narrow_slots_hz=narrow_slots,
                    manual_freq_hz=manual_freq,
                    busy_sensitivity=busy_sens,
                )
            else:
                backend = SoundDeviceBackend(
                    input_device=_parse_audio_dev(args.audio_in),
                    output_device=_parse_audio_dev(args.audio_out),
                    ptt=_build_ptt(args),
                    ptt_lead_ms=args.ptt_lead_ms,
                    ptt_tail_ms=args.ptt_tail_ms,
                    tx_gain=args.tx_gain,
                    tx_timeout_sec=args.tx_timeout,
                    narrow_slots_hz=narrow_slots,
                    manual_freq_hz=manual_freq,
                    busy_sensitivity=busy_sens,
                )
        except BaseException:
            if backend is not None:
                backend.close()
            raise

        if args.calibrate_tx:
            try:
                if args.unattended:
                    print(
                        "[ohf-daemon] REFUSED: --calibrate-tx is a manual attended dummy-load procedure "
                        "and cannot run with --unattended.",
                        flush=True,
                    )
                    return 2
                cal_gear = "N1" if args.narrow_only else "G4"
                dec = evaluate_tx_policy(
                    unattended=False,
                    narrow_locked=args.narrow_only,
                    dial_hz=backend.get_dial_freq_hz(),
                    has_live_cat=backend.has_live_cat_freq(),
                    gear_id=cal_gear,
                    carrier_hz=1500.0,
                    tx_kind="dgram",
                    is_interrogation_reply=False,
                )
                if not dec.allowed:
                    print(f"[ohf-daemon] REFUSED --calibrate-tx: {dec.reason}", flush=True)
                    return 2
                phy = HARQPhyModem()
                msg_len = 96 if args.narrow_only else 900
                msg = (f"DE {args.callsign.upper()} OPEN-HF-2800 TX ALC CALIBRATION BURST (SET 0-1 BAR ALC) 73! " * 14).encode("ascii")[:msg_len]
                tx = phy.encode_harq_burst(msg, gear_id=cal_gear, callsign=args.callsign.upper(), seq_num=1, rv=0)
                print(
                    f"[ohf-daemon] Sending {tx.duration_sec:.2f}s {cal_gear} calibration burst (tx_gain={args.tx_gain:.2f}, "
                    f"OBW99={tx.spectrum.obw_99_hz:.0f} Hz, PAPR={tx.papr_999_db:.2f} dB)..."
                )
                backend.transmit(tx.baseband_iq, tx.usb_audio)
                print(
                    "[ohf-daemon] Calibration burst complete. Keep OS mixer near 100% and adjust the radio's "
                    "USB MOD / RF POWER (or --tx-gain if needed) for 0-1 bar ALC."
                )
                return 0
            finally:
                backend.close()

        log_dir_str = args.log_dir.strip() or ("./ohf_logs" if args.save_failed_wavs else "")
        max_failed_wavs = max(0, int(getattr(args, "max_failed_wavs", 100)))
        logger: FieldTrialLogger | None = (
            FieldTrialLogger(
                log_dir_str,
                callsign=args.callsign,
                save_failed_wavs=args.save_failed_wavs,
                max_failed_wavs=max_failed_wavs,
            )
            if log_dir_str
            else None
        )
        if logger is not None:
            logger.log_startup(
                backend=args.backend,
                ptt=args.ptt,
                audio_in=args.audio_in or args.source,
                audio_out=args.audio_out or args.sink,
                tx_gain=args.tx_gain,
                initial_gear=args.initial_gear,
                min_gear=args.min_gear,
                max_gear=args.max_gear,
                ack_timeout=args.ack_timeout,
                tx_timeout=args.tx_timeout,
                save_failed_wavs=args.save_failed_wavs,
                max_failed_wavs=max_failed_wavs,
                tx_expire_sec=args.tx_expire_sec if args.tx_expire_sec > 0.0 else None,
                narrow_only=bool(args.narrow_only),
                profile_id=PROFILE_ID,
                profile_revision=profile_revision(),
                enforce_bandplan=False,
                openblas_threads=os.environ.get("OPENBLAS_NUM_THREADS"),
                omp_threads=os.environ.get("OMP_NUM_THREADS"),
                mkl_threads=os.environ.get("MKL_NUM_THREADS"),
                **_busy_startup_fields(args),
            )
            if isinstance(backend, (SoundDeviceBackend, PipeWireCivBackend)):
                backend.on_audio_warning = lambda kind, info: logger.log_event(kind, **info)

        # 0.5-second live RX audio health check on startup (immediately catches silent/muted/clipping rigs!)
        rx_probe = backend.probe_rx_audio(0.5)
        if rx_probe is not None:
            pk, rm = rx_probe["peak"], rx_probe["rms"]
            rail = rx_probe.get("rail_clip")
            if pk < 0.0002:
                print(
                    f"[ohf-daemon] WARNING: RX audio appears SILENT (peak={pk:.4f}, rms={rm:.4f})! "
                    "Check rig USB AF Output, Linux PipeWire duplex profile, or --audio-in index.",
                    flush=True,
                )
                rx_status = "silent"
            elif pk > 0.95:
                print(
                    f"[ohf-daemon] WARNING: RX audio CLIPPING (peak={pk:.3f}, rms={rm:.3f})! "
                    "Lower rig USB AF output level or OS capture volume.",
                    flush=True,
                )
                rx_status = "clipping"
            elif rail is not None and rail["clipped"]:
                print(
                    f"[ohf-daemon] WARNING: RX audio appears HARD-CLIPPED upstream (peak={pk:.4f}, rms={rm:.4f}, "
                    f"rail_samples={rail['rail_samples']}, near_rail={rail['near_rail_samples']}, "
                    f"ratio={rail['density_ratio']:.1f}x)! Lower rig USB AF Output or virtual-cable input, "
                    "then bring OS Recording level closer to 0 dB.",
                    flush=True,
                )
                rx_status = "clipping_upstream"
            else:
                print(f"[ohf-daemon] RX Audio Check: peak={pk:.3f} rms={rm:.3f} (OK — live audio detected)", flush=True)
                rx_status = "ok"
            if logger is not None:
                extra: dict[str, Any] = {}
                if rail is not None:
                    extra["rail_samples"] = rail["rail_samples"]
                    extra["near_rail_samples"] = rail["near_rail_samples"]
                    if math.isfinite(rail["density_ratio"]):
                        extra["rail_ratio"] = round(rail["density_ratio"], 1)
                    if rail["skipped_tonal"]:
                        extra["rail_check"] = "skipped_tonal"
                logger.log_event(
                    "rx_audio_check", status=rx_status, peak=round(pk, 4), rms=round(rm, 4), **extra
                )

        engine = OpenHFLinkEngine(
            callsign=args.callsign,
            backend=backend,
            initial_gear=args.initial_gear,
            min_gear=args.min_gear,
            max_gear=args.max_gear,
            ack_timeout_sec=args.ack_timeout,
            max_link_timeouts=args.max_link_timeouts,
            logger=logger,
            narrow_only=args.narrow_only,
            narrow_locked=args.narrow_only,
            unattended=args.unattended,
            monitor_dgrams=args.monitor,
            ignore_busy=args.ignore_busy,
            auto_ack_anycast_dgrams=args.auto_ack_anycast,
            tx_expire_sec=args.tx_expire_sec,
            cw_id_enabled=args.cw_id,
            cw_id_wpm=args.cw_id_wpm,
            cw_id_tone_hz=args.cw_id_tone_hz,
        )
        engine.busy_sensitivity = engine_busy_preset
        engine.busy_threshold_offset_db = engine_busy_extra
        if args.ignore_busy:
            print("[ohf-daemon] --ignore-busy ACTIVE: the busy detector will not hold back TX. Listen before transmitting!", flush=True)
        if args.unattended:
            cat_ok = backend.has_live_cat_freq()
            dial_f = backend.get_dial_freq_hz()
            if not cat_ok or dial_f is None:
                print(
                    "[ohf-daemon] --unattended ACTIVE: live CAT dial frequency is currently UNKNOWN — "
                    "all RF transmissions will be BLOCKED until CAT reports an authorized frequency (§ 97.221 / § 97.203).",
                    flush=True,
                )
            else:
                print(
                    f"[ohf-daemon] --unattended ACTIVE: live CAT dial={dial_f / 1e6:.4f} MHz "
                    "(enforcing § 97.221(b)/(c)(2), § 97.203(d), and § 97.305(c) centrally).",
                    flush=True,
                )
        bcn_caps = 0
        if args.beacon_caps.strip():
            for tok in args.beacon_caps.split(","):
                name = tok.strip().upper()
                if name and hasattr(BeaconCaps, name):
                    bcn_caps |= int(getattr(BeaconCaps, name))
        if args.grid.strip() or args.beacon_interval > 0.0:
            engine.configure_beacon(
                grid=args.grid.strip(),
                pwr_dbm=args.pwr_dbm,
                interval_sec=args.beacon_interval,
                caps=bcn_caps,
                narrow_mode=True,
            )
        stop_flag = False
        stop_reason = ""

        def _request_stop(reason: str = "shutdown command") -> None:
            nonlocal stop_flag, stop_reason
            if not stop_reason:
                stop_reason = reason
            stop_flag = True

        def _telemetry_flags() -> int:
            f = 0
            if backend.is_tx_active():
                f |= FLAG_PTT
            if backend.is_channel_busy():
                f |= FLAG_BUSY
            if backend.is_burst_active():
                f |= FLAG_RX_SYNC
            if engine.narrow_only:
                f |= FLAG_NARROW_ONLY
            return f

        telemetry: OhftTelemetryServer | None = (
            OhftTelemetryServer(
                host=args.host,
                port=args.telemetry_port,
                fps=args.waterfall_fps,
                state_flags_fn=_telemetry_flags,
            )
            if args.telemetry_port >= 0
            else None
        )
        if telemetry is not None:
            backend.on_audio_tap = telemetry.push_audio

            def _on_burst_telemetry(rx: Any, spot: dict[str, Any]) -> None:
                gear_s = str(spot.get("gear", "G2")).upper()
                g_idx = int(GEAR_ID_TO_IDX.get(gear_s, 2))
                carrier_hz = float(spot.get("carrier_hz", 1500.0))
                snr_db = float(spot.get("snr_db", 0.0))
                evm_db = float(spot.get("evm_db", 0.0))
                if getattr(rx, "eq_symbols", None) is not None and len(rx.eq_symbols) > 0:
                    telemetry.emit_constellation(
                        gear_idx=g_idx,
                        rv=int(getattr(rx, "rv", 0)),
                        carrier_hz=carrier_hz,
                        snr_db=snr_db,
                        evm_db=evm_db,
                        eq_symbols=rx.eq_symbols,
                    )
                hdr = getattr(rx, "header", None)
                is_narrow = bool(hdr.narrow_mode) if hdr is not None else (spot.get("mode") == "OHF500")
                is_bcn = bool(hdr.is_beacon) if hdr is not None else (spot.get("ftype") == "BEACON")
                tflags = TAG_CRC_OK
                if is_narrow:
                    tflags |= TAG_NARROW
                if is_bcn:
                    tflags |= TAG_BEACON
                if str(spot.get("dst", "")).upper() == engine.local_addr.format().upper():
                    tflags |= TAG_TO_US
                grid = str(spot.get("tx_grid", ""))
                lbl = f"{gear_s} {snr_db:+.0f}dB" + (f" {grid}" if grid else "")
                telemetry.emit_waterfall_tag(
                    duration_sec=1.5 if is_narrow else 0.8,
                    carrier_hz=carrier_hz,
                    bw_hz=450.0 if is_narrow else 2600.0,
                    snr_db=snr_db,
                    gear_idx=g_idx,
                    tag_flags=tflags,
                    callsign=str(spot.get("src", "")),
                    label=lbl,
                )

            engine.on_burst_telemetry = _on_burst_telemetry

        engine.on_trace = lambda line: print(line, flush=True)
        rx_dir = args.rx_dir.strip() or None
        api = L2ApiServer(
            engine,
            host=args.host,
            port=args.api_port,
            rx_dir=rx_dir,
            telemetry_server=telemetry,
            on_shutdown=_request_stop,
        )
        if api.file_receiver is not None:
            orig_on_ev = api.file_receiver.on_event

            def _log_file_ev(ev: dict[str, Any]) -> None:
                phase = ev.get("phase")
                if phase == "start":
                    print(f"[ohf-daemon] Incoming file: {ev.get('name')} ({ev.get('size')} B)...", flush=True)
                elif phase == "error":
                    print(f"[ohf-daemon] File RX error: {ev.get('error')}", flush=True)
                elif phase == "complete":
                    tag = "PASS" if ev.get("sha_ok") else "FAIL"
                    print(f"[ohf-daemon] Saved {ev.get('path')} ({ev.get('size')} B, SHA-256 {tag})", flush=True)
                    if logger is not None:
                        logger.log_event(
                            "file_rx_complete",
                            name=ev.get("name"),
                            size=ev.get("size"),
                            sha_ok=ev.get("sha_ok"),
                            sha256=ev.get("sha256"),
                        )
                if orig_on_ev is not None:
                    orig_on_ev(ev)

            api.file_receiver.on_event = _log_file_ev

        tnc = (
            WinlinkTncShim(
                engine,
                host=args.host,
                ctrl_port=args.tnc_ctrl_port,
                data_port=args.tnc_data_port,
                vara_version=args.tnc_vara_version,
            )
            if args.tnc_ctrl_port > 0
            else None
        )
        kiss = (
            KissTncServer(engine, host=args.host, port=args.kiss_port)
            if args.kiss_port > 0
            else None
        )

        api.start()
        if telemetry is not None:
            telemetry.start()
        if tnc is not None:
            tnc.start()
        if kiss is not None:
            kiss.start()
        engine.start()

        print(
            f"[ohf-daemon] Callsign={engine.local_addr.format()} | Backend={args.backend} | PTT={args.ptt} | "
            f"Gear={args.initial_gear}..{args.max_gear} | L2-API={args.host}:{api.bound_port}"
            + (f" | OHFT={args.host}:{telemetry.bound_port}@{telemetry.fps}Hz" if telemetry else "")
            + (f" | Winlink-TNC={args.host}:{tnc.bound_ctrl_port}/{tnc.bound_data_port}" if tnc else "")
            + (f" | KISS={args.host}:{kiss.bound_port}" if kiss else "")
            + (f" | Inbox={rx_dir}" if rx_dir else "")
            + (f" | Log={logger.log_path}" if logger else "")
            + f" | BLAS={os.environ.get('OPENBLAS_NUM_THREADS', '?')}",
            flush=True,
        )

        if args.supervised:
            ready = {
                "api_port": api.bound_port,
                "telemetry_port": telemetry.bound_port if telemetry is not None else 0,
                "winlink_ctrl_port": tnc.bound_ctrl_port if tnc is not None else None,
                "winlink_data_port": tnc.bound_data_port if tnc is not None else None,
                "kiss_port": kiss.bound_port if kiss is not None else None,
                "pid": os.getpid(),
                "version": OHF_VERSION,
            }
            print("OHF_READY " + json.dumps(ready, separators=(",", ":")), flush=True)

            def _watch_stdin() -> None:
                try:
                    while sys.stdin.read(1):
                        pass
                except Exception:
                    pass
                _request_stop("GUI closed (stdin EOF)")

            threading.Thread(target=_watch_stdin, name="ohf-supervised-stdin", daemon=True).start()

        def _sig(signum: int, _frame: object) -> None:
            _request_stop(f"signal {signal.Signals(signum).name}")

        signal.signal(signal.SIGINT, _sig)
        if hasattr(signal, "SIGTERM"):
            signal.signal(signal.SIGTERM, _sig)

        try:
            while not stop_flag:
                time.sleep(0.25)
        except BaseException as exc:
            if not stop_reason:
                stop_reason = f"error: {type(exc).__name__}: {exc}"[:200]
            raise
        finally:
            print("\n[ohf-daemon] Shutting down cleanly...", flush=True)
            # Log first: the GUI kills a daemon that is still closing after 4 s, so an event written only
            # after teardown (audio, CAT, rigctld) could be lost and a normal exit would look like a crash.
            if logger is not None:
                try:
                    logger.log_event("shutdown", **shutdown_summary(stop_reason or "stopped", engine.get_status()))
                except Exception:
                    try:
                        logger.log_event("shutdown", reason=stop_reason or "stopped")
                    except Exception:
                        pass  # logging must never block teardown
            engine.stop()
            if kiss is not None:
                kiss.stop()
            if tnc is not None:
                tnc.stop()
            if telemetry is not None:
                telemetry.stop()
            api.stop()
            backend.close()
            if logger is not None:
                try:
                    logger.log_event("shutdown_complete")
                finally:
                    logger.close()
        return 0
    finally:
        if managed_rigctld is not None:
            managed_rigctld.stop()


_SHUTDOWN_SUMMARY_KEYS = (
    "cat_rig_model",
    "cat_rig_name",
    "tx_check",
    "frames_tx",
    "frames_rx",
    "harq_repairs_tx",
    "harq_repairs_rx",
    "bytes_tx_app",
    "bytes_rx_app",
    "bytes_tx_wire",
    "narrow_only",
    "profile_id",
    "enforce_bandplan",
)


def shutdown_summary(reason: str, status: dict[str, Any]) -> dict[str, Any]:
    """Fields of the `shutdown` session-log event (same keys as ohf-modemd's)."""
    dial = status.get("dial_freq_hz")
    fields: dict[str, Any] = {"reason": reason}
    fields.update({k: status.get(k) for k in _SHUTDOWN_SUMMARY_KEYS})
    fields["dial_freq_hz"] = round(float(dial)) if dial is not None else None
    fields["status"] = status
    return fields


# ---------------------------------------------------------------------------
# 2. `ohf-chat` — Profile 1 Interactive Chat Client (with /sendfile & FILE_RX alerts)
# ---------------------------------------------------------------------------


def cli_chat(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description="open-hf-2800 Profile 1 Interactive HF Chat")
    p.add_argument("--host", default="127.0.0.1")
    p.add_argument("--port", type=int, default=7350)
    p.add_argument("--peer", default="", help="Optional peer callsign to connect immediately")
    args = p.parse_args(argv)

    cli = L2ApiClient(args.host, args.port)
    cli.open_stream(CHAT_STREAM_ID, name="chat", compressible=True, urgent=True)
    if args.peer:
        cli.connect_peer(args.peer)

    stop = threading.Event()
    active_send: dict[str, Any] = {"name": None, "total": 0, "last_acked": -1}

    def _event_printer() -> None:
        last_rx_pct = -20.0
        utf8_dec = codecs.getincrementaldecoder("utf-8")("replace")
        while not stop.is_set():
            ev = cli.next_event(timeout=0.3)
            if ev is None:
                continue
            et = ev.get("event")
            if et == "STREAM_DATA" and ev.get("stream_id") == CHAT_STREAM_ID:
                raw_chunk = base64.b64decode(ev["data_b64"])
                txt = utf8_dec.decode(raw_chunk, final=bool(ev.get("fin", False)))
                if txt:
                    print(f"\r[PEER] {txt}", end="" if txt.endswith("\n") else "\n", flush=True)
                    print("> ", end="", flush=True)
            elif et == "DGRAM_RX":
                txt = base64.b64decode(ev["data_b64"]).decode("utf-8", errors="replace")
                dst_s = f"->{ev.get('dst')}" if ev.get("dst") else ""
                print(f"\r[DGRAM {ev.get('src')}{dst_s} | SNR {ev.get('snr_db')} dB] {txt}\n> ", end="", flush=True)
            elif et == "STATE":
                print(f"\r[LINK] State={ev.get('state')} Peer={ev.get('peer')}\n> ", end="", flush=True)
            elif et == "FILE_RX":
                phase = ev.get("phase")
                if phase == "start":
                    last_rx_pct = 0.0
                    print(f"\r[FILE RX] Incoming {ev.get('name')} ({ev.get('size'):,} B)...\n> ", end="", flush=True)
                elif phase == "error":
                    print(f"\r[FILE RX] Error: {ev.get('error')}\n> ", end="", flush=True)
                elif phase == "progress":
                    pct = float(ev.get("pct", 0.0))
                    if pct - last_rx_pct >= 20.0 and pct < 100.0:
                        last_rx_pct = pct
                        snr = ev.get("snr_db")
                        snr_s = f" | SNR={snr:+.1f} dB" if snr is not None else ""
                        print(
                            f"\r[FILE RX] {ev.get('name')} {ev.get('received'):,} / {ev.get('total'):,} B ({pct:.0f}%){snr_s}\n> ",
                            end="",
                            flush=True,
                        )
                elif phase == "complete":
                    tag = "PASS" if ev.get("sha_ok") else "FAIL"
                    print(
                        f"\r[FILE RX] Saved {ev.get('path')} ({ev.get('size'):,} B, SHA-256 {tag})\n> ",
                        end="",
                        flush=True,
                    )
            elif et == "LINK_STATUS" and active_send["name"] is not None:
                acked = int(ev.get("stream_tx_acked", {}).get(str(FILE_STREAM_ID), 0))
                total = int(active_send["total"])
                if acked != active_send["last_acked"] and total > 0:
                    active_send["last_acked"] = acked
                    pct = min(100.0, 100.0 * acked / float(total))
                    if acked >= total:
                        print(
                            f"\r[FILE TX] Sent {active_send['name']} (100% ACKed, Gear={ev.get('tx_gear')}, HARQ={ev.get('harq_repairs_tx')})\n> ",
                            end="",
                            flush=True,
                        )
                        active_send["name"] = None
                    else:
                        print(
                            f"\r[FILE TX] {active_send['name']} {acked:,} / {total:,} B ({pct:.0f}%) | Gear={ev.get('tx_gear')}\n> ",
                            end="",
                            flush=True,
                        )

    threading.Thread(target=_event_printer, daemon=True).start()
    print(
        f"Connected to ohf-daemon at {args.host}:{args.port}.\n"
        f"Commands: /connect <CALL>, /cq <msg>, /qsy <freq|band>, /sendfile <path>, /status, /id, /disconnect, /quit"
    )

    try:
        while True:
            line = input("> ")
            s = line.strip()
            if not s:
                continue
            if s.startswith("/quit"):
                break
            if s.startswith("/connect "):
                parts = s.split()
                cli.connect_peer(parts[1], gear=parts[2] if len(parts) >= 3 else None)
            elif s == "/disconnect":
                cli.disconnect_peer()
            elif s.startswith("/cq "):
                cli.send_dgram("CQ", s[4:].encode("utf-8"))
            elif s.startswith("/sendfile "):
                fpath = Path(s[10:].strip()).expanduser()
                if not fpath.is_file():
                    print(f"[FILE TX] File not found: {fpath}")
                    continue
                try:
                    stream_bytes, digest = pack_file_stream_payload(fpath)
                except FileTooLargeError as exc:
                    print(f"[FILE TX] Cannot send {fpath.name}: {exc}")
                    continue
                active_send.update({"name": fpath.name, "total": len(stream_bytes), "last_acked": -1})
                cli.open_stream(FILE_STREAM_ID, name=fpath.name, compressible=True, urgent=False, resume_offset=0)
                cli.send_stream_data(FILE_STREAM_ID, stream_bytes, fin=True)
                print(
                    f"[FILE TX] Queued {fpath.name} ({fpath.stat().st_size:,} B, sha256={digest[:12]}...) "
                    f"on background Stream #2 — keep typing chat anytime!"
                )
            elif s == "/qsy" or s.startswith("/qsy "):
                arg = s[4:].strip()
                if not arg:
                    st = cli.get_status()
                    df = st.get("dial_freq_hz")
                    cur = f"{float(df) / 1e6:.4f} MHz" if df else "unknown"
                    print(f"[QSY] Current dial: {cur}. Usage: /qsy <freq|band> (e.g. /qsy 14.145, /qsy 7088, /qsy 20m)")
                    continue
                try:
                    hz = parse_freq_input_hz(arg)
                except ValueError as exc:
                    print(f"[QSY] {exc}")
                    continue
                res = cli.qsy(hz)
                if res.get("ok"):
                    actual = float(res.get("freq_hz") or hz)
                    src = "via CAT" if res.get("source") == "cat" else "(manual — no CAT)"
                    print(f"[QSY] Tuned to {actual / 1e6:.4f} MHz {src}")
                else:
                    print(f"[QSY] Failed: {res.get('error', 'unknown error')}")
            elif s == "/id":
                cli.send_cmd({"cmd": "ID_NOW"})
            elif s == "/status":
                st = cli.get_status()
                df = st.get("dial_freq_hz")
                dial_s = f" | Dial={float(df) / 1e6:.4f} MHz" if df else ""
                print(
                    f"[STATUS] {st.get('callsign')} -> {st.get('peer')} ({st.get('state')}){dial_s} | "
                    f"Gear={st.get('tx_gear')} ({st.get('tx_bps')} bps) | SNR={st.get('rx_snr_db')} dB | "
                    f"EVM={st.get('rx_evm_db')} dB | HARQ TX/RX={st.get('harq_repairs_tx')}/{st.get('harq_repairs_rx')} | "
                    f"ID due in {st.get('id_due_in_sec')}s"
                )
                tc = st.get("tx_check") or {}
                if tc.get("state") == "confirmed":
                    print(f"[TX CHECK] Confirmed clean: {tc.get('best_peer')} measured {tc.get('best_evm_db')} dB EVM "
                          f"on {tc.get('best_gear')} at {tc.get('best_utc')}")
                elif tc.get("state") == "not_confirmed":
                    print(f"[TX CHECK] Best peer report {tc.get('best_evm_db')} dB EVM ({tc.get('reports')} reports). "
                          f"{tc.get('hint')}")
            else:
                cli.send_stream_data(CHAT_STREAM_ID, (line + "\n").encode("utf-8"))
    except (EOFError, KeyboardInterrupt):
        pass
    finally:
        stop.set()
        cli.close()
    return 0


# ---------------------------------------------------------------------------
# 3. `ohf-file` — Profile 1 Resumable Chunked File Transfer Client (Live Progress)
# ---------------------------------------------------------------------------


def _file_send(args: argparse.Namespace) -> int:
    fpath = Path(args.file)
    try:
        stream_bytes, digest = pack_file_stream_payload(fpath)
    except FileTooLargeError as exc:
        raise SystemExit(f"Cannot send {fpath.name}: {exc}") from None
    total_stream = len(stream_bytes)
    cli = L2ApiClient(args.host, args.port)
    try:
        st = cli.get_status()
        if st.get("state") != "CONNECTED":
            if not args.peer:
                raise SystemExit("Not connected; provide --peer <CALL>")
            cli.connect_peer(args.peer, gear=args.gear)
            deadline = time.monotonic() + 20.0
            while time.monotonic() < deadline:
                ev = cli.next_event(timeout=0.3)
                if ev and ev.get("event") == "STATE" and ev.get("state") == "CONNECTED":
                    break
            else:
                raise SystemExit("Timed out waiting for peer CONNECT")

        offset = int(args.resume_offset)
        cli.open_stream(
            FILE_STREAM_ID,
            name=fpath.name,
            compressible=not args.no_compress,
            urgent=False,
            resume_offset=offset,
        )
        t_start = time.monotonic()
        print(f"[SEND] {fpath.name} ({fpath.stat().st_size:,} B file, {total_stream:,} B stream, sha256={digest[:12]}...) from offset {offset}")
        cli.send_stream_data(FILE_STREAM_ID, stream_bytes[offset:], fin=True)

        last_acked = offset
        while True:
            ev = cli.next_event(timeout=0.25)
            if ev and ev.get("event") == "STREAM_RESUME_REQ" and ev.get("stream_id") == FILE_STREAM_ID:
                new_off = int(ev["rx_offset"])
                print(f"[SEND] Peer requested STREAM_RESUME at byte {new_off:,}")
                offset = new_off
                last_acked = new_off
                cli.open_stream(FILE_STREAM_ID, name=fpath.name, compressible=not args.no_compress, resume_offset=new_off)
                cli.send_stream_data(FILE_STREAM_ID, stream_bytes[new_off:], fin=True)

            st = cli.get_status()
            acked = int(st.get("stream_tx_acked", {}).get(str(FILE_STREAM_ID), last_acked))
            queued = int(st.get("stream_tx_queued", {}).get(str(FILE_STREAM_ID), 0))
            if acked > last_acked:
                last_acked = acked
                elapsed = max(time.monotonic() - t_start, 0.05)
                pct = min(100.0, 100.0 * acked / float(max(total_stream, 1)))
                eff_bps = 8.0 * max(0, acked - offset) / elapsed
                snr = st.get("rx_snr_db")
                snr_s = f" | SNR={snr:+.1f} dB" if snr is not None else ""
                print(
                    f"[SEND] {fpath.name}  {acked:,} / {total_stream:,} B ({pct:5.1f}%) | "
                    f"Gear={st.get('tx_gear')} ({st.get('tx_bps')} bps){snr_s} | "
                    f"HARQ={st.get('harq_repairs_tx')} | {eff_bps/1000.0:.2f} kbps eff",
                    flush=True,
                )

            if queued == 0 and st.get("in_flight_seq") is None and acked >= total_stream:
                elapsed = max(time.monotonic() - t_start, 0.05)
                print(
                    f"[SEND] Transfer complete in {elapsed:.1f}s! Gear={st.get('tx_gear')} "
                    f"HARQ repairs={st.get('harq_repairs_tx')} Wire bytes={st.get('bytes_tx_wire'):,}"
                )
                return 0
    finally:
        cli.close()


def _file_recv(args: argparse.Namespace) -> int:
    out_dir = Path(args.out_dir)

    def _printer(ev: dict[str, Any]) -> None:
        phase = ev.get("phase")
        snr = ev.get("snr_db")
        snr_s = f" | SNR={snr:+.1f} dB" if snr is not None else ""
        if phase == "start":
            print(f"[RECV] Incoming: {ev.get('name')} ({ev.get('size'):,} B, sha256={str(ev.get('sha256'))[:12]}...){snr_s}", flush=True)
        elif phase == "error":
            print(f"[RECV] Error: {ev.get('error')}", flush=True)
        elif phase == "progress" and ev.get("total", 0) > 0:
            print(
                f"[RECV] {ev.get('name')}  {ev.get('received'):,} / {ev.get('total'):,} B ({ev.get('pct'):5.1f}%){snr_s}",
                flush=True,
            )
        elif phase == "complete":
            tag = "PASS" if ev.get("sha_ok") else "FAIL"
            print(
                f"[RECV] Saved {ev.get('path')} ({ev.get('size'):,} B) | SHA-256={tag} ({str(ev.get('sha256'))[:12]}...)",
                flush=True,
            )

    receiver = AutoFileReceiver(out_dir, on_event=_printer)
    cli = L2ApiClient(args.host, args.port)
    last_snr: float | None = None
    try:
        peer: str | None = cli.get_status().get("peer")
        cli.open_stream(FILE_STREAM_ID, name="recv", resume_offset=receiver.partial_bytes if receiver.can_resume_from(peer) else 0)
        if receiver.partial_peer:
            print(
                f"[RECV] Existing partial transfer found ({receiver.partial_bytes:,} B); "
                f"will send STREAM_RESUME when {receiver.partial_peer} connects."
            )
        mode_s = "watch mode (multi-file)" if args.watch else "single-file mode"
        print(f"[RECV] Listening for Stream #{FILE_STREAM_ID} on {args.host}:{args.port} ({mode_s}) -> {out_dir}", flush=True)
        while True:
            ev = cli.next_event(timeout=0.5)
            if ev is None:
                continue
            et = ev.get("event")
            if et == "LINK_STATUS":
                last_snr = ev.get("rx_snr_db")
            elif et == "STATE":
                peer = ev.get("peer")
                if ev.get("state") == "CONNECTED" and receiver.can_resume_from(peer):
                    cli.send_cmd({"cmd": "STREAM_RESUME", "stream_id": FILE_STREAM_ID, "rx_offset": receiver.partial_bytes})
            elif et == "STREAM_DATA" and ev.get("stream_id") == FILE_STREAM_ID:
                off = int(ev["offset"])
                chunk = base64.b64decode(ev["data_b64"])
                rec = receiver.feed_chunk(off, chunk, bool(ev.get("fin")), snr_db=last_snr, peer=peer)
                if rec is not None and not args.watch:
                    return 0 if rec.get("sha_ok") else 1
    except KeyboardInterrupt:
        return 0
    finally:
        cli.close()


def cli_file(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description="open-hf-2800 Profile 1 Resumable File Transfer")
    sub = p.add_subparsers(dest="cmd", required=True)

    ps = sub.add_parser("send", help="Send a file over L2 Stream #2 with live progress")
    ps.add_argument("--host", default="127.0.0.1")
    ps.add_argument("--port", type=int, default=7350)
    ps.add_argument("--peer", default="")
    ps.add_argument("--file", required=True)
    ps.add_argument("--gear", default=None)
    ps.add_argument("--resume-offset", type=int, default=0)
    ps.add_argument("--no-compress", action="store_true")

    pr = sub.add_parser("recv", help="Receive file(s) over L2 Stream #2 with live progress")
    pr.add_argument("--host", default="127.0.0.1")
    pr.add_argument("--port", type=int, default=7351)
    pr.add_argument("--out-dir", required=True)
    pr.add_argument("--watch", action="store_true", help="Stay running to receive unlimited back-to-back files")

    args = p.parse_args(argv)
    return _file_send(args) if args.cmd == "send" else _file_recv(args)
