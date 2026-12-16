"""End-to-end blind TX/RX UW-SC-FDE bench loopback modem (48 kHz USB-DATA WAV & .cf32 I/Q)."""

from __future__ import annotations

from dataclasses import dataclass
import math
from pathlib import Path
import sys
import numpy as np

_REPO_ROOT = Path(__file__).resolve().parents[2]
_SIM_DIR = _REPO_ROOT / "sim"
if str(_SIM_DIR) not in sys.path:
    sys.path.insert(0, str(_SIM_DIR))

from open_hf_sim.blanker import apply_qrn_blanker
from open_hf_sim.config import BlankerConfig, GearSpec, SimConfig
from open_hf_sim.constellations import demap_hard, demap_llr, get_constellation, map_bits, soft_symbols_from_llrs
from open_hf_sim.fec import get_ldpc_code
from open_hf_sim.filters import SpectralMetrics, measure_spectrum_and_acpr, rrc_upsample_filter
from open_hf_sim.l1_tables import IR_EXT_BITS, INTERLEAVER_TAG_HEADER, closed_form_interleaver, lfsr_filler_bits
from open_hf_sim.pa import measure_papr
from open_hf_sim.waveforms.uw_sc_fde import UWSCFDEWaveform, _uw_toeplitz_matrix, zadoff_chu_sequence

from .audio_io import (
    AUDIO_FS_HZ,
    BASEBAND_FS_HZ,
    USB_CARRIER_HZ,
    baseband_to_usb_audio,
    resample_fractional_sro,
    usb_audio_to_baseband,
)
from .framing import (
    BeaconInfo,
    BurstHeader,
    bits_to_bytes,
    bytes_to_bits,
    pack_header,
    pack_payload_with_crc32,
    unpack_header,
    unpack_payload_with_crc32,
)
from .sync import (
    SyncAcquisition,
    TrackingEstimate,
    _fast_matched_filter_bb,
    acquire_preamble,
    get_preamble_symbols,
    refine_earliest_path_from_uws,
    track_fine_cfo_and_sro_from_uws,
)


@dataclass
class TxResult:
    """Transmitted burst baseband & 48 kHz USB audio artifacts + spectral compliance metrics."""

    header: BurstHeader
    baseband_iq: np.ndarray  # Complex128 at 19.2 kHz (unit steady-state RMS)
    usb_audio: np.ndarray  # Float64 mono at 48 kHz centered at 1500 Hz
    fs_bb: float
    fs_audio: float
    duration_sec: float
    papr_999_db: float
    spectrum: SpectralMetrics


@dataclass
class RxResult:
    """Blind receiver output with full link & bench RF diagnostics."""

    detected: bool
    header_ok: bool
    payload_ok: bool
    header: BurstHeader | None
    payload: bytes
    sync: SyncAcquisition
    tracking: TrackingEstimate | None
    total_cfo_hz: float
    sro_ppm: float
    est_snr_db: float
    evm_db: float
    blanked_fraction: float
    eq_symbols: np.ndarray  # Equalized payload constellation points for plotting
    ch_freqs_hz: np.ndarray  # Baseband frequency grid of estimated H(f)
    ch_H_mean: np.ndarray  # Mean estimated H(f) across payload blocks (captures SSB filter + multipath!)
    rx_spectrum: SpectralMetrics
    hum_freq_hz: float = 0.0  # Detected mains fundamental (50 or 60 Hz) if blind UW hum cancellation fired
    hum_gain_db: float = 0.0  # UW residual reduction (dB) from blind multiplicative hum cancellation


def _deterministic_interleaver(n_bits: int, tag: int = 0) -> tuple[np.ndarray, np.ndarray]:
    """Closed-form integer coprime affine interleaver (L1 Wire v2, Issue #9: zero RNG)."""
    return closed_form_interleaver(n_bits, tag=tag)


def expected_payload_blocks(gear: GearSpec, payload_len: int, rv: int, n_data: int) -> int:
    """Number of payload blocks the encoder emits for (gear, payload_len, rv) at n_data symbols/block."""
    ldpc = get_ldpc_code(gear.code_rate)
    n_cw = max(1, int(math.ceil(((int(payload_len) + 4) * 8) / float(ldpc.k_bits))))
    bits_per_cw = ldpc.n_bits if rv in (0, 3) else IR_EXT_BITS
    m = get_constellation(gear.modulation).bits_per_symbol
    syms = int(math.ceil(n_cw * bits_per_cw / float(m)))
    return max(1, int(math.ceil(syms / float(n_data))))


def header_is_consistent(hdr: BurstHeader, gear: GearSpec | None, rx_narrow: bool, n_data: int) -> bool:
    """Reject CRC-valid but self-inconsistent payload headers (gear/mode mismatch, or n_payload_blocks
    disagreeing with payload_len), which would otherwise index past the equalized LLR buffer."""
    if hdr.is_beacon or hdr.n_payload_blocks == 0:
        return True
    if gear is None or not 0 <= int(hdr.rv) <= 3:
        return False
    if bool(gear.narrow_mode) != bool(rx_narrow) or bool(hdr.narrow_mode) != bool(rx_narrow):
        return False
    return int(hdr.n_payload_blocks) == expected_payload_blocks(gear, hdr.payload_len, int(hdr.rv), n_data)


def _sample_symbols_fractional(
    mf_bb: np.ndarray,
    start_sample: float,
    n_symbols: int,
    sps: int,
) -> np.ndarray:
    """Sample matched-filtered 19.2 kHz baseband at exact fractional symbol instants via linear/cubic interp."""
    t = start_sample + np.arange(n_symbols, dtype=np.float64) * float(sps)
    k0 = np.floor(t).astype(np.int64)
    frac = t - k0
    n = len(mf_bb)
    # 4-point cubic Catmull-Rom interpolation for accurate sub-sample phase extraction
    km1 = np.clip(k0 - 1, 0, n - 1)
    k0c = np.clip(k0, 0, n - 1)
    kp1 = np.clip(k0 + 1, 0, n - 1)
    kp2 = np.clip(k0 + 2, 0, n - 1)

    p0 = mf_bb[km1]
    p1 = mf_bb[k0c]
    p2 = mf_bb[kp1]
    p3 = mf_bb[kp2]
    f = frac
    f2 = f * f
    f3 = f2 * f
    return 0.5 * (
        (2.0 * p1)
        + (-p0 + p2) * f
        + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * f2
        + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * f3
    )


