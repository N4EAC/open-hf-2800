"""US FCC Part 97 Regulatory Policy & Unattended-Station Enforcement for open-hf-2800.

Centralizes frequency/bandwidth/emission checks referenced by:
  - 47 CFR § 97.221(b): Automatically Controlled Digital Station (ACDS) >500 Hz (up to 2.8 kHz) subbands
  - 47 CFR § 97.221(c)(2): Outside § 97.221(b), ACDS may transmit ONLY in response to interrogation
    and strictly within <= 500 Hz occupied bandwidth
  - 47 CFR § 97.203(d): Automatically controlled HF beacons are restricted to 28.200–28.300 MHz
  - 47 CFR § 97.305(c) & § 97.3(c)(2)-(5): Digital voice (`StreamID.VOICE`) is a phone emission
    not authorized in US HF RTTY/data-only segments; wide Digital SSTV image emissions belong in
    phone/image segments (whereas <= 500 Hz image or ordinary binary file transfers are data).
"""

from __future__ import annotations

from dataclasses import dataclass
from functools import lru_cache
from pathlib import Path

from .frames import StreamID


# Bandplan profile identity. The Rust daemon (`ohf-modemd`) loads any validated profile from
# `profiles/*.toml`; this Python reference enforces only the built-in US FCC Part 97 rules
# hard-coded below (identical to profiles/us-fcc.toml), so it always reports `us-fcc`.
PROFILE_ID = "us-fcc"
PROFILE_NAME = "United States (FCC Part 97)"


@lru_cache(maxsize=1)
def profile_revision() -> str:
    """`revision` of the repo's profiles/us-fcc.toml ("" if it cannot be read)."""
    try:
        import tomllib

        path = Path(__file__).resolve().parents[2] / "profiles" / f"{PROFILE_ID}.toml"
        return str(tomllib.loads(path.read_text(encoding="utf-8")).get("revision", ""))
    except Exception:
        return ""


def profile_arg_warnings(profile: str, enforce_bandplan: bool) -> list[str]:
    """Warnings for `--profile` / `--enforce-bandplan` values this reference cannot honor.

    The GUI supervisor always passes `--profile <id>`, so the Python daemon must accept the
    flag; anything other than `us-fcc` still runs under the US rules (reported as such in
    LINK_STATUS `profile_id`), which is the stricter direction for most other profiles.
    """
    out: list[str] = []
    pid = (profile or PROFILE_ID).strip().lower()
    if pid != PROFILE_ID:
        out.append(
            f"--profile {profile!r} is not supported by the Python reference modem; "
            f"enforcing {PROFILE_NAME} ({PROFILE_ID}) rules instead. Use ohf-modemd for regional profiles."
        )
    if enforce_bandplan:
        out.append(
            "--enforce-bandplan is not supported by the Python reference modem (voluntary bandplan "
            "advisories are Rust-only); statutory US Part 97 limits are still enforced."
        )
    return out


# 47 CFR § 97.221(b) — US HF ACDS wide (>500 Hz, <=2.8 kHz) subbands (Hz)
ACDS_WIDE_HF_SEGMENTS_HZ: tuple[tuple[float, float], ...] = (
    (3_585_000.0, 3_600_000.0),   # 80m
    (7_100_000.0, 7_105_000.0),   # 40m
    (10_140_000.0, 10_150_000.0), # 30m
    (14_095_000.0, 14_099_500.0), # 20m (below 14.100 IBP beacon)
    (14_100_500.0, 14_112_000.0), # 20m (above 14.100 IBP beacon)
    (18_105_000.0, 18_110_000.0), # 17m
    (21_090_000.0, 21_100_000.0), # 15m
    (24_925_000.0, 24_930_000.0), # 12m
    (28_120_000.0, 28_189_000.0), # 10m
)

# 47 CFR § 97.305(c) — US HF RTTY/Data-only segments (Hz) where Phone (StreamID.VOICE) is NOT authorized
HF_DATA_NO_PHONE_SEGMENTS_HZ: tuple[tuple[float, float], ...] = (
    (3_500_000.0, 3_600_000.0),   # 80m CW/RTTY/Data
    (7_000_000.0, 7_125_000.0),   # 40m CW/RTTY/Data (ITU Region 2 / US)
    (10_100_000.0, 10_150_000.0), # 30m CW/RTTY/Data (no phone/image anywhere on 30m)
    (14_000_000.0, 14_150_000.0), # 20m CW/RTTY/Data
    (18_068_000.0, 18_110_000.0), # 17m CW/RTTY/Data
    (21_000_000.0, 21_200_000.0), # 15m CW/RTTY/Data
    (24_890_000.0, 24_930_000.0), # 12m CW/RTTY/Data
    (28_000_000.0, 28_300_000.0), # 10m CW/RTTY/Data
)

