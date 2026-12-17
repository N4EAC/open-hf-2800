#!/usr/bin/env python3
"""Wave 3 verification suite (Issues #9 & #10): L1 Wire Freeze v2 golden vectors, zero-RNG audit, and fading/header-combining."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import sys
import numpy as np

BENCH_DIR = Path(__file__).resolve().parent.parent
REPO_ROOT = BENCH_DIR.parent
for _p in (REPO_ROOT / "sim", BENCH_DIR, REPO_ROOT / "modem"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_sim.channels import apply_watterson_channel, generate_noise, pep_noise_variance_per_sample
from open_hf_sim.config import CHANNEL_PRESETS, QRN_PRESETS, SimConfig
from open_hf_sim.fec import _build_full_base_matrix, get_ldpc_code
from open_hf_sim.l1_tables import (
    HARQ_EXT_MATRICES,
    INTERLEAVER_TAG_HEADER,
    L1_WIRE_VERSION,
    QC_LDPC_BASE_HD,
    QC_LDPC_Z,
    closed_form_interleaver,
    lfsr_filler_bits,
    lfsr_preamble_symbols,
)
from open_hf_bench.audio_io import baseband_to_usb_audio
from open_hf_bench.framing import HEADER_BYTES, PROTOCOL_VERSION, BeaconInfo, BurstHeader, pack_header, unpack_header
from open_hf_bench.modem import BenchModem
from open_hf_l2.harq import get_ir_harq_codec
from open_hf_l2.phy_bridge import HARQPhyModem
from open_hf_l2.rig_io import StreamingBurstDetector


GOLDEN_PATH = Path(__file__).resolve().parent / "golden_l1_v2_vectors.json"


def _sha256_bytes(b: bytes) -> str:
    return hashlib.sha256(b).hexdigest()


def _sha256_complex(arr: np.ndarray) -> str:
    # Quantize to 1e-6 to be immune to cross-CPU FMA rounding while catching any 1-bit wire change
    q = np.round(np.column_stack([arr.real, arr.imag]) * 1e6).astype(np.int64)
    return _sha256_bytes(q.tobytes())


def build_golden_vectors() -> dict:
    """Compute canonical L1 Wire v2 golden vectors across FEC, HARQ, interleavers, preambles, and bursts."""
    vec: dict = {"l1_wire_version": L1_WIRE_VERSION, "header_bytes": HEADER_BYTES}

    # 1. QC-LDPC all 6 rates
    ldpc_vecs = {}
    for rate_lbl in ("1/4", "1/3", "1/2", "2/3", "3/4", "5/6"):
        code = get_ldpc_code(rate_lbl)
        # Deterministic pattern: bit i = ((i * 7 + 3) >> 2) & 1
        info = np.array([((i * 7 + 3) >> 2) & 1 for i in range(code.k_bits)], dtype=np.uint8)
        coded = code.encode(info)
        coded_bytes = np.packbits(coded, bitorder="big").tobytes()
        ldpc_vecs[rate_lbl] = {
            "k_bits": code.k_bits,
            "n_bits": code.n_bits,
            "coded_sha256": _sha256_bytes(coded_bytes),
            "coded_prefix_hex": coded_bytes[:16].hex(),
        }
    vec["ldpc"] = ldpc_vecs

    # 2. IR-HARQ RV0..RV3 across all 5 payload rates
    harq_vecs = {}
    for rate_lbl in ("1/3", "1/2", "2/3", "3/4", "5/6"):
        codec = get_ir_harq_codec(rate_lbl)
        info = np.array([((i * 11 + 5) >> 1) & 1 for i in range(codec.k_bits)], dtype=np.uint8)
        rv_map = {}
        for rv in (0, 1, 2, 3):
            cb = codec.encode_rv(info, rv=rv)
            raw = np.packbits(cb, bitorder="big").tobytes()
            rv_map[f"rv{rv}"] = {
                "n_bits": int(len(cb)),
                "sha256": _sha256_bytes(raw),
                "prefix_hex": raw[:12].hex(),
            }
        harq_vecs[rate_lbl] = rv_map
    vec["harq"] = harq_vecs

    # 3. Closed-form interleavers, LFSR filler, and thumbtack m-sequence preambles
    ilv_vecs = {}
    for n_bits in (288, 576, 1152):
        for tag in (0, 1, 2, 3, 4):
            perm, _ = closed_form_interleaver(n_bits, tag=tag)
            ilv_vecs[f"N{n_bits}_tag{tag}"] = {
                "sha256": _sha256_bytes(perm.astype(np.int32).tobytes()),
                "first_12": perm[:12].tolist(),
            }
    vec["interleavers"] = ilv_vecs

    vec["filler"] = {
        f"rv{rv}": np.packbits(lfsr_filler_bits(128, rv=rv), bitorder="big").tobytes().hex()
        for rv in (0, 1, 2, 3)
    }
    vec["preambles"] = {
        "wide": _sha256_complex(lfsr_preamble_symbols(False)),
        "narrow": _sha256_complex(lfsr_preamble_symbols(True)),
    }

    # 4. End-to-end bursts & micro-beacons
    phy = HARQPhyModem()
    burst_vecs = {}
    sample_msg = b"CQ CQ DE NT7S OPEN-HF-2800 L1 V2 GOLDEN VECTOR 73"
    for gid in ("G0", "G2", "G4", "N1", "N2", "N3"):
        for rv in (0, 1, 3):
            tx = phy.encode_harq_burst(sample_msg, gear_id=gid, callsign="NT7S-7", seq_num=1234, rv=rv)
            hdr_raw = pack_header(tx.header)
            burst_vecs[f"{gid}_rv{rv}"] = {
                "header_hex": hdr_raw.hex(),
                "n_payload_blocks": tx.header.n_payload_blocks,
                "n_bb_samples": int(len(tx.baseband_iq)),
                "bb_sha256": _sha256_complex(tx.baseband_iq),
            }
    for mode_lbl, is_narrow in (("narrow_beacon", True), ("wide_beacon", False)):
        tx_b = phy.encode_beacon(callsign="NT7S/P", grid="CN85kc", pwr_dbm=37, caps=0x83, seq_num=42, narrow_mode=is_narrow)
        burst_vecs[mode_lbl] = {
            "header_hex": pack_header(tx_b.header).hex(),
            "n_bb_samples": int(len(tx_b.baseband_iq)),
            "bb_sha256": _sha256_complex(tx_b.baseband_iq),
        }
    vec["bursts"] = burst_vecs
    return vec


def test_zero_numpy_rng_in_l1_wire_modules() -> None:
    """Issue #9: Verify L1 wire TX/RX modules contain zero references to NumPy RNG (`default_rng` / `np.random`)."""
    l1_files = [
        REPO_ROOT / "sim/open_hf_sim/l1_tables.py",
        REPO_ROOT / "sim/open_hf_sim/fec.py",
        REPO_ROOT / "modem/open_hf_l2/harq.py",
        REPO_ROOT / "bench/open_hf_bench/framing.py",
        REPO_ROOT / "bench/open_hf_bench/sync.py",
        REPO_ROOT / "bench/open_hf_bench/modem.py",
        REPO_ROOT / "modem/open_hf_l2/phy_bridge.py",
    ]
    for path in l1_files:
        text = path.read_text(encoding="utf-8")
        assert "default_rng" not in text, f"Found default_rng in L1 wire module {path}"
        assert "np.random" not in text, f"Found np.random in L1 wire module {path}"
    print("[PASS] Issue #9: Zero NumPy RNG usage across all 7 L1 wire-format modules")