class BenchModem:
    """Self-synchronizing UW-SC-FDE TX/RX bench loopback modem."""

    RRC_SPAN_SYM = 24
    ZC_ROOT = 5

    def __init__(self, sim_cfg: SimConfig | None = None) -> None:
        self.sim_cfg = sim_cfg or SimConfig()
        self.wf = UWSCFDEWaveform(self.sim_cfg)
        self.gears = {g.gear_id: g for g in self.wf.all_gears()}

    def _mode_geom(self, narrow_mode: bool) -> tuple[float, float, int, int, int, int, int, int]:
        """Return (baud, alpha, sps, n_data, n_uw, hdr_blocks, l_pre, l_post).

        - Narrow mode (L1 v2, #10): 400 Bd, n_data=24, n_uw=16 (100 ms/block, hdr_blocks=24),
          l_pre=2, l_post=3 (6 taps = -5.0..+7.5 ms, 5 DOF in UW noise estimation).
        - Wide mode: 2400 Bd, n_data=96, n_uw=32 (53.3 ms/block, hdr_blocks=6),
          l_pre=3, l_post=11 (15 taps, 18 ISI-free UW obs for DSP SSB pre-ringing + 4.58 ms multipath).
        """
        if narrow_mode:
            baud, alpha, n_data, n_uw, hdr_blk, l_pre, l_post = 400.0, 0.18, 24, 16, 24, 2, 3
        else:
            baud, alpha, n_data, n_uw, hdr_blk, l_pre, l_post = 2400.0, 0.15, 96, 32, 6, 3, 11
        sps = int(round(self.sim_cfg.fs_hz / baud))
        return baud, alpha, sps, n_data, n_uw, hdr_blk, l_pre, l_post

    def encode_burst(
        self,
        payload: bytes,
        gear_id: str = "G4",
        callsign: str = "NT7S",
        seq_num: int = 0,
        carrier_hz: float = USB_CARRIER_HZ,
        peak_dbfs: float = -1.5,
    ) -> TxResult:
        """Encode arbitrary payload bytes into a complete self-syncing UW-SC-FDE burst (L1 Wire v2)."""
        gear = self.gears[gear_id.upper()]
        narrow = gear.narrow_mode
        baud, alpha, sps, n_data, n_uw, hdr_blk, _, _ = self._mode_geom(narrow)
        const_hdr = get_constellation("pi2_bpsk")
        ldpc_hdr = get_ldpc_code("1/4")
        const_pay = get_constellation(gear.modulation)
        ldpc_pay = get_ldpc_code(gear.code_rate)

        # 1. Pack payload + CRC-32 into integer number of QC-LDPC codewords & payload blocks
        pay_crc = pack_payload_with_crc32(payload)
        pay_info_bits = bytes_to_bits(pay_crc)
        n_cw_pay = max(1, int(math.ceil(len(pay_info_bits) / float(ldpc_pay.k_bits))))
        pad_info = n_cw_pay * ldpc_pay.k_bits - len(pay_info_bits)
        if pad_info > 0:
            pay_info_bits = np.concatenate([pay_info_bits, np.zeros(pad_info, dtype=np.uint8)])

        pay_coded = ldpc_pay.encode(pay_info_bits.reshape(n_cw_pay, ldpc_pay.k_bits)).reshape(-1)
        total_coded_bits = len(pay_coded)
        m_pay = const_pay.bits_per_symbol
        syms_needed = int(math.ceil(total_coded_bits / float(m_pay)))
        n_pay_blocks = max(1, int(math.ceil(syms_needed / float(n_data))))
        if n_pay_blocks > 255:
            raise ValueError(
                f"Payload ({len(payload)} B) requires {n_pay_blocks} blocks in {gear.gear_id} (header max is 255); "
                "split chunk to fit gear.max_chunk_bytes."
            )
        slot_bits = n_pay_blocks * n_data * m_pay

        perm_pay, _ = _deterministic_interleaver(total_coded_bits, tag=1)  # RV0 tag = 1
        pay_interleaved = pay_coded[perm_pay]
        if slot_bits > total_coded_bits:
            filler = lfsr_filler_bits(slot_bits - total_coded_bits, rv=0)
            pay_tx_bits = np.concatenate([pay_interleaved, filler])
        else:
            pay_tx_bits = pay_interleaved
        pay_syms = map_bits(pay_tx_bits, const_pay)

        # 2. Pack rugged 18-byte (144-bit) L1 v2 header (R=1/4 QC-LDPC + CRC-24Q + § 97.119 callsign)
        hdr = BurstHeader(
            gear_id=gear.gear_id,
            narrow_mode=narrow,
            n_payload_blocks=n_pay_blocks,
            payload_len=len(payload),
            callsign=callsign,
            seq_num=seq_num,
        )
        hdr_bits = bytes_to_bits(pack_header(hdr))
        assert len(hdr_bits) == ldpc_hdr.k_bits == 144
        hdr_coded = ldpc_hdr.encode(hdr_bits)  # 576 bits
        perm_hdr, _ = _deterministic_interleaver(len(hdr_coded), tag=INTERLEAVER_TAG_HEADER)
        hdr_syms = map_bits(hdr_coded[perm_hdr], const_hdr)
        assert len(hdr_syms) == hdr_blk * n_data

        # 3. Assemble full symbol stream:
        #    [Async ZC Preamble (256)] + [UW] + [Header Blocks w/ UWs] + [Payload Blocks w/ UWs]
        pre = get_preamble_symbols(narrow)
        uw = zadoff_chu_sequence(n_uw, root=self.ZC_ROOT)
        all_data = np.concatenate([hdr_syms, pay_syms])
        n_total_blocks = hdr_blk + n_pay_blocks
        blocks = all_data.reshape(n_total_blocks, n_data)
        uw_rep = np.broadcast_to(uw[None, :], (n_total_blocks, n_uw))
        framed = np.concatenate([uw, np.concatenate([blocks, uw_rep], axis=1).reshape(-1)])
        stream = np.concatenate([pre, framed])

        # 4. RRC pulse-shaping at 19.2 kHz baseband -> unit steady-state RMS
        tx_bb = rrc_upsample_filter(stream, sps=sps, alpha=alpha, span_symbols=self.RRC_SPAN_SYM)
        trim = self.RRC_SPAN_SYM * sps
        steady = tx_bb[trim:-trim]
        rms = math.sqrt(float(np.mean(steady.real ** 2 + steady.imag ** 2)))
        tx_bb = tx_bb / max(rms, 1e-12)

        papr_999, _ = measure_papr(tx_bb[trim:-trim])
        mask_bw = 500.0 if narrow else self.sim_cfg.mask_bw_hz
        spec = measure_spectrum_and_acpr(tx_bb[trim:-trim], fs_hz=self.sim_cfg.fs_hz, mask_bw_hz=mask_bw)
        usb_audio = baseband_to_usb_audio(
            tx_bb,
            fs_bb=self.sim_cfg.fs_hz,
            fs_audio=AUDIO_FS_HZ,
            carrier_hz=carrier_hz,
            peak_dbfs=peak_dbfs,
        )

        return TxResult(
            header=hdr,
            baseband_iq=tx_bb,
            usb_audio=usb_audio,
            fs_bb=self.sim_cfg.fs_hz,
            fs_audio=AUDIO_FS_HZ,
            duration_sec=len(tx_bb) / self.sim_cfg.fs_hz,
            papr_999_db=papr_999,
            spectrum=spec,
        )

    def encode_beacon(
        self,
        callsign: str = "NT7S",
        grid: str = "CN85kc",
        pwr_dbm: int = 37,
        caps: int = 0,
        seq_num: int = 0,
        narrow_mode: bool = True,
        carrier_hz: float = USB_CARRIER_HZ,
        peak_dbfs: float = -1.5,
    ) -> TxResult:
        """Encode a Header-Only Micro-Beacon (n_payload_blocks=0: 3.04 s Narrow R=1/4 / 0.44 s Wide)."""
        baud, alpha, sps, n_data, n_uw, hdr_blk, _, _ = self._mode_geom(narrow_mode)
        const_hdr = get_constellation("pi2_bpsk")
        ldpc_hdr = get_ldpc_code("1/4")

        binfo = BeaconInfo(grid=grid, pwr_dbm=pwr_dbm, caps=caps, beacon_seq=seq_num & 0xFF)
        hdr = BurstHeader(
            gear_id="G0" if narrow_mode else "G1",
            narrow_mode=narrow_mode,
            n_payload_blocks=0,
            payload_len=0,
            callsign=callsign,
            seq_num=binfo.beacon_seq,
            rv=0,
            is_beacon=True,
            beacon=binfo,
        )
        hdr_bits = bytes_to_bits(pack_header(hdr))
        hdr_coded = ldpc_hdr.encode(hdr_bits)
        perm_hdr, _ = _deterministic_interleaver(len(hdr_coded), tag=INTERLEAVER_TAG_HEADER)
        hdr_syms = map_bits(hdr_coded[perm_hdr], const_hdr)

        pre = get_preamble_symbols(narrow_mode)
        uw = zadoff_chu_sequence(n_uw, root=self.ZC_ROOT)
        blocks = hdr_syms.reshape(hdr_blk, n_data)
        uw_rep = np.broadcast_to(uw[None, :], (hdr_blk, n_uw))
        framed = np.concatenate([uw, np.concatenate([blocks, uw_rep], axis=1).reshape(-1)])
        stream = np.concatenate([pre, framed])

        tx_bb = rrc_upsample_filter(stream, sps=sps, alpha=alpha, span_symbols=self.RRC_SPAN_SYM)
        trim = self.RRC_SPAN_SYM * sps
        steady = tx_bb[trim:-trim]
        rms = math.sqrt(float(np.mean(steady.real ** 2 + steady.imag ** 2)))
        tx_bb = tx_bb / max(rms, 1e-12)

        papr_999, _ = measure_papr(tx_bb[trim:-trim])
        mask_bw = 500.0 if narrow_mode else self.sim_cfg.mask_bw_hz
        spec = measure_spectrum_and_acpr(tx_bb[trim:-trim], fs_hz=self.sim_cfg.fs_hz, mask_bw_hz=mask_bw)
        usb_audio = baseband_to_usb_audio(
            tx_bb,
            fs_bb=self.sim_cfg.fs_hz,
            fs_audio=AUDIO_FS_HZ,
            carrier_hz=carrier_hz,
            peak_dbfs=peak_dbfs,
        )
        return TxResult(
            header=hdr,
            baseband_iq=tx_bb,
            usb_audio=usb_audio,
            fs_bb=self.sim_cfg.fs_hz,
            fs_audio=AUDIO_FS_HZ,
            duration_sec=len(tx_bb) / self.sim_cfg.fs_hz,
            papr_999_db=papr_999,
            spectrum=spec,
        )

    def measure_uw_channel_metrics(
        self,
        rx_syms: np.ndarray,
        n_blocks: int,
        n_data: int,
        n_uw: int,
        l_pre: int,
        l_post: int,
        baud: float,
    ) -> tuple[float, float]:
        """Compute (rms_delay_spread_ms, doppler_coherence) from UW CIR taps for propagation reporting."""
        n_block = n_data + n_uw
        if n_blocks < 1 or len(rx_syms) < n_uw + n_blocks * n_block:
            return 0.0, 0.0
        U, n_start = _uw_toeplitz_matrix(n_uw, l_pre, l_post, root=self.ZC_ROOT)
        n_obs, n_taps = U.shape
        Uh = U.conj().T
        pinv_ls = np.linalg.solve(Uh @ U + 1e-4 * np.eye(n_taps, dtype=np.complex128), Uh)

        h_arr = np.empty((n_blocks + 1, n_taps), dtype=np.complex128)
        resid_pwrs: list[float] = []
        for k in range(n_blocks + 1):
            off = k * n_block
            y_obs = rx_syms[off + n_start : off + n_start + n_obs]
            hk = pinv_ls @ y_obs
            h_arr[k] = hk
            res = y_obs - U @ hk
            dof = max(n_obs - n_taps, 1)
            resid_pwrs.append(float(np.sum(res.real ** 2 + res.imag ** 2)) / float(dof))

        est_noise_var = max(float(np.median(resid_pwrs)), 1e-8)

        # Average power delay profile (thresholded against noise floor so AWGN reports ~0.0 ms)
        pdp = np.mean(h_arr.real ** 2 + h_arr.imag ** 2, axis=0)
        p_max = float(np.max(pdp))
        thresh = max(0.05 * p_max, 3.0 * est_noise_var / float(max(n_obs, 1)))
        active = pdp >= thresh
        if not np.any(active) and n_taps > 0:
            active[int(np.argmax(pdp))] = True

        # Active-tap LS-noise-debiased adjacent-UW temporal coherence (matches ohf-phy::equalizer)
        if n_blocks >= 2:
            h_act = h_arr[:, active]
            num_mean = float(np.abs(np.sum(np.conj(h_act[:-1]) * h_act[1:]))) / float(n_blocks)
            p_tot = 0.5 * float(
                np.mean(
                    np.sum(h_act[:-1].real ** 2 + h_act[:-1].imag ** 2, axis=1)
                    + np.sum(h_act[1:].real ** 2 + h_act[1:].imag ** 2, axis=1)
                )
            )
            p_sub = pinv_ls[active, :]
            tr_active = float(np.sum(p_sub.real ** 2 + p_sub.imag ** 2))
            den_deb = max(p_tot - est_noise_var * tr_active, 0.15 * p_tot, 1e-12)
            coh = float(np.clip(num_mean / den_deb, 0.0, 1.0))
        else:
            coh = 1.0

        p_clean = np.where(pdp >= thresh, pdp, 0.0)
        p_sum = float(np.sum(p_clean))
        if p_sum <= 1e-12:
            return 0.0, coh
        lags_ms = (np.arange(-l_pre, l_post + 1, dtype=np.float64) / float(baud)) * 1000.0
        tau_mean = float(np.sum(p_clean * lags_ms)) / p_sum
        tau_var = float(np.sum(p_clean * ((lags_ms - tau_mean) ** 2))) / p_sum
        return float(math.sqrt(max(tau_var, 0.0))), coh

    def _cancel_uw_mains_hum(
        self,
        rx_syms: np.ndarray,
        n_blocks: int,
        n_data: int,
        n_uw: int,
        l_pre: int,
        l_post: int,
        baud: float,
    ) -> tuple[np.ndarray, float, float]:
        """Blindly detect and cancel multiplicative 50/60 Hz mains PSU hum (AM+PM ripple) using ONLY the UWs.

        On real bench/shack linear 13.8 V supplies or LO/PA rails, full-wave rectifier ripple
        (100/120 Hz + harmonics) can induce 3-5 deg PM + 1% AM sidebands (-27 dBc), which is
        harmless to QPSK/16-APSK but pushes dense 128-APSK outer rings across decision boundaries.
        Uses strictly the known ISI-free UW samples with an F-test gate (F >= 8.0, coh >= 0.94,
        >= 0.8 dB UW residual reduction) so it never fires on clean AWGN or fast Watterson fading.
        """
        n_block = n_data + n_uw
        if n_blocks < 4 or len(rx_syms) < n_uw + n_blocks * n_block:
            return rx_syms, 0.0, 0.0

        U, n_start = _uw_toeplitz_matrix(n_uw, l_pre, l_post, root=self.ZC_ROOT)
        n_obs, n_taps = U.shape
        Uh = U.conj().T
        pinv_ls = np.linalg.solve(Uh @ U + 1e-4 * np.eye(n_taps, dtype=np.complex128), Uh)

        obs_list: list[np.ndarray] = []
        t_list: list[np.ndarray] = []
        h_arr = np.empty((n_blocks + 1, n_taps), dtype=np.complex128)
        for k in range(n_blocks + 1):
            off = k * n_block
            y_k = rx_syms[off + n_start : off + n_start + n_obs]
            h_arr[k] = pinv_ls @ y_k
            obs_list.append(y_k)
            t_list.append((off + n_start + np.arange(n_obs, dtype=np.float64)) / baud)

        num_c = float(np.abs(np.sum(np.conj(h_arr[:-1]) * h_arr[1:])))
        den_c = max(float(np.sum(np.abs(h_arr[:-1]) * np.abs(h_arr[1:]))), 1e-12)
        coh = num_c / den_c
        if coh < 0.94:
            return rx_syms, 0.0, 0.0

        y_all = np.concatenate(obs_list)
        t_all = np.concatenate(t_list)
        h_mean = np.mean(h_arr, axis=0)
        yhat_all = np.tile(U @ h_mean, n_blocks + 1)
        resid0 = y_all - yhat_all
        y_norm = max(float(np.vdot(yhat_all, yhat_all).real), 1e-12)

        # Search 60 Hz (Americas) and 50 Hz (Europe/Asia) mains fundamentals (+-0.4 Hz) via 2x full-wave line
        best_f0 = 60.0
        best_score = -1.0
        for f_nom in (60.0, 50.0):
            if 2.0 * (f_nom + 0.4) >= 0.45 * baud:
                continue
            for f0 in np.linspace(f_nom - 0.4, f_nom + 0.4, 33):
                e_p = yhat_all * np.exp(+2j * np.pi * 2.0 * f0 * t_all)
                e_m = yhat_all * np.exp(-2j * np.pi * 2.0 * f0 * t_all)
                score = (abs(np.vdot(e_p, resid0)) ** 2 + abs(np.vdot(e_m, resid0)) ** 2) / y_norm
                if score > best_score:
                    best_score = score
                    best_f0 = float(f0)

        if best_score < 0.0:
            return rx_syms, 0.0, 0.0

        harm_freqs = [m * best_f0 for m in (-4, -3, -2, -1, 1, 2, 3, 4) if abs(m * best_f0) < 0.45 * baud]
        n_h = len(harm_freqs)
        if n_h == 0 or len(y_all) < 4 * (n_taps + n_h):
            return rx_syms, 0.0, 0.0

        # Alternating LS jointly refines static CIR and multiplicative hum harmonics on UW samples only
        g_uw = np.ones_like(y_all)
        c_hum = np.zeros(n_h, dtype=np.complex128)
        for _ in range(3):
            y_corr = (y_all / g_uw).reshape(n_blocks + 1, n_obs)
            h_mean = pinv_ls @ np.mean(y_corr, axis=0)
            yhat_all = np.tile(U @ h_mean, n_blocks + 1)
            r_now = y_all - yhat_all
            B = np.column_stack([yhat_all * np.exp(2j * np.pi * fh * t_all) for fh in harm_freqs])
            c_hum, _, _, _ = np.linalg.lstsq(B, r_now, rcond=None)
            g_uw = 1.0 + sum(ch * np.exp(2j * np.pi * fh * t_all) for ch, fh in zip(c_hum, harm_freqs))

        p_before = float(np.sum(resid0.real ** 2 + resid0.imag ** 2))
        r_after = y_all - g_uw * yhat_all
        p_after = float(np.sum(r_after.real ** 2 + r_after.imag ** 2))
        dof_den = max(len(y_all) - n_taps - n_h, 1)
        f_stat = ((p_before - p_after) / float(n_h)) / max(p_after / float(dof_den), 1e-12)
        gain_db = 10.0 * math.log10(max(p_before, 1e-12) / max(p_after, 1e-12))

        max_mod = float(np.max(np.abs(g_uw - 1.0)))
        if f_stat < 8.0 or gain_db < 0.8 or max_mod > 0.35:
            return rx_syms, 0.0, 0.0

        t_full = np.arange(len(rx_syms), dtype=np.float64) / baud
        g_full = np.ones(len(rx_syms), dtype=np.complex128)
        for ch, fh in zip(c_hum, harm_freqs):
            g_full += ch * np.exp(2j * np.pi * fh * t_full)
        return rx_syms / g_full, best_f0, gain_db

    def _suppress_narrowband_qrm(
        self,
        rx_syms: np.ndarray,
        narrow_mode: bool = False,
    ) -> tuple[np.ndarray, int]:
        """Spectral-outlier-gated narrowband CW/carrier QRM notcher for wide 2400-baud streams (matches Rust).

        Can falsely fire on low-entropy payloads (no TX scrambler); `HARQPhyModem.decode_harq_baseband`
        retries un-notched whenever a notched decode fails.
        """
        n_fft = 128
        hop = 64
        global_ratio_thresh = 5.0
        local_ratio_thresh = 4.0
        pole_r = 0.86
        max_notches = 2

        if narrow_mode or len(rx_syms) < n_fft * 4:
            return rx_syms, 0

        hann = 0.5 * (1.0 - np.cos(2.0 * np.pi * np.arange(n_fft, dtype=np.float64) / float(n_fft)))
        cur = np.array(rx_syms, dtype=np.complex128, copy=True)
        notches = 0

        for _ in range(max_notches):
            psd = np.zeros(n_fft, dtype=np.float64)
            n_seg = 0
            for off in range(0, len(cur) - n_fft + 1, hop):
                spec = np.fft.fft(cur[off : off + n_fft] * hann)
                psd += spec.real ** 2 + spec.imag ** 2
                n_seg += 1
            if n_seg == 0:
                break

            global_med = max(float(np.median(psd)), 1e-18)
            best_bin = 0
            best_local = 0.0
            offsets = np.array([-3, -2, 2, 3], dtype=np.int64)
            for b in range(n_fft):
                if float(psd[b]) / global_med < global_ratio_thresh:
                    continue
                collar = psd[(b + offsets) % n_fft]
                l_med = max(float(np.median(collar)), 1e-18)
                l_ratio = float(psd[b]) / l_med
                if l_ratio > best_local:
                    best_local = l_ratio
                    best_bin = b
            if best_local < local_ratio_thresh:
                break

            ym = math.log(max(float(psd[(best_bin - 1) % n_fft]), 1e-30))
            y0 = math.log(max(float(psd[best_bin]), 1e-30))
            yp = math.log(max(float(psd[(best_bin + 1) % n_fft]), 1e-30))
            denom = ym - 2.0 * y0 + yp
            delta = max(-0.5, min(0.5, 0.5 * (ym - yp) / denom)) if abs(denom) > 1e-12 else 0.0
            omega0 = 2.0 * math.pi * ((best_bin + delta) / float(n_fft))
            z0 = complex(math.cos(omega0), math.sin(omega0))
            p0 = z0 * pole_r
            gain = 0.5 * (1.0 + pole_r)

            x_prev = 0j
            y_prev = 0j
            for i in range(len(cur)):
                x_cur = complex(cur[i])
                y_cur = (x_cur - z0 * x_prev) * gain + p0 * y_prev
                x_prev = x_cur
                y_prev = y_cur
                cur[i] = y_cur
            notches += 1

        return cur, notches

    def _estimate_uw_cirs(
        self,
        rx_syms: np.ndarray,
        n_blocks: int,
        n_data: int,
        n_uw: int,
        l_pre: int,
        l_post: int,
    ) -> tuple[np.ndarray, np.ndarray, float, float, float, int, int]:
        """Blind 2-pass LMMSE CIR estimation at each UW + coherence and noise-variance measurement."""
        n_block = n_data + n_uw
        U, n_start = _uw_toeplitz_matrix(n_uw, l_pre, l_post, root=self.ZC_ROOT)
        n_obs, n_taps = U.shape
        Uh = U.conj().T

        pinv_ls = np.linalg.solve(Uh @ U + 1e-4 * np.eye(n_taps, dtype=np.complex128), Uh)
        resid_pwrs: list[float] = []
        sig_pwrs: list[float] = []
        pdp = np.zeros(n_taps, dtype=np.float64)
        dof = max(n_obs - n_taps, 1)
        for k in range(n_blocks + 1):
            off = k * n_block
            y_obs = rx_syms[off + n_start : off + n_start + n_obs]
            hk = pinv_ls @ y_obs
            res = y_obs - U @ hk
            resid_pwrs.append(float(np.sum(res.real ** 2 + res.imag ** 2)) / float(dof))
            hk_p = hk.real ** 2 + hk.imag ** 2
            sig_pwrs.append(float(np.sum(hk_p)))
            pdp += hk_p
        pdp /= float(n_blocks + 1)

        est_sig_raw = max(float(np.median(sig_pwrs)), 1e-18)
        est_noise_var = max(float(np.median(resid_pwrs)), est_sig_raw * 1e-6, 1e-18)
        if n_data <= 32:
            # Narrow mode (16-symbol UW, n_taps=6, n_obs=11, dof=5): remove LS noise-projection
            # bias from both the reported SNR and an Empirical-Bayes per-tap PDP prior.
            tap_noise_gain = np.sum(pinv_ls.real ** 2 + pinv_ls.imag ** 2, axis=1)
            est_sig_pwr = max(
                est_sig_raw - est_noise_var * float(np.sum(tap_noise_gain)),
                0.05 * est_sig_raw,
                1e-18,
            )
            est_snr_db = 10.0 * math.log10(est_sig_pwr / est_noise_var)
            tap_floor = max(est_sig_pwr * 1e-3, 1e-18)
            tap_prior = np.maximum(pdp - est_noise_var * tap_noise_gain, tap_floor)
            tap_prior[l_pre] = max(float(tap_prior[l_pre]), max(est_sig_pwr / float(n_taps), 1e-18))
            regs = np.clip(est_noise_var / tap_prior, 1e-6, 1e3)
            pinv_lmmse = np.linalg.solve(Uh @ U + np.diag(regs.astype(np.complex128)), Uh)
        else:
            est_snr_db = 10.0 * math.log10(est_sig_raw / est_noise_var)
            tap_prior = max(est_sig_raw / float(n_taps), 1e-18)
            reg = float(np.clip(est_noise_var / tap_prior, 1e-6, 4.0))
            pinv_lmmse = np.linalg.solve(Uh @ U + reg * np.eye(n_taps, dtype=np.complex128), Uh)

        h_uws = np.empty((n_blocks + 1, n_taps), dtype=np.complex128)
        for k in range(n_blocks + 1):
            off = k * n_block
            y_obs = rx_syms[off + n_start : off + n_start + n_obs]
            h_uws[k] = pinv_lmmse @ y_obs

        if n_blocks >= 2:
            num_c = float(np.abs(np.sum(np.conj(h_uws[:-1]) * h_uws[1:])))
            den_c = max(float(np.sum(np.abs(h_uws[:-1]) * np.abs(h_uws[1:]))), 1e-12)
            coh = num_c / den_c
        else:
            coh = 0.0

        H_blocks = np.empty((n_blocks, n_block), dtype=np.complex128)
        lags = np.arange(-l_pre, l_post + 1, dtype=np.int32)
        for k in range(n_blocks):
            if coh > 0.96:
                lo = max(0, k - 2)
                hi = min(n_blocks + 1, k + 4)
                h_mid = np.mean(h_uws[lo:hi], axis=0)
            else:
                h_mid = 0.5 * (h_uws[k] + h_uws[k + 1])
            h_circ = np.zeros(n_block, dtype=np.complex128)
            for i_t, lag in enumerate(lags):
                h_circ[lag % n_block] = h_mid[i_t]
            H_blocks[k] = np.fft.fft(h_circ)

        return h_uws, H_blocks, est_noise_var, est_snr_db, coh, n_start, n_obs

    def _build_tv_mmse_blocks(
        self,
        rx_syms: np.ndarray,
        h_uws: np.ndarray,
        n_blocks: int,
        n_data: int,
        n_uw: int,
        l_pre: int,
        l_post: int,
        coh: float,
        n_start: int,
        n_obs: int,
        est_snr_db: float = 20.0,
    ) -> tuple[np.ndarray, np.ndarray]:
        """Build per-block time-varying banded channel matrices H_tv and UW-subtracted observations (#10)."""
        n_block = n_data + n_uw
        n_taps = h_uws.shape[1]
        uw = zadoff_chu_sequence(n_uw, root=self.ZC_ROOT)
        uw_center = n_start + 0.5 * (n_obs - 1)
        y_rel_lo = n_uw - l_pre
        y_rel_hi = n_uw + n_data + l_post
        n_y = y_rel_hi - y_rel_lo
        lags = np.arange(-l_pre, l_post + 1, dtype=np.int32)
        t_pos = (y_rel_lo + np.arange(n_y, dtype=np.float64) - uw_center) / float(n_block)

        H_list = np.empty((n_blocks, n_y, n_data), dtype=np.complex128)
        y_clean_list = np.empty((n_blocks, n_y), dtype=np.complex128)
        for k in range(n_blocks):
            if coh > 0.985 and n_blocks >= 4:
                lo = max(0, k - 2)
                hi = min(n_blocks + 1, k + 4)
                h_row = np.broadcast_to(np.mean(h_uws[lo:hi], axis=0)[None, :], (n_y, n_taps))
            elif n_blocks >= 3 and est_snr_db >= 10.0:
                km1 = max(0, k - 1)
                kp2 = min(n_blocks, k + 2)
                p0, p1, p2, p3 = h_uws[km1], h_uws[k], h_uws[k + 1], h_uws[kp2]
                t = t_pos[:, None]
                t2 = t * t
                t3 = t2 * t
                h_row = 0.5 * (
                    (2.0 * p1[None, :])
                    + (-p0 + p2)[None, :] * t
                    + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3)[None, :] * t2
                    + (-p0 + 3.0 * p1 - 3.0 * p2 + p3)[None, :] * t3
                )
            else:
                t = t_pos[:, None]
                h_row = (1.0 - t) * h_uws[k][None, :] + t * h_uws[k + 1][None, :]

            H_mat = np.zeros((n_y, n_data), dtype=np.complex128)
            uw_contrib = np.zeros(n_y, dtype=np.complex128)
            for row_i in range(n_y):
                r = y_rel_lo + row_i
                for i_t, lag in enumerate(lags):
                    src = r - int(lag)
                    hv = h_row[row_i, i_t]
                    if 0 <= src < n_uw:
                        uw_contrib[row_i] += hv * uw[src]
                    elif n_uw <= src < n_uw + n_data:
                        H_mat[row_i, src - n_uw] += hv
                    elif n_uw + n_data <= src < n_uw + n_data + n_uw:
                        uw_contrib[row_i] += hv * uw[src - (n_uw + n_data)]
            base_off = k * n_block
            y_clean_list[k] = rx_syms[base_off + y_rel_lo : base_off + y_rel_hi] - uw_contrib
            H_list[k] = H_mat
        return H_list, y_clean_list

    def equalize_blocks_to_llrs(
        self,
        rx_syms: np.ndarray,
        n_blocks: int,
        n_data: int,
        n_uw: int,
        l_pre: int,
        l_post: int,
        const_name: str,
        llr_clip: float = 20.0,
    ) -> tuple[np.ndarray, np.ndarray, np.ndarray, float, float, float]:
        """1-pass adaptive equalizer (TV-MMSE on narrow/fading channels, FFT-FDE on static wide) -> bit LLRs."""
        n_block = n_data + n_uw
        const = get_constellation(const_name)
        h_uws, H_blocks, est_noise_var, est_snr_db, coh, n_start, n_obs = self._estimate_uw_cirs(
            rx_syms, n_blocks, n_data, n_uw, l_pre, l_post
        )
        use_tv = (n_data <= 32) or (coh <= 0.96 and est_snr_db >= 6.0)
        if use_tv:
            H_list, y_clean_list = self._build_tv_mmse_blocks(
                rx_syms, h_uws, n_blocks, n_data, n_uw, l_pre, l_post, coh, n_start, n_obs, est_snr_db=est_snr_db
            )
            eq_data_2d = np.empty((n_blocks, n_data), dtype=np.complex128)
            eq_var_2d = np.empty((n_blocks, n_data), dtype=np.float64)
            I_d = np.eye(n_data, dtype=np.complex128)
            for k in range(n_blocks):
                H = H_list[k]
                Hh = H.conj().T
                A_inv = np.linalg.inv(Hh @ H + est_noise_var * I_d)
                x_mmse = A_inv @ (Hh @ y_clean_list[k])
                diag_inv = np.maximum(np.real(np.diag(A_inv)), 1e-12)
                bias = np.clip(1.0 - est_noise_var * diag_inv, 1e-6, 1.0 - 1e-9)
                eq_data_2d[k] = x_mmse / bias
                eq_var_2d[k] = np.maximum((1.0 - bias) / bias, 1e-6)
            eq_data = eq_data_2d.reshape(-1)
            eq_var = eq_var_2d.reshape(-1)
        else:
            rx_blocks = rx_syms[n_uw : n_uw + n_blocks * n_block].reshape(n_blocks, n_block)
            Y_blocks = np.fft.fft(rx_blocks, axis=1)
            H_abs2 = H_blocks.real ** 2 + H_blocks.imag ** 2
            W = np.conj(H_blocks) / (H_abs2 + est_noise_var)
            alpha_eq = np.maximum(np.mean(np.real(W * H_blocks), axis=1, keepdims=True), 1e-6)
            x_hat = np.fft.ifft(W * Y_blocks, axis=1) / alpha_eq
            post_var = np.maximum((1.0 - alpha_eq) / alpha_eq, 1e-6)
            eq_data = x_hat[:, :n_data].reshape(-1)
            eq_var = np.broadcast_to(post_var, (n_blocks, n_data)).reshape(-1)

        llrs = demap_llr(eq_data, noise_var=eq_var, const=const, method="max_log", llr_clip=llr_clip)
        hard_b = demap_hard(eq_data, const)
        ideal_s = map_bits(hard_b, const)
        evm_db = 10.0 * math.log10(max(float(np.mean(np.abs(eq_data - ideal_s) ** 2)), 1e-12))
        return llrs, eq_data, H_blocks, est_noise_var, est_snr_db, evm_db

    def _equalize_and_decode_blocks(
        self,
        rx_syms: np.ndarray,
        n_blocks: int,
        n_data: int,
        n_uw: int,
        l_pre: int,
        l_post: int,
        const_name: str,
        code_rate: float | str,
        n_cw: int,
        interleaver_tag: int,
        turbo_passes: int = 3,
        llr_clip: float = 20.0,
    ) -> tuple[np.ndarray, np.ndarray, np.ndarray, np.ndarray, float, float]:
        """Blind UW-based LMMSE CIR estimation + Iterative Turbo TV-MMSE/FDE + QC-LDPC decode (#10).

        Uses exact time-varying cubic/linear banded MMSE + Wang-Poor Turbo-MMSE Soft-IC on narrow
        or fading channels (coh <= 0.96), and fast FFT Turbo-FDE on static wide channels (coh > 0.96).
        """
        n_block = n_data + n_uw
        const = get_constellation(const_name)
        ldpc = get_ldpc_code(code_rate)
        uw = zadoff_chu_sequence(n_uw, root=self.ZC_ROOT)
        h_uws, H_blocks, est_noise_var, est_snr_db, coh, n_start, n_obs = self._estimate_uw_cirs(
            rx_syms, n_blocks, n_data, n_uw, l_pre, l_post
        )

        total_coded_bits = n_cw * ldpc.n_bits
        perm, inv_perm = _deterministic_interleaver(total_coded_bits, tag=interleaver_tag)
        slot_bits = n_blocks * n_data * const.bits_per_symbol

        use_tv = (n_data <= 32) or (coh <= 0.96 and est_snr_db >= 6.0)
        eq_data = np.zeros(n_blocks * n_data, dtype=np.complex128)
        info_hat = np.zeros((n_cw, ldpc.k_bits), dtype=np.uint8)
        converged = np.zeros(n_cw, dtype=bool)
        ldpc_iters = max(25, self.sim_cfg.ldpc_max_iter)

        if use_tv:
            H_list, y_clean_list = self._build_tv_mmse_blocks(
                rx_syms, h_uws, n_blocks, n_data, n_uw, l_pre, l_post, coh, n_start, n_obs, est_snr_db=est_snr_db
            )
            n_y = H_list.shape[1]
            soft_mean_tv = np.zeros((n_blocks, n_data), dtype=np.complex128)
            soft_var_tv = np.ones((n_blocks, n_data), dtype=np.float64)
            eq_data_2d = np.zeros((n_blocks, n_data), dtype=np.complex128)
            eq_var_2d = np.ones((n_blocks, n_data), dtype=np.float64)
            I_d = np.eye(n_data, dtype=np.complex128)
            I_y = np.eye(n_y, dtype=np.complex128)

            for p_idx in range(max(1, turbo_passes)):
                for k in range(n_blocks):
                    H = H_list[k]
                    Hh = H.conj().T
                    yc = y_clean_list[k]
                    if p_idx == 0:
                        A_inv = np.linalg.inv(Hh @ H + est_noise_var * I_d)
                        x_mmse = A_inv @ (Hh @ yc)
                        diag_inv = np.maximum(np.real(np.diag(A_inv)), 1e-12)
                        bias = np.clip(1.0 - est_noise_var * diag_inv, 1e-6, 1.0 - 1e-9)
                        eq_data_2d[k] = x_mmse / bias
                        eq_var_2d[k] = np.maximum((1.0 - bias) / bias, 1e-6)
                    else:
                        v = np.maximum(soft_var_tv[k], 1e-5)
                        sbar = soft_mean_tv[k]
                        resid = yc - H @ sbar
                        C_y = (H * v[None, :]) @ Hh + est_noise_var * I_y
                        C_inv_H = np.linalg.solve(C_y, H)
                        C_inv_r = np.linalg.solve(C_y, resid)
                        beta = np.maximum(np.real(np.sum(np.conj(H) * C_inv_H, axis=0)), 1e-6)
                        num = np.sum(np.conj(H) * C_inv_r[:, None], axis=0)
                        eq_data_2d[k] = sbar + num / beta
                        eq_var_2d[k] = np.maximum((1.0 / beta) - v, 1e-5)

                eq_data = eq_data_2d.reshape(-1)
                llrs_all = demap_llr(eq_data, noise_var=eq_var_2d.reshape(-1), const=const, method="max_log", llr_clip=llr_clip)
                llrs_cw = llrs_all[:total_coded_bits][inv_perm].reshape(n_cw, ldpc.n_bits)
                info_hat, _, ext_cw, converged = ldpc.decode(llrs_cw, max_iter=ldpc_iters, llr_clip=llr_clip)
                if np.all(converged) or p_idx == turbo_passes - 1:
                    break
                ext_interleaved = ext_cw.reshape(-1)[perm]
                ext_full = (
                    np.concatenate([ext_interleaved, np.zeros(slot_bits - total_coded_bits)])
                    if slot_bits > total_coded_bits
                    else ext_interleaved
                )
                s_m, s_v = soft_symbols_from_llrs(0.85 * ext_full, const)
                soft_mean_tv = s_m.reshape(n_blocks, n_data)
                soft_var_tv = s_v.reshape(n_blocks, n_data)
        else:
            rx_blocks = rx_syms[n_uw : n_uw + n_blocks * n_block].reshape(n_blocks, n_block)
            Y_blocks = np.fft.fft(rx_blocks, axis=1)
            soft_mean = np.zeros((n_blocks, n_block), dtype=np.complex128)
            soft_mean[:, n_data:] = uw[None, :]
            soft_var = np.ones((n_blocks, n_block), dtype=np.float64)
            soft_var[:, n_data:] = 0.0
            H_abs2 = H_blocks.real ** 2 + H_blocks.imag ** 2

            for p_idx in range(max(1, turbo_passes)):
                if p_idx == 0:
                    W = np.conj(H_blocks) / (H_abs2 + est_noise_var)
                    alpha_eq = np.maximum(np.mean(np.real(W * H_blocks), axis=1, keepdims=True), 1e-6)
                    x_hat = np.fft.ifft(W * Y_blocks, axis=1) / alpha_eq
                    post_var = np.maximum((1.0 - alpha_eq) / alpha_eq, 1e-6)
                else:
                    v_bar = np.maximum(np.mean(soft_var, axis=1, keepdims=True), 1e-4)
                    W_ic = np.conj(H_blocks) / (v_bar * H_abs2 + est_noise_var)
                    beta = np.maximum(np.mean(np.real(W_ic * H_blocks), axis=1, keepdims=True), 1e-6)
                    S_bar = np.fft.fft(soft_mean, axis=1)
                    resid_f = Y_blocks - H_blocks * S_bar
                    x_hat = (np.fft.ifft(W_ic * resid_f, axis=1) / beta) + soft_mean
                    post_var = np.maximum((1.0 / beta) - v_bar, 1e-5)

                eq_data = x_hat[:, :n_data].reshape(-1)
                eq_var = np.broadcast_to(post_var, (n_blocks, n_data)).reshape(-1)
                llrs_all = demap_llr(eq_data, noise_var=eq_var, const=const, method="max_log", llr_clip=llr_clip)
                llrs_cw = llrs_all[:total_coded_bits][inv_perm].reshape(n_cw, ldpc.n_bits)
                info_hat, _, ext_cw, converged = ldpc.decode(llrs_cw, max_iter=ldpc_iters, llr_clip=llr_clip)
                if np.all(converged) or p_idx == turbo_passes - 1:
                    break
                ext_interleaved = ext_cw.reshape(-1)[perm]
                ext_full = (
                    np.concatenate([ext_interleaved, np.zeros(slot_bits - total_coded_bits)])
                    if slot_bits > total_coded_bits
                    else ext_interleaved
                )
                s_m, s_v = soft_symbols_from_llrs(0.85 * ext_full, const)
                soft_mean[:, :n_data] = s_m.reshape(n_blocks, n_data)
                soft_var[:, :n_data] = s_v.reshape(n_blocks, n_data)

        hard_b = demap_hard(eq_data, const)
        ideal_s = map_bits(hard_b, const)
        err_pwr = float(np.mean(np.abs(eq_data - ideal_s) ** 2))
        evm_db = 10.0 * math.log10(max(err_pwr, 1e-12))
        return info_hat.reshape(-1), eq_data, H_blocks, converged, est_snr_db, evm_db

    def decode_baseband(
        self,
        rx_bb: np.ndarray,
        mode: str = "auto",
        max_cfo_hz: float = 250.0,
        blanker: BlankerConfig | None = None,
        turbo_passes: int = 3,
    ) -> RxResult:
        """Completely blind async receiver operating on complex baseband at 19.2 kHz."""
        sig = np.asarray(rx_bb, dtype=np.complex128)
        blk_cfg = blanker if blanker is not None else BlankerConfig(enabled=True, stage="pre_filter", adaptive_kurtosis=True)
        rx_spec = measure_spectrum_and_acpr(sig, fs_hz=self.sim_cfg.fs_hz, mask_bw_hz=self.sim_cfg.mask_bw_hz)

        # 1. Asynchronous preamble acquisition directly on raw capture (never run a global-median
        # QRN blanker across seconds of leading/trailing silence, or the burst itself looks like a
        # high-kurtosis impulse and gets clipped!). Pre-FFT blanking runs on the active burst below.
        if mode == "wide":
            sync = acquire_preamble(sig, fs_hz=self.sim_cfg.fs_hz, narrow_mode=False, max_cfo_hz=max_cfo_hz)
        elif mode == "narrow":
            sync = acquire_preamble(sig, fs_hz=self.sim_cfg.fs_hz, narrow_mode=True, max_cfo_hz=max_cfo_hz)
        else:
            sync_w = acquire_preamble(sig, fs_hz=self.sim_cfg.fs_hz, narrow_mode=False, max_cfo_hz=max_cfo_hz)
            sync_n = acquire_preamble(sig, fs_hz=self.sim_cfg.fs_hz, narrow_mode=True, max_cfo_hz=max_cfo_hz)
            if sync_w.detected and sync_n.detected:
                sync = sync_w if sync_w.metric_z >= sync_n.metric_z else sync_n
            elif sync_w.detected:
                sync = sync_w
            elif sync_n.detected:
                sync = sync_n
            else:
                sync = sync_w if sync_w.metric_z >= sync_n.metric_z else sync_n

        blanked_frac = 0.0
        if not sync.detected:
            return RxResult(
                detected=False,
                header_ok=False,
                payload_ok=False,
                header=None,
                payload=b"",
                sync=sync,
                tracking=None,
                total_cfo_hz=sync.cfo_hz,
                sro_ppm=0.0,
                est_snr_db=-30.0,
                evm_db=0.0,
                blanked_fraction=0.0,
                eq_symbols=np.zeros(0, dtype=np.complex128),
                ch_freqs_hz=np.zeros(0),
                ch_H_mean=np.zeros(0, dtype=np.complex128),
                rx_spectrum=rx_spec,
            )

        narrow = sync.narrow_mode
        baud, alpha, sps, n_data, n_uw, hdr_blk, l_pre, l_post = self._mode_geom(narrow)
        n_block = n_data + n_uw

        # Apply kurtosis-gated pre-FFT QRN blanker strictly over the active header window first
        # (and later over the exact known active burst window once the header gives n_payload_blocks)
        sig_clean = sig.copy()
        hdr_lo = max(0, int(math.floor(sync.payload_start_sample_bb)) - 2 * sps)
        hdr_hi = min(len(sig_clean), int(math.ceil(sync.payload_start_sample_bb + (n_uw + hdr_blk * n_block + 4) * sps)))
        if hdr_hi > hdr_lo + 64:
            sig_clean[hdr_lo:hdr_hi], blanked_frac = apply_qrn_blanker(sig[hdr_lo:hdr_hi], blk_cfg)

        # 3. Strip coarse CFO from baseband capture & re-center onto earliest UW multipath arrival (#10)
        t_all = np.arange(len(sig_clean), dtype=np.float64) / self.sim_cfg.fs_hz
        bb_c1 = sig_clean * np.exp(-2j * np.pi * sync.cfo_hz * t_all)
        mf_c1 = _fast_matched_filter_bb(bb_c1, sps=sps, alpha=alpha, span_symbols=self.RRC_SPAN_SYM)
        hdr_start_bb = refine_earliest_path_from_uws(
            mf_c1, sync.payload_start_sample_bb, hdr_blk, n_data, n_uw, sps, l_pre, l_post, self.ZC_ROOT
        )

        # 4. Header-stage fine CFO tracking across the header UWs (coherence-gated against NVIS Doppler)
        trk_hdr = track_fine_cfo_and_sro_from_uws(
            rx_bb_derot=bb_c1,
            payload_start_sample=hdr_start_bb,
            n_total_blocks=hdr_blk,
            n_data=n_data,
            n_uw=n_uw,
            baud=baud,
            alpha=alpha,
            fs_hz=self.sim_cfg.fs_hz,
            zc_root=self.ZC_ROOT,
        )
        hdr_fine_cfo = trk_hdr.fine_cfo_hz if (trk_hdr.uw_coherence >= 0.70 or abs(trk_hdr.fine_cfo_hz) < 1.2) else 0.0
        cfo_so_far = sync.cfo_hz + hdr_fine_cfo
        bb_c2 = sig_clean * np.exp(-2j * np.pi * cfo_so_far * t_all)

        # 5. Decode rugged L1 v2 Header Block (pi/2-BPSK R=1/4, 144 bits + CRC-24Q)
        mf_hdr = _fast_matched_filter_bb(bb_c2, sps=sps, alpha=alpha, span_symbols=self.RRC_SPAN_SYM)
        n_hdr_syms = n_uw + hdr_blk * n_block
        hdr_rx_syms = _sample_symbols_fractional(mf_hdr, hdr_start_bb, n_hdr_syms, sps)

        hdr_info_bits, eq_hdr, H_hdr, _, est_snr_hdr, evm_hdr = self._equalize_and_decode_blocks(
            rx_syms=hdr_rx_syms,
            n_blocks=hdr_blk,
            n_data=n_data,
            n_uw=n_uw,
            l_pre=l_pre,
            l_post=l_post,
            const_name="pi2_bpsk",
            code_rate="1/4",
            n_cw=1,
            interleaver_tag=INTERLEAVER_TAG_HEADER,
            turbo_passes=2,
            llr_clip=blk_cfg.llr_clip,
        )
        hdr_bytes = bits_to_bytes(hdr_info_bits)
        hdr, hdr_ok = unpack_header(hdr_bytes)
        if hdr_ok and hdr is not None and not header_is_consistent(hdr, self.gears.get(hdr.gear_id), narrow, n_data):
            hdr_ok = False
        if not hdr_ok or hdr is None:
            ch_f = np.fft.fftshift(np.fft.fftfreq(n_block, d=1.0 / baud))
            return RxResult(
                detected=True,
                header_ok=False,
                payload_ok=False,
                header=None,
                payload=b"",
                sync=sync,
                tracking=trk_hdr,
                total_cfo_hz=cfo_so_far,
                sro_ppm=trk_hdr.sro_ppm,
                est_snr_db=est_snr_hdr,
                evm_db=0.0,
                blanked_fraction=blanked_frac,
                eq_symbols=np.zeros(0, dtype=np.complex128),
                ch_freqs_hz=ch_f,
                ch_H_mean=np.fft.fftshift(np.mean(H_hdr, axis=0)),
                rx_spectrum=rx_spec,
            )

        # Header-Only Micro-Beacon (n_payload_blocks == 0): header carries full 48-bit beacon payload!
        if hdr.is_beacon or hdr.n_payload_blocks == 0:
            ch_f = np.fft.fftshift(np.fft.fftfreq(n_block, d=1.0 / baud))
            return RxResult(
                detected=True,
                header_ok=True,
                payload_ok=True,
                header=hdr,
                payload=b"",
                sync=sync,
                tracking=trk_hdr,
                total_cfo_hz=cfo_so_far,
                sro_ppm=trk_hdr.sro_ppm,
                est_snr_db=est_snr_hdr,
                evm_db=evm_hdr,
                blanked_fraction=blanked_frac,
                eq_symbols=eq_hdr,
                ch_freqs_hz=ch_f,
                ch_H_mean=np.fft.fftshift(np.mean(H_hdr, axis=0)),
                rx_spectrum=rx_spec,
            )

        # RV1/RV2 carry only incremental parity: the RV0-only bench decoder cannot decode them alone
        # (and would index past the LLR buffer); HARQPhyModem soft-combines them instead.
        if hdr.rv in (1, 2):
            ch_f = np.fft.fftshift(np.fft.fftfreq(n_block, d=1.0 / baud))
            return RxResult(
                detected=True,
                header_ok=True,
                payload_ok=False,
                header=hdr,
                payload=b"",
                sync=sync,
                tracking=trk_hdr,
                total_cfo_hz=cfo_so_far,
                sro_ppm=trk_hdr.sro_ppm,
                est_snr_db=est_snr_hdr,
                evm_db=evm_hdr,
                blanked_fraction=blanked_frac,
                eq_symbols=eq_hdr,
                ch_freqs_hz=ch_f,
                ch_H_mean=np.fft.fftshift(np.mean(H_hdr, axis=0)),
                rx_spectrum=rx_spec,
            )

        # 6. Now that we know the exact active burst length, apply kurtosis-gated QRN blanking
        # strictly across the active burst samples (zero silence dilution!) and run full-burst CFO/SRO tracking.
        n_total_blocks = hdr_blk + hdr.n_payload_blocks
        burst_lo = max(0, int(math.floor(hdr_start_bb)) - 4 * sps)
        burst_hi = min(len(sig), int(math.ceil(hdr_start_bb + (n_uw + n_total_blocks * n_block + 4) * sps)))
        sig_clean = sig.copy()
        if burst_hi > burst_lo + 64:
            sig_clean[burst_lo:burst_hi], blanked_frac = apply_qrn_blanker(sig[burst_lo:burst_hi], blk_cfg)
        bb_c2 = sig_clean * np.exp(-2j * np.pi * cfo_so_far * t_all)
        mf_full_pre = _fast_matched_filter_bb(bb_c2, sps=sps, alpha=alpha, span_symbols=self.RRC_SPAN_SYM)
        pay_origin = refine_earliest_path_from_uws(
            mf_full_pre, hdr_start_bb, n_total_blocks, n_data, n_uw, sps, l_pre, l_post, self.ZC_ROOT
        )

        trk_full = track_fine_cfo_and_sro_from_uws(
            rx_bb_derot=bb_c2,
            payload_start_sample=pay_origin,
            n_total_blocks=n_total_blocks,
            n_data=n_data,
            n_uw=n_uw,
            baud=baud,
            alpha=alpha,
            fs_hz=self.sim_cfg.fs_hz,
            zc_root=self.ZC_ROOT,
        )
        full_fine_cfo = trk_full.fine_cfo_hz if (trk_full.uw_coherence >= 0.70 or abs(trk_full.fine_cfo_hz) < 1.0) else 0.0
        total_cfo = cfo_so_far + full_fine_cfo
        sro_ppm = trk_full.sro_ppm

        # Re-derotate full capture with exact total CFO
        bb_final = sig_clean * np.exp(-2j * np.pi * total_cfo * t_all)
        # Compensate soundcard SRO only when total burst timing drift exceeds ~0.04 symbols
        # and channel coherence is high enough that peak shifts reflect true clock SRO (not multipath fading)
        burst_syms = n_total_blocks * n_block
        est_drift_syms = abs(sro_ppm) * 1e-6 * float(burst_syms)
        if est_drift_syms > 0.04 and abs(sro_ppm) > 5.0 and trk_full.uw_coherence >= 0.65:
            # Slice starting slightly before payload_start_sample_bb so fractional anchor stays exact
            pre_pad = min(int(math.floor(pay_origin)), 256)
            anchor = int(math.floor(pay_origin)) - pre_pad
            sub = bb_final[anchor:]
            rate_ratio = 1.0 + sro_ppm * 1e-6  # Undo fast RX clock by sampling at k*(1+sro)
            sub_corr = resample_fractional_sro(sub, rate_ratio=rate_ratio)
            # Local offset of payload_start inside sub_corr:
            local_start = (pay_origin - anchor) / rate_ratio
            # Re-measure residual fine CFO after SRO correction (tiny <0.1 Hz)
            trk_post = track_fine_cfo_and_sro_from_uws(
                rx_bb_derot=sub_corr,
                payload_start_sample=local_start,
                n_total_blocks=n_total_blocks,
                n_data=n_data,
                n_uw=n_uw,
                baud=baud,
                alpha=alpha,
                fs_hz=self.sim_cfg.fs_hz,
                zc_root=self.ZC_ROOT,
            )
            total_cfo += trk_post.fine_cfo_hz
            t_sub = np.arange(len(sub_corr), dtype=np.float64) / self.sim_cfg.fs_hz
            sub_corr = sub_corr * np.exp(-2j * np.pi * trk_post.fine_cfo_hz * t_sub)
            mf_final = _fast_matched_filter_bb(sub_corr, sps=sps, alpha=alpha, span_symbols=self.RRC_SPAN_SYM)
            start_final = local_start
        else:
            mf_final = _fast_matched_filter_bb(bb_final, sps=sps, alpha=alpha, span_symbols=self.RRC_SPAN_SYM)
            start_final = pay_origin

        # 7. Extract full burst symbol stream (header + payload UWs) so blind UW-only mains-hum
        # cancellation uses all available UWs, then slice payload blocks starting at hdr_blk * n_block.
        gear = self.gears[hdr.gear_id]
        ldpc_pay = get_ldpc_code(gear.code_rate)
        n_cw_pay = max(1, int(math.ceil(((hdr.payload_len + 4) * 8) / float(ldpc_pay.k_bits))))
        total_coded_bits = n_cw_pay * ldpc_pay.n_bits

        n_all_syms = n_uw + n_total_blocks * n_block
        all_rx_syms = _sample_symbols_fractional(mf_final, start_final, n_all_syms, sps)
        all_rx_syms, _ = self._suppress_narrowband_qrm(all_rx_syms, narrow_mode=narrow)
        all_rx_syms, hum_freq_hz, hum_gain_db = self._cancel_uw_mains_hum(
            rx_syms=all_rx_syms,
            n_blocks=n_total_blocks,
            n_data=n_data,
            n_uw=n_uw,
            l_pre=l_pre,
            l_post=l_post,
            baud=baud,
        )
        pay_rx_syms = all_rx_syms[hdr_blk * n_block :]

        pay_info_bits, eq_syms, H_pay, _, est_snr_db, evm_db = self._equalize_and_decode_blocks(
            rx_syms=pay_rx_syms,
            n_blocks=hdr.n_payload_blocks,
            n_data=n_data,
            n_uw=n_uw,
            l_pre=l_pre,
            l_post=l_post,
            const_name=gear.modulation,
            code_rate=gear.code_rate,
            n_cw=n_cw_pay,
            interleaver_tag=1,
            turbo_passes=turbo_passes,
            llr_clip=blk_cfg.llr_clip,
        )

        raw_pay_bytes = bits_to_bytes(pay_info_bits)
        payload, pay_ok = unpack_payload_with_crc32(raw_pay_bytes, hdr.payload_len)

        ch_freqs = np.fft.fftshift(np.fft.fftfreq(n_block, d=1.0 / baud))
        ch_H_mean = np.fft.fftshift(np.mean(H_pay, axis=0))

        return RxResult(
            detected=True,
            header_ok=True,
            payload_ok=pay_ok,
            header=hdr,
            payload=payload,
            sync=sync,
            tracking=trk_full,
            total_cfo_hz=total_cfo,
            sro_ppm=sro_ppm,
            est_snr_db=est_snr_db,
            evm_db=evm_db,
            blanked_fraction=blanked_frac,
            eq_symbols=eq_syms,
            ch_freqs_hz=ch_freqs,
            ch_H_mean=ch_H_mean,
            rx_spectrum=rx_spec,
            hum_freq_hz=hum_freq_hz,
            hum_gain_db=hum_gain_db,
        )

    def decode_usb_audio(
        self,
        audio: np.ndarray,
        fs_audio: float = AUDIO_FS_HZ,
        carrier_hz: float = USB_CARRIER_HZ,
        mode: str = "auto",
        max_cfo_hz: float = 250.0,
        blanker: BlankerConfig | None = None,
        turbo_passes: int = 3,
    ) -> RxResult:
        """Downconvert real USB-DATA audio (any fs_audio >= 8 kHz) -> 19.2 kHz baseband and blindly decode."""
        bb = usb_audio_to_baseband(audio, fs_audio=fs_audio, fs_bb=BASEBAND_FS_HZ, carrier_hz=carrier_hz)
        return self.decode_baseband(bb, mode=mode, max_cfo_hz=max_cfo_hz, blanker=blanker, turbo_passes=turbo_passes)