# 47 CFR § 97.305(c) — US HF Phone/Image-only segments (Hz) where RTTY/Data is NOT authorized
# (160m 1.8–2.0 MHz and 60m channels authorize both phone & data; 30m has no phone segment)
HF_PHONE_NO_DATA_SEGMENTS_HZ: tuple[tuple[float, float], ...] = (
    (3_600_000.0, 4_000_000.0),   # 80m/75m Phone/Image
    (7_125_000.0, 7_300_000.0),   # 40m Phone/Image
    (14_150_000.0, 14_350_000.0), # 20m Phone/Image
    (18_110_000.0, 18_168_000.0), # 17m Phone/Image
    (21_200_000.0, 21_450_000.0), # 15m Phone/Image
    (24_930_000.0, 24_990_000.0), # 12m Phone/Image
    (28_300_000.0, 29_700_000.0), # 10m Phone/Image
)

# All US HF RTTY/Data segments where § 97.221(c)(2) <=500 Hz interrogation-only ACDS is authorized
# (includes 160m all-mode band plus all HF data segments above; excludes channelized 60m)
HF_ACDS_NARROW_SEGMENTS_HZ: tuple[tuple[float, float], ...] = (
    (1_800_000.0, 2_000_000.0),   # 160m
    *HF_DATA_NO_PHONE_SEGMENTS_HZ,
)

# 47 CFR § 97.203(d) — US automatically controlled HF beacon segment (10m only)
HF_AUTO_BEACON_SEGMENTS_HZ: tuple[tuple[float, float], ...] = (
    (28_200_000.0, 28_300_000.0), # 10m auto beacon subband (<= 100 W PEP)
)

# 47 CFR § 97.303(h) — US 60m discrete 2.8 kHz channels (edges = center +/- 1.4 kHz; no ACDS)
US_60M_CHANNELS_HZ: tuple[tuple[float, float], ...] = (
    (5_330_600.0, 5_333_400.0),   # Ch 1: center 5332.0 kHz (USB dial 5330.5 kHz)
    (5_346_600.0, 5_349_400.0),   # Ch 2: center 5348.0 kHz (USB dial 5346.5 kHz)
    (5_357_100.0, 5_359_900.0),   # Ch 3: center 5358.5 kHz (USB dial 5357.0 kHz)
    (5_371_600.0, 5_374_400.0),   # Ch 4: center 5373.0 kHz (USB dial 5371.5 kHz)
    (5_403_600.0, 5_406_400.0),   # Ch 5: center 5405.0 kHz (USB dial 5403.5 kHz)
)

# 47 CFR § 97.305(c) — US 6m CW-only segment (data/phone/image authorized 50.100–54.000 MHz)
VHF_6M_CW_ONLY_SEGMENTS_HZ: tuple[tuple[float, float], ...] = (
    (50_000_000.0, 50_100_000.0),
)

NARROW_GEARS: frozenset[str] = frozenset({"G0", "N1", "N2", "N3"})


def is_narrow_gear(gear_id: str) -> bool:
    return gear_id.strip().upper() in NARROW_GEARS


def emission_bw_hz(gear_id: str) -> float:
    return 500.0 if is_narrow_gear(gear_id) else 2800.0


def rf_edges_hz(dial_hz: float, carrier_hz: float, gear_id: str) -> tuple[float, float]:
    """Return conservative (rf_lo_hz, rf_hi_hz) occupied edges for a USB transmission."""
    center = float(dial_hz) + float(carrier_hz)
    half_bw = 0.5 * emission_bw_hz(gear_id)
    return center - half_bw, center + half_bw


def _contained_in_any(lo_hz: float, hi_hz: float, segments: tuple[tuple[float, float], ...]) -> bool:
    return any(lo_hz >= seg_lo and hi_hz <= seg_hi for seg_lo, seg_hi in segments)


def _overlaps_any(lo_hz: float, hi_hz: float, segments: tuple[tuple[float, float], ...]) -> bool:
    return any(hi_hz > seg_lo and lo_hz < seg_hi for seg_lo, seg_hi in segments)


def in_acds_wide_subband(dial_hz: float, carrier_hz: float = 1500.0, gear_id: str = "G1") -> bool:
    """True if full emission fits inside a 47 CFR § 97.221(b) wide ACDS subband (or >=50.1 MHz)."""
    lo, hi = rf_edges_hz(dial_hz, carrier_hz, gear_id)
    if lo >= 50_100_000.0:
        return True
    return _contained_in_any(lo, hi, ACDS_WIDE_HF_SEGMENTS_HZ)