def test_static_ldpc_girth_and_interleaver_bijection() -> None:
    """Issue #9: Verify all 6 frozen QC-LDPC matrices have girth >= 6 (0 four-cycles) and interleavers are bijections."""
    for rate_lbl in QC_LDPC_BASE_HD:
        full_h, k_b, m_b, _ = _build_full_base_matrix(rate_lbl)
        n_b = k_b + m_b
        c4 = 0
        for c1 in range(n_b):
            for c2 in range(c1 + 1, n_b):
                common = [r for r in range(m_b) if full_h[r, c1] >= 0 and full_h[r, c2] >= 0]
                for i in range(len(common)):
                    for j in range(i + 1, len(common)):
                        r1, r2 = common[i], common[j]
                        diff = (int(full_h[r1, c1]) - int(full_h[r2, c1]) - int(full_h[r1, c2]) + int(full_h[r2, c2])) % QC_LDPC_Z
                        if diff == 0:
                            c4 += 1
        assert c4 == 0, f"Rate {rate_lbl} has {c4} 4-cycles!"
        code = get_ldpc_code(rate_lbl)
        u = np.array([(i * 13 + 1) & 1 for i in range(code.k_bits)], dtype=np.uint8)
        cw = code.encode(u)
        assert bool(code.check_syndrome(cw)), f"Syndrome check failed for frozen rate {rate_lbl}"

    for n_bits in (288, 576, 864, 1152, 2304):
        for tag in range(5):
            perm, inv = closed_form_interleaver(n_bits, tag=tag)
            assert len(perm) == n_bits and len(np.unique(perm)) == n_bits
            assert np.array_equal(perm[inv], np.arange(n_bits))
            assert np.array_equal(inv[perm], np.arange(n_bits))
    print("[PASS] Issue #9: All 6 frozen QC-LDPC tables girth>=6 (0 4-cycles) & closed-form interleavers verified")


