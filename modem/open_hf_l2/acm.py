"""Closed-Loop Adaptive Coding & Modulation (ACM) controller for open-hf-2800 gears G0..G7.

Maps live receiver SNR/EVM measurements + recent HARQ RV/ACK outcomes to the highest
sustainable gear with asymmetric hysteresis (fast downshift on fades/HARQ failures,
conservative upshift requiring sustained SNR margin to prevent gear-hunting).
"""

from __future__ import annotations

from dataclasses import dataclass


@dataclass(frozen=True)
class GearProfile:
    """Operational ACM thresholds, PHY rates, and burst-aggregation limits for each open-hf-2800 gear."""

    gear_id: str
    narrow_mode: bool
    net_bps: int
    min_snr_db: float  # Target RV0 decode threshold on real HF/SSB channel
    upshift_snr_db: float  # Required EWMA SNR to step UP into this gear (+hysteresis)
    max_chunk_bytes: int  # Target L2 single-subframe payload size (bytes)
    max_subframes: int = 1  # Max independently CRC-32-checked subframes per DATA_BURST (#11, ~3.5-5.5s target)


# Calibrated from Phase 1 Monte Carlo (Watterson + PA) and Phase 2 real IC-7300 -> IC-705 bench!
# Includes 500 Hz N1 (240 bps) between G0 (80 bps) and G1 (600 bps) to bridge the 9x weak-skywave cliff.
GEAR_LADDER: tuple[GearProfile, ...] = (
    GearProfile("G0", True,   80,   -10.0, -99.0,   48, 1),
    GearProfile("N1", True,  240,    -2.8,  -1.3,   96, 1),  # narrow-ladder N1 (+5.0/+6.5 dB) less 7.8 dB
    GearProfile("G1", False, 600,    -2.0,   0.0,  128, 2),
    GearProfile("G2", False, 1800,    4.5,   6.5,  256, 4),
    GearProfile("G3", False, 3600,   10.0,  12.0,  448, 4),
    GearProfile("G4", False, 5400,   14.5,  16.5,  640, 5),
    GearProfile("G5", False, 7500,   18.5,  20.5,  832, 5),
    GearProfile("G6", False, 9000,   21.5,  23.0,  960, 5),
    GearProfile("G7", False, 10500,  24.0,  25.5, 1080, 6),
)
GEAR_INDEX = {g.gear_id: i for i, g in enumerate(GEAR_LADDER)}

# 500 Hz Narrowband ACM ladder (440 Hz 26 dB BW -> §97.221(c)(2) ACDS, POTA/SOTA, crowded-band ops).
# L1 v2 (#10): 24 data + 16 UW (100 ms blocks, 60% efficiency) -> 80 / 240 / 480 / 720 bps PHY burst rate.
# Thresholds are on the narrow 400-baud `est_snr_db` scale (which reads ~7.8 dB higher than 2500 Hz SNR),
# calibrated to the AWGN RV0 100% decode knees (G0 ~2.4 dB, N1 ~5.4 dB, N2 ~10.8 dB, N3 ~14.0 dB).
NARROW_GEAR_LADDER: tuple[GearProfile, ...] = (
    GearProfile("G0", True,  80,  0.0, -99.0,  48, 1),
    GearProfile("N1", True, 240,  5.0,   6.5,  96, 1),
    GearProfile("N2", True, 480, 10.0,  11.5, 160, 2),
    GearProfile("N3", True, 720, 14.0,  15.5, 224, 2),
)
NARROW_GEAR_INDEX = {g.gear_id: i for i, g in enumerate(NARROW_GEAR_LADDER)}
ALL_GEARS_BY_ID: dict[str, GearProfile] = {g.gear_id: g for g in (*GEAR_LADDER, *NARROW_GEAR_LADDER)}


def _effective_acm_snr(snr_db: float, evm_db: float | None, delay_spread_ms: float = 0.0) -> float:
    """Effective SNR combining UW snr_db with a fading-aware post-EQ EVM guard (matches Rust)."""
    eff_snr = float(snr_db)
    if evm_db is not None and evm_db < -1.0:
        evm_margin = 7.5 if float(delay_spread_ms) >= 0.15 else 4.0
        eff_snr = min(eff_snr, -float(evm_db) + evm_margin)
    return eff_snr


def recommend_narrow_gear_for_snr(
    snr_db: float,
    evm_db: float | None = None,
    delay_spread_ms: float = 0.0,
) -> str:
    """Recommend best 500 Hz Narrow gear (G0, N1..N3) for a measured SNR/EVM/delay spread."""
    eff_snr = _effective_acm_snr(snr_db, evm_db, delay_spread_ms)
    best = NARROW_GEAR_LADDER[0].gear_id
    for gp in NARROW_GEAR_LADDER:
        if eff_snr >= gp.upshift_snr_db:
            best = gp.gear_id
    return best