def in_acds_narrow_subband(dial_hz: float, carrier_hz: float = 1500.0, gear_id: str = "N1") -> bool:
    """True if full <=500 Hz emission fits inside a US HF RTTY/data segment (§ 97.221(c)(2))."""
    if not is_narrow_gear(gear_id):
        return False
    lo, hi = rf_edges_hz(dial_hz, carrier_hz, gear_id)
    if lo >= 50_100_000.0:
        return True
    return _contained_in_any(lo, hi, HF_ACDS_NARROW_SEGMENTS_HZ)


def in_auto_beacon_subband(dial_hz: float, carrier_hz: float = 1500.0, gear_id: str = "G0") -> bool:
    """True if full emission fits inside 28.200–28.300 MHz (§ 97.203(d)) or >=50.1 MHz."""
    lo, hi = rf_edges_hz(dial_hz, carrier_hz, gear_id)
    if lo >= 50_100_000.0:
        return True
    return _contained_in_any(lo, hi, HF_AUTO_BEACON_SEGMENTS_HZ)


def in_us_60m_channel(dial_hz: float, carrier_hz: float = 1500.0, gear_id: str = "G1") -> bool:
    """True if full emission fits inside one of the five 2.8 kHz US 60m channels (§ 97.303(h))."""
    lo, hi = rf_edges_hz(dial_hz, carrier_hz, gear_id)
    return any(lo >= (seg_lo - 10.0) and hi <= (seg_hi + 10.0) for seg_lo, seg_hi in US_60M_CHANNELS_HZ)


def in_6m_cw_only_segment(dial_hz: float, carrier_hz: float = 1500.0, gear_id: str = "G1") -> bool:
    """True if emission overlaps the 50.000–50.100 MHz CW-only subband (§ 97.305(c))."""
    lo, hi = rf_edges_hz(dial_hz, carrier_hz, gear_id)
    return _overlaps_any(lo, hi, VHF_6M_CW_ONLY_SEGMENTS_HZ)


def in_hf_data_no_phone_segment(dial_hz: float, carrier_hz: float = 1500.0, gear_id: str = "G1") -> bool:
    """True if emission overlaps any US HF RTTY/data segment where phone is prohibited (§ 97.305(c))."""
    lo, hi = rf_edges_hz(dial_hz, carrier_hz, gear_id)
    return _overlaps_any(lo, hi, HF_DATA_NO_PHONE_SEGMENTS_HZ)


def in_hf_phone_no_data_segment(dial_hz: float, carrier_hz: float = 1500.0, gear_id: str = "G1") -> bool:
    """True if emission overlaps any US HF phone/image-only segment where RTTY/data is prohibited (§ 97.305(c))."""
    lo, hi = rf_edges_hz(dial_hz, carrier_hz, gear_id)
    return _overlaps_any(lo, hi, HF_PHONE_NO_DATA_SEGMENTS_HZ)


@dataclass(frozen=True)
class TxPolicyDecision:
    """Result of evaluating a proposed RF transmission against Part 97 policy."""

    allowed: bool
    reason: str = ""
    force_narrow: bool = False