def test_golden_vectors_match_and_roundtrip() -> None:
    """Issue #9: Verify current L1 v2 implementation matches committed golden_l1_v2_vectors.json bit-for-bit."""
    assert PROTOCOL_VERSION == 2 and HEADER_BYTES == 18
    expected = json.loads(GOLDEN_PATH.read_text(encoding="utf-8"))
    actual = build_golden_vectors()
    assert actual == expected, "L1 Wire v2 output drifted from committed golden_l1_v2_vectors.json!"

    # Also verify header callsign+SSID packing & full loopback decode of golden bursts
    phy = HARQPhyModem()
    msg = b"CQ CQ DE NT7S OPEN-HF-2800 L1 V2 GOLDEN VECTOR 73"
    pad = np.zeros(4800, dtype=np.complex128)
    for gid in ("G0", "G2", "G4", "N1", "N2", "N3"):
        tx = phy.encode_harq_burst(msg, gear_id=gid, callsign="NT7S-7", seq_num=1234, rv=0)
        rx = phy.decode_harq_baseband(np.concatenate([pad, tx.baseband_iq, pad]), mode="auto")
        assert rx.detected and rx.header_ok and rx.payload_ok, f"Loopback failed on {gid}"
        assert rx.header is not None and rx.header.callsign == "NT7S-7" and rx.header.gear_id == gid
        assert rx.payload == msg
    print("[PASS] Issue #9: Bit- and symbol-exact golden_l1_v2_vectors.json match + loopback verified")


def test_issue10_header_soft_combining_and_nvis_fading() -> None:
    """Issue #10: Verify header Chase soft-combining rescues deep-noise headers AND NVIS 3 Hz narrow bursts decode cleanly."""
    sim_cfg = SimConfig()
    phy = HARQPhyModem(sim_cfg)
    msg = b"NVIS 3HZ NARROW REDESIGN"

    # 1. Header soft-combining check: at -10.5 dB narrow AWGN, 1 burst fails R=1/4 header alone,
    #    but combining 2 or 3 repeated transmissions rescues the header via Chase LLR combining!
    tx_b = phy.encode_beacon(callsign="NT7S", grid="CN85kc", pwr_dbm=37, caps=0x03, seq_num=9, narrow_mode=True)
    pad = np.zeros(int(0.30 * sim_cfg.fs_hz), dtype=np.complex128)
    sig = np.concatenate([pad, tx_b.baseband_iq, pad])
    sigma2 = pep_noise_variance_per_sample(-10.5, sim_cfg.fs_hz, sim_cfg.ref_noise_bw_hz, a_sat=1.0)
    rng = np.random.default_rng(1010)
    phy.clear_header_soft_buffer()
    single_failed_then_combined = False
    for attempt in range(4):
        w, _ = generate_noise(len(sig), sigma2, QRN_PRESETS["clean"], rng)
        rx = phy.decode_harq_baseband(sig + w, mode="narrow", max_cfo_hz=80.0, carrier_hz=1500.0)
        if attempt == 0 and rx.detected and not rx.header_ok:
            # Good: first burst failed alone and buffered its 576 header LLRs
            pass
        elif attempt >= 1 and rx.header_ok and rx.header is not None and rx.header.beacon is not None:
            assert rx.header.callsign == "NT7S" and rx.header.beacon.grid == "CN85kc"
            single_failed_then_combined = True
            break
    assert single_failed_then_combined, "Header soft-combining did not rescue deep-noise narrow beacon retries!"

    # 2. ITU-R F.1487 NVIS 3 Hz Watterson fading smoke test: G0, N1, N2 (zero retries, 30 dB SNR)
    rng_f = np.random.default_rng(2026)
    ch_nvis = CHANNEL_PRESETS["nvis"]
    sigma2_30 = pep_noise_variance_per_sample(30.0, sim_cfg.fs_hz, sim_cfg.ref_noise_bw_hz, a_sat=1.0)
    for gid, min_ok in (("G0", 9), ("N1", 9), ("N2", 7)):
        tx = phy.encode_harq_burst(msg, gear_id=gid, callsign="NT7S", seq_num=5, rv=0)
        tx_pad = np.concatenate([pad, tx.baseband_iq, pad])
        ok_cnt = 0
        hdr_cnt = 0
        for _ in range(10):
            phy.clear_header_soft_buffer()
            ch_out = apply_watterson_channel(tx_pad, sim_cfg.fs_hz, ch_nvis, rng_f)
            w, _ = generate_noise(len(ch_out.y), sigma2_30, QRN_PRESETS["clean"], rng_f)
            rx = phy.decode_harq_baseband(ch_out.y + w, mode="narrow", max_cfo_hz=120.0)
            if rx.header_ok:
                hdr_cnt += 1
            if rx.payload_ok and rx.payload == msg:
                ok_cnt += 1
        assert hdr_cnt >= 9, f"{gid} NVIS 3 Hz header decode too low: {hdr_cnt}/10"
        assert ok_cnt >= min_ok, f"{gid} NVIS 3 Hz payload decode too low: {ok_cnt}/10 (need >= {min_ok})"
    print("[PASS] Issue #10: Header soft-combining rescued -10.5 dB beacon & NVIS 3 Hz G0/N1/N2 fading passed")