class ACMController:
    """Closed-loop ACM state machine with asymmetric hysteresis and HARQ feedback."""

    def __init__(
        self,
        initial_gear: str = "G2",
        min_gear: str = "G0",
        max_gear: str = "G7",
        allow_narrow_fallback: bool = True,
        narrow_only: bool = False,
        ewma_alpha: float = 0.35,
    ) -> None:
        self.narrow_only = bool(narrow_only)
        self.ladder: tuple[GearProfile, ...] = NARROW_GEAR_LADDER if self.narrow_only else GEAR_LADDER
        self.index_map: dict[str, int] = NARROW_GEAR_INDEX if self.narrow_only else GEAR_INDEX

        if self.narrow_only:
            min_g = min_gear if min_gear in self.index_map else "G0"
            max_g = max_gear if max_gear in self.index_map else "N3"
            init_g = initial_gear if initial_gear in self.index_map else "N1"
            self.min_idx = self.index_map[min_g]
            self.max_idx = self.index_map[max_g]
            self.current_idx = max(self.min_idx, min(self.max_idx, self.index_map[init_g]))
        else:
            g1_i = self.index_map["G1"]
            self.min_idx = self.index_map[min_gear] if allow_narrow_fallback else max(g1_i, self.index_map[min_gear])
            self.max_idx = self.index_map[max_gear]
            self.current_idx = max(self.min_idx, min(self.max_idx, self.index_map[initial_gear]))
        self.ewma_alpha = float(ewma_alpha)
        self.snr_ewma_db: float | None = None
        self.evm_ewma_db: float | None = None
        self.consecutive_rv0_acks: int = 0
        self.consecutive_failures: int = 0

    @property
    def current_gear(self) -> GearProfile:
        return self.ladder[self.current_idx]

    def reset_to(self, gear_id: str) -> None:
        if gear_id in self.index_map:
            self.current_idx = max(self.min_idx, min(self.max_idx, self.index_map[gear_id]))
        self.snr_ewma_db = None
        self.evm_ewma_db = None
        self.consecutive_rv0_acks = 0
        self.consecutive_failures = 0

    def recommend_gear_for_snr(
        self,
        snr_db: float,
        evm_db: float | None = None,
        delay_spread_ms: float = 0.0,
        doppler_coherence: float = 1.0,
    ) -> str:
        """Compute receiver-side recommended TX gear given SNR, EVM, delay spread, and Doppler coherence."""
        eff_snr = _effective_acm_snr(snr_db, evm_db, delay_spread_ms)
        best = self.min_idx
        for idx in range(self.min_idx, self.max_idx + 1):
            if eff_snr >= self.ladder[idx].upshift_snr_db:
                best = idx
        if not self.narrow_only and float(snr_db) >= 8.0 and float(doppler_coherence) > 0.0:
            coh = float(doppler_coherence)
            if coh < 0.85:
                dop_cap = self.index_map.get("G2", self.max_idx)
            elif coh < 0.935:
                dop_cap = self.index_map.get("G3", self.max_idx)
            else:
                dop_cap = self.max_idx
            best = min(best, max(self.min_idx, min(self.max_idx, dop_cap)))
        return self.ladder[best].gear_id

    def _loss_rungs(self) -> list[int]:
        """Ladder indices a run of lost bursts steps down through (wide ladder: all but the N1 bridge).

        Matches Rust `AcmController::loss_rungs`.
        """
        hi = max(self.max_idx, self.min_idx)
        return [
            i
            for i in range(self.min_idx, hi + 1)
            if self.narrow_only or self.ladder[i].gear_id != "N1" or i == self.min_idx
        ]

    def update_from_feedback(
        self,
        rx_snr_db: float | None = None,
        rx_evm_db: float | None = None,
        peer_recommended_gear: str | None = None,
        acked: bool = True,
        rv_used: int = 0,
    ) -> str:
        """Update local TX gear from peer SACK/NACK telemetry and HARQ outcome."""
        is_initial_feedback = self.snr_ewma_db is None
        if rx_snr_db is not None:
            snr_f = float(rx_snr_db)
            if self.snr_ewma_db is None:
                self.snr_ewma_db = snr_f
            else:
                alpha = 0.65 if (acked and rv_used == 0 and snr_f >= self.snr_ewma_db + 6.0) else self.ewma_alpha
                self.snr_ewma_db = (1.0 - alpha) * self.snr_ewma_db + alpha * snr_f
        if rx_evm_db is not None and rx_evm_db < 0.0:
            if self.evm_ewma_db is None:
                self.evm_ewma_db = float(rx_evm_db)
            else:
                self.evm_ewma_db = (1.0 - self.ewma_alpha) * self.evm_ewma_db + self.ewma_alpha * float(rx_evm_db)

        if not acked:
            self.consecutive_rv0_acks = 0
            self.consecutive_failures += 1
            # Aggressive fade downshift so sudden deep fades (e.g. G7 -> -5 dB) reach rugged G1/G0
            # survival gears before the dead-peer watchdog fires!
            # Step down over the loss rungs (on the wide ladder these skip the N1 bridge, so a lost
            # burst at G2 lands on G1, not narrow N1): 1st failure 1 rung (2 from 3+ above the floor),
            # 2nd failure to at most the survival rung above the floor (G1), 3rd to the floor (G0).
            rungs = self._loss_rungs()
            below = [k for k, i in enumerate(rungs) if i <= self.current_idx]
            k = below[-1] if below else 0
            if rungs[k] != self.current_idx:
                new_k = k  # between rungs (wide-ladder N1): the next rung down
            elif self.consecutive_failures == 1:
                new_k = max(0, k - (2 if k >= 3 else 1))
            elif self.consecutive_failures == 2 and k > 1:
                new_k = min(k - 1, 1)
            else:
                new_k = 0
            self.current_idx = rungs[new_k]
            return self.current_gear.gear_id

        self.consecutive_failures = 0
        if rv_used >= 2:
            # Needed RV2/RV3 repair: step down 1 gear immediately to avoid constant HARQ overhead
            self.consecutive_rv0_acks = 0
            self.current_idx = max(self.min_idx, self.current_idx - 1)
            return self.current_gear.gear_id

        if rv_used == 1:
            # Needed 1 IR repair: hold gear steady, reset upshift streak
            self.consecutive_rv0_acks = 0
            return self.current_gear.gear_id

        # Clean RV0 first-shot ACK!
        self.consecutive_rv0_acks += 1

        # Determine target index from peer recommendation or local SNR EWMA
        target_idx = self.current_idx
        if peer_recommended_gear is not None and peer_recommended_gear in self.index_map:
            target_idx = self.index_map[peer_recommended_gear]
        elif self.snr_ewma_db is not None:
            target_idx = self.index_map[self.recommend_gear_for_snr(self.snr_ewma_db, self.evm_ewma_db)]

        target_idx = max(self.min_idx, min(self.max_idx, target_idx))

        if target_idx < self.current_idx:
            # Always obey initial CONN_ACK feedback (unproven default gear), deep drops (>= 2 gears),
            # or smoothed SNR below current gear's hysteresis floor (`min_snr_db`). A 1-gear dip inside
            # `[min_snr_db, upshift_snr_db)` on a subsequent clean RV0 ACK holds steady.
            deep_drop = (self.current_idx - target_idx) >= 2
            below_floor = self.snr_ewma_db is None or self.snr_ewma_db < self.ladder[self.current_idx].min_snr_db
            if is_initial_feedback or deep_drop or below_floor:
                self.current_idx = target_idx
            self.consecutive_rv0_acks = 0
        elif target_idx > self.current_idx:
            survival_floor = (
                (self.current_idx == 0)
                if self.narrow_only
                else (self.ladder[self.current_idx].gear_id in ("G0", "N1", "G1"))
            )
            fast_survival_escape = (
                survival_floor
                and self.consecutive_rv0_acks == 1
                and (target_idx - self.current_idx) >= 2
                and rx_snr_db is not None
                and self.current_idx + 1 < len(self.ladder)
                and float(rx_snr_db) >= self.ladder[self.current_idx + 1].upshift_snr_db + 3.0
            )
            if fast_survival_escape:
                self.current_idx = min(target_idx, self.current_idx + 1)
                self.consecutive_rv0_acks = 0
            elif self.consecutive_rv0_acks >= 2:
                # Step up conservatively (at most 1 gear per 2 clean RV0 ACKs, or +2 if strong SNR headroom >= +2 dB above +2 gear)
                step = 2 if (target_idx - self.current_idx >= 2 and self.snr_ewma_db is not None and self.current_idx + 2 < len(self.ladder) and self.snr_ewma_db >= self.ladder[self.current_idx + 2].upshift_snr_db + 2.0) else 1
                self.current_idx = min(target_idx, self.current_idx + step)
                self.consecutive_rv0_acks = 0

        return self.current_gear.gear_id