def evaluate_tx_policy(
    *,
    unattended: bool,
    narrow_locked: bool,
    dial_hz: float | None,
    has_live_cat: bool,
    gear_id: str,
    carrier_hz: float,
    tx_kind: str,  # 'beacon', 'connect', 'conn_ack', 'sack', 'data', 'dgram', 'id', 'disconnect', 'resume'
    stream_id: int | None = None,
    is_interrogation_reply: bool = False,
) -> TxPolicyDecision:
    """Check whether a proposed transmission complies with --narrow-only, --unattended, and § 97.305(c)."""
    narrow = is_narrow_gear(gear_id)

    # 1. Hard --narrow-only lock (applies in both attended and unattended modes)
    if narrow_locked and not narrow:
        return TxPolicyDecision(
            allowed=False,
            reason=f"Wide gear {gear_id} blocked: --narrow-only ceiling is locked (<=500 Hz).",
            force_narrow=True,
        )

    # 2. Emission-type subband separation (§ 97.305(c)): VOICE (phone) vs. RTTY/Data
    is_voice = stream_id is not None and int(stream_id) == int(StreamID.VOICE)
    is_image = stream_id is not None and int(stream_id) == int(StreamID.IMAGE)
    if is_voice:
        if unattended:
            return TxPolicyDecision(
                allowed=False,
                reason="StreamID.VOICE (phone emission) is blocked in --unattended ACDS mode (§ 97.221 / § 97.305(c)).",
            )
        if dial_hz is None or dial_hz <= 0:
            return TxPolicyDecision(
                allowed=False,
                reason=(
                    "StreamID.VOICE (phone emission) blocked: dial frequency is unknown "
                    "(configure CAT or --freq-hz in an authorized phone segment per § 97.305(c))."
                ),
            )
        if in_hf_data_no_phone_segment(dial_hz, carrier_hz, gear_id):
            return TxPolicyDecision(
                allowed=False,
                reason=(
                    f"StreamID.VOICE (phone emission) blocked at {dial_hz / 1e6:.4f} MHz: "
                    "HF RTTY/data segment does not authorize phone (§ 97.305(c))."
                ),
            )
    elif (
        not is_image
        and dial_hz is not None
        and dial_hz > 0
        and in_hf_phone_no_data_segment(dial_hz, carrier_hz, gear_id)
    ):
        return TxPolicyDecision(
            allowed=False,
            reason=(
                f"Data emission ({tx_kind}) blocked at {dial_hz / 1e6:.4f} MHz: "
                "US HF phone/image subband does not authorize RTTY/data emissions (§ 97.305(c))."
            ),
        )

    # 2b. US 6m CW-only segment (50.000–50.100 MHz) & 60m channelized 2.8 kHz enforcement (§ 97.303(h))
    if dial_hz is not None and dial_hz > 0:
        if in_6m_cw_only_segment(dial_hz, carrier_hz, gear_id):
            return TxPolicyDecision(
                allowed=False,
                reason=(
                    f"Emission ({tx_kind}) blocked at {dial_hz / 1e6:.4f} MHz: "
                    "50.000–50.100 MHz is CW-only (§ 97.305(c)); use 50.100–54.000 MHz (e.g. 50.320 MHz)."
                ),
            )
        if 5_300_000.0 <= dial_hz <= 5_410_000.0 and not in_us_60m_channel(dial_hz, carrier_hz, gear_id):
            return TxPolicyDecision(
                allowed=False,
                reason=(
                    f"60m emission ({tx_kind}) blocked at {dial_hz / 1e6:.4f} MHz: "
                    "must stay inside one of the five 2.8 kHz US 60m channels (§ 97.303(h); "
                    "USB dial 5.3305, 5.3465, 5.3570, 5.3715, or 5.4035 MHz)."
                ),
            )

    # 3. Attended / local-control mode: no automatic-control subband lock beyond hard locks above
    if not unattended:
        return TxPolicyDecision(allowed=True)

    # 4. Unattended mode (--unattended): live CAT dial frequency is mandatory!
    if not has_live_cat or dial_hz is None or dial_hz <= 0:
        return TxPolicyDecision(
            allowed=False,
            reason="TX blocked in --unattended mode: live CAT dial frequency is unknown or stale.",
        )

    # 5. Unattended periodic / standalone beacons -> § 97.203(d) (28.200–28.300 MHz only on HF)
    if tx_kind == "beacon":
        if not in_auto_beacon_subband(dial_hz, carrier_hz, gear_id):
            return TxPolicyDecision(
                allowed=False,
                reason=(
                    f"Unattended beacon blocked at {dial_hz / 1e6:.4f} MHz: "
                    "47 CFR § 97.203(d) restricts automatically controlled HF beacons to 28.200–28.300 MHz."
                ),
            )
        return TxPolicyDecision(allowed=True)

    # 6. Inside § 97.221(b) ACDS wide subbands: wide or narrow data permitted
    if in_acds_wide_subband(dial_hz, carrier_hz, gear_id):
        return TxPolicyDecision(allowed=True)

    # 7. Outside § 97.221(b) -> § 97.221(c)(2): <= 500 Hz ONLY, and ONLY in response to interrogation
    if not narrow:
        return TxPolicyDecision(
            allowed=False,
            reason=(
                f"Wide gear {gear_id} blocked at {dial_hz / 1e6:.4f} MHz in --unattended mode: "
                "outside § 97.221(b) ACDS wide subbands, bandwidth is capped at 500 Hz (§ 97.221(c)(2))."
            ),
            force_narrow=True,
        )

    if not in_acds_narrow_subband(dial_hz, carrier_hz, gear_id):
        return TxPolicyDecision(
            allowed=False,
            reason=(
                f"Unattended TX blocked at {dial_hz / 1e6:.4f} MHz: "
                "outside US HF RTTY/data subbands authorized under § 97.221."
            ),
            force_narrow=True,
        )

    # Interrogation-only check outside § 97.221(b): only responses to an interrogating station
    # (inbound-originated session frames, CONN_ACK, SACK, EOT ID) are permitted.
    if not is_interrogation_reply:
        return TxPolicyDecision(
            allowed=False,
            reason=(
                f"Unsolicited unattended TX ({tx_kind}) blocked at {dial_hz / 1e6:.4f} MHz: "
                "outside § 97.221(b), § 97.221(c)(2) permits transmitting only when responding to interrogation."
            ),
            force_narrow=True,
        )

    return TxPolicyDecision(allowed=True, force_narrow=True)