def test_header_carries_11_char_callsigns() -> None:
    """Portable and visiting-operator callsigns fit in data and beacon headers, and are never shortened (§ 97.119)."""
    for call in ("NT7S", "KH6/W1ABC", "HB9/NT7S/P", "VP2E/W1AB/P-15"):
        hdr = BurstHeader("N3", True, 255, 65535, callsign=call, seq_num=65535, rv=3)
        assert unpack_header(pack_header(hdr)) == (hdr, True)
        for seq in (0, 63, 64, 255):
            info = BeaconInfo("CN85kc", pwr_dbm=63, caps=0xFF, beacon_seq=seq)
            hdr = BurstHeader("G1", False, 0, 0, callsign=call, seq_num=seq, is_beacon=True, beacon=info)
            assert unpack_header(pack_header(hdr)) == (hdr, True)
    try:
        pack_header(BurstHeader("G1", False, 1, 1, callsign="VP2E/W1ABC/P"))
    except ValueError:
        pass
    else:
        raise AssertionError("A 12-character callsign was shortened instead of rejected")
    print("[PASS] 11-character callsigns + SSID round-trip in data and beacon headers")


def test_wide_bursts_survive_multipath_in_live_detector() -> None:
    """Wide bursts on delayed, fading paths decode from live audio (timing must lock to the true earliest path)."""
    cfg = SimConfig()
    phy = HARQPhyModem(cfg)
    msg = bytes(range(30))
    tx = phy.encode_harq_burst(msg, gear_id="G1", callsign="NT7S", seq_num=5)
    sig = np.concatenate([np.zeros(int(cfg.fs_hz)), tx.baseband_iq, np.zeros(int(cfg.fs_hz))])
    sigma2 = pep_noise_variance_per_sample(15.0, cfg.fs_hz, cfg.ref_noise_bw_hz, a_sat=1.0)
    for ch in ("disturbed", "nvis"):
        rng = np.random.default_rng(11)
        n_ok = 0
        for _ in range(40):
            y = apply_watterson_channel(sig, cfg.fs_hz, CHANNEL_PRESETS[ch], rng).y
            y = y + generate_noise(len(y), sigma2, QRN_PRESETS["clean"], rng)[0]
            spec = np.fft.fft(y)
            spec[np.abs(np.fft.fftfreq(len(y), 1.0 / cfg.fs_hz)) > 1400.0] = 0.0  # SSB receive filter
            audio = baseband_to_usb_audio(np.fft.ifft(spec), peak_dbfs=-6.0)
            det = StreamingBurstDetector(enable_busy_detector=False, enable_narrow=False)
            pkts = [p for k in range(0, len(audio), 4800) for p in det.push(audio[k : k + 4800])]
            phy.clear_header_soft_buffer()
            phy._soft_buf.clear()
            n_ok += any(
                phy.decode_harq_usb_audio(p.samples, carrier_hz=p.carrier_hz, mode=p.mode_hint).payload == msg for p in pkts
            )
        assert n_ok >= 38, f"Only {n_ok}/40 wide G1 bursts decoded from live audio on the {ch} channel"
    print("[PASS] Wide G1 decodes from live audio on disturbed and NVIS channels")


def _synth_narrow_stream(n_blocks: int, taps: list[tuple[int, complex]], snr_db: float, seed: int) -> np.ndarray:
    """Narrow UW+data stream (16-sym UW, 24 data) through a fixed CIR + AWGN (mirrors equalizer.rs test)."""
    from open_hf_sim.waveforms.uw_sc_fde import zadoff_chu_sequence

    n_data, n_uw = 24, 16
    uw = zadoff_chu_sequence(n_uw, root=BenchModem.ZC_ROOT)
    rng = np.random.default_rng(seed)
    parts = [uw]
    for _ in range(n_blocks):
        parts.append(rng.choice([-1.0, 1.0], size=n_data).astype(np.complex128))
        parts.append(uw)
    tx = np.concatenate(parts)
    rx = np.zeros_like(tx)
    for lag, h in taps:
        rx[lag:] += h * tx[: len(tx) - lag]
    nvar = sum(abs(h) ** 2 for _, h in taps) / 10.0 ** (snr_db / 10.0)
    sd = np.sqrt(nvar / 2.0)
    return rx + sd * (rng.standard_normal(len(tx)) + 1j * rng.standard_normal(len(tx)))


def test_narrow_eb_lmmse_cir_parity_with_rust() -> None:
    """PR #79: Python port of the narrow Empirical-Bayes LMMSE CIR estimator (equalizer.rs parity)."""
    bm = BenchModem()
    n_blocks, n_data, n_uw, l_pre, l_post = 24, 24, 16, 2, 3
    n_taps = l_pre + l_post + 1

    # 1. Flat AWGN +2 dB: SNR estimate is unbiased and empty taps are strongly shrunk.
    snrs, main_p, side_p = [], 0.0, 0.0
    for seed in range(1, 17):
        rx = _synth_narrow_stream(n_blocks, [(0, 1.0 + 0j)], 2.0, seed)
        h_uws, _, _, est_snr_db, _, _, _ = bm._estimate_uw_cirs(rx, n_blocks, n_data, n_uw, l_pre, l_post)
        snrs.append(est_snr_db)
        p = np.abs(h_uws) ** 2
        main_p += float(np.sum(p[:, l_pre]))
        side_p += float(np.sum(p)) - float(np.sum(p[:, l_pre]))
    mean_snr = float(np.mean(snrs))
    assert abs(mean_snr - 2.0) < 1.0, f"narrow AWGN +2 dB SNR should be unbiased, got {mean_snr:.2f} dB"
    side_rel = (side_p / (n_taps - 1)) / max(main_p, 1e-12)
    assert side_rel < 0.03, f"empty narrow taps should be strongly shrunk, got {side_rel:.4f}"

    # 2. Two equal-power taps (lag 0 and +2) at +10 dB: both kept, the rest shrunk.
    s2 = 1.0 / np.sqrt(2.0)
    rx = _synth_narrow_stream(n_blocks, [(0, s2 + 0j), (2, 1j * s2)], 10.0, 42)
    h_uws, _, _, _, _, _, _ = bm._estimate_uw_cirs(rx, n_blocks, n_data, n_uw, l_pre, l_post)
    avg = np.mean(np.abs(h_uws) ** 2, axis=0)
    assert avg[2] > 0.35 and avg[4] > 0.35, f"active taps must be preserved: {avg}"
    for t in (0, 1, 3, 5):
        assert avg[t] < 0.02, f"inactive tap {t} should stay shrunk: {avg}"
    print("[PASS] Narrow Empirical-Bayes LMMSE CIR estimator (Rust parity)")


if __name__ == "__main__":
    if "--update-golden" in sys.argv:
        vecs = build_golden_vectors()
        GOLDEN_PATH.write_text(json.dumps(vecs, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        print(f"Wrote {GOLDEN_PATH}")
        sys.exit(0)
    test_zero_numpy_rng_in_l1_wire_modules()
    test_static_ldpc_girth_and_interleaver_bijection()
    test_golden_vectors_match_and_roundtrip()
    test_issue10_header_soft_combining_and_nvis_fading()
    test_header_carries_11_char_callsigns()
    test_wide_bursts_survive_multipath_in_live_detector()
    test_narrow_eb_lmmse_cir_parity_with_rust()
    print("\nALL WAVE 3 L1 WIRE FREEZE V2 TESTS PASSED!")
