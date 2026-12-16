# open-hf-2800 HF Channel Benchmark & Gap-to-Capacity Suite (`ohf-bench`)

`ohf-bench` (`ohf-scorecard`) benchmarks two real `OpenHFLinkEngine` instances running in deterministic virtual time (`SimClock` + `EngineConfig::deterministic_seed`) across continuous-time ITU-R F.1487 Watterson multipath, Rapp SSPA PA nonlinearity, Middleton Class A impulsive QRN, slow QSB, CFO/SRO/mains hum, narrow SSB IF filters, and in-band CW QRM.

Every scenario is graded against a 4-rung theoretical hierarchy:

$$\text{Actual L2} \le \text{Genie-L2 (Half-Duplex)} \le \text{Genie-PHY (IR-HARQ)} \le \text{Shannon Fading Capacity (RX)}$$

---

## Running the Tiered Suites

> Note: On `ghostwheel`, build and run Rust targets on `random` via `native/build_on_random.sh`.

```bash
# 1. Fast CI smoke (4 scenarios, ~8 s)
ohf-scorecard sim --suite fast

# 2. Core canonical suite (12 scenarios, ~26 s — default)
ohf-scorecard sim --suite core

# 3. Hardware, propagation & QRM stress suite (6 scenarios, ~20 s)
ohf-scorecard sim --suite stress

# 4. Complete extended baseline (all 26 scenarios: 12 core + 6 stress + 8 backlog, ~80 s)
ohf-scorecard sim --suite extended --md-out report.md --html-out report.html --json-out report.json

# Run any single scenario with per-burst telemetry trace
ohf-scorecard sim --scenario qsb_deep_fade_survival --verbose
```

On-air QSO grading, Digital Twin replay, and passive ZC-UW WAV sounding (accepts either raw `.jsonl` logs or exported `ohf-report-*.zip` diagnostics bundles directly — automatically extracting `logs/*.jsonl` and station Maidenhead grids from `report.json`):

```bash
# Grade paired (or single-ended) on-air JSONL logs or ohf-report-*.zip bundles
ohf-scorecard score --log-a ohf-report-NT7S.zip --log-b ohf-report-W7AW.zip --html-out qso.html

# Digital Twin replay directly from diagnostic zip bundles
ohf-scorecard twin --log-a ohf-report-NT7S.zip --log-b ohf-report-W7AW.zip

# Passive channel sounding from a 48 kHz USB-DATA recording -> replayable empirical trace
ohf-scorecard sound --wav rx_capture.wav --out empirical_trace.json
ohf-scorecard sim --scenario itur_moderate_20db --empirical empirical_trace.json

# One-sided or paired on-air field-trial capture helper (records WAV + live NOAA SWPC + qso_meta.toml)
python3 scripts/capture_field_trial.py --list-sources
python3 scripts/capture_field_trial.py --source pipewire --device <rig-source> --freq-mhz 14.105 --grid-a CN85ic --grid-b CN87uq --duration 90
python3 scripts/capture_field_trial.py --source import --wav ~/Downloads/kiwi_7088.wav --freq-mhz 7.088 --grid-a CN85ic --grid-b DN06
```

---

## Scenario Catalog (26 Scenarios Across 4 Tiers)

### Tier 1 — Core Canonical Suite (`--suite core` / `--suite full`, 12 scenarios)
The `*` marks the 4 scenarios included in `--suite fast` (at half payload size for CI).

| # | Scenario | Mode | Path / Impairment Profile | Purpose |
| -: | :--- | :---: | :--- | :--- |
| 1* | `awgn_high_28db` | OHF2800 | AWGN +28 dB PEP, Tier 1 Class AB | Peak `G5 → G7` ramp & `DATA_BURST` framing ceiling |
| 2 | `awgn_mid_18db` | OHF2800 | AWGN +18 dB PEP, Tier 1 Class AB | Clean mid-SNR `G3/G4` ACM stability |
| 3 | `awgn_weak_5db` | OHF2800 | AWGN +5 dB PEP, Tier 1 Class AB | Immediate `CONN_ACK` downshift from unproven `G2 → G1` |
| 4 | `itur_quiet_22db` | OHF2800 | ITU-R Quiet (0.5 ms, 0.1 Hz), +22 dB PEP | Slow selective notches + 3-pass Turbo-FDE |
| 5* | `itur_moderate_20db` | OHF2800 | ITU-R Moderate (1.0 ms, 0.5 Hz), +20 dB PEP | Mid-latitude skywave workhorse |
| 6 | `itur_disturbed_18db` | OHF2800 | ITU-R Disturbed (2.0 ms, 1.0 Hz), +18 dB PEP | Deep multipath + Type-II IR-HARQ |
| 7 | `nvis_40m_3hz_20db` | OHF2800 | 40m NVIS (4.0 ms, 3.0 Hz), +20 dB PEP | Fast Doppler coherence cap vs. high SNR |
| 8 | `auroral_6hz_22db` | OHF2800 | Severe Auroral (4.0 ms, 6.0 Hz), +22 dB PEP | Extreme flutter (`G2` Doppler ceiling) |
| 9* | `summer_40m_qrn_18db` | OHF2800 | Moderate + Summer 40m QRN ($A=0.02, \gamma=0.05$) | Adaptive impulsive QRN blanker |
| 10 | `asymmetric_100w_vs_qrp` | OHF2800 | +22 dB PEP A→B vs. +9 dB PEP B→A (Moderate) | Asymmetric reverse SACK bottleneck & robust retry |
| 11 | `qsb_deep_fade_survival` | OHF2800 | Moderate +22 dB PEP, -14 dB step fade (`t=12..26 s`) | Fade survival, NACK robustness, post-fade recovery |
| 12* | `narrow_500hz_moderate` | OHF500 | 500 Hz Moderate +14 dB PEP (`G0..N3`) | 30m / § 97.221(c)(2) ACDS narrowband efficiency |

### Tier 2 — Hardware, Propagation & QRM Stress Suite (`--suite stress`, 6 scenarios)

| # | Scenario | Mode | Path / Impairment Profile | Purpose |
| -: | :--- | :---: | :--- | :--- |
| S1 | `periodic_qsb_20s` | OHF2800 | Moderate +22 dB PEP + 12 dB p-p sinusoidal QSB (20 s) | Continuous Faraday-rotation QSB; tests ACM phase-lag hunting |
| S2 | `overdriven_alc_pa_28db` | OHF2800 | AWGN +28 dB PEP, `PaPreset::OverdrivenAlc` | Verifies PA EVM caps gear below `G7` & triggers automated hardware diagnosis |
| S3 | `cfo_sro_hum_shack_stress` | OHF2800 | Moderate +20 dB + ±180 Hz CFO, ±120 ppm SRO, 60 Hz hum | Older rig VFO offset + cheap USB dongle clock drift + ground-loop hum |
| S4 | `sub_zero_g0_fallback` | OHF2800 | AWGN +5 dB PEP with -9 dB deep fade (`t=6..40 s`) | Wide→`G0` 400-baud survival fallback & recovery to `G1` |
| S5 | `narrow_if_filter_2200hz` | OHF2800 | Moderate +22 dB + 2.2 kHz 4th-order Butterworth IF (-80 Hz) | Misconfigured narrow SSB crystal/DSP IF filter roll-off & group delay |
| S6 | `inband_cw_qrm` | OHF2800 | Moderate +20 dB + 18 WPM CW QRM (+420/-380 Hz, +10 dB SIR) | Survival through an active Morse station inside the 2.8 kHz passband |

### Tier 3 — Additional Extended Real-World Scenarios (`--suite extended`, +8 scenarios = 26 total)

| # | Scenario | Mode | Path / Impairment Profile | Purpose |
| -: | :--- | :---: | :--- | :--- |
| B1 | `puresignal_dpd_24db` | OHF2800 | Moderate +24 dB PEP, `PaPreset::Tier2Dpd` | Quantifies PureSignal / DPD OBO reduction at fixed PEP |
| B2 | `severe_storm_80m_qrn` | OHF2800 | Disturbed +18 dB + Severe Storm QRN ($A=0.01, \gamma=0.01$) | Heavy 80m/160m thunderstorm static crashes & blanker resilience |
| B3 | `longpath_echo_5ms` | OHF2800 | 2-tap 5.0 ms echo (0.8 Hz Doppler), +20 dB PEP | Exceeds wide 2400-baud `l_post=11` (4.58 ms) equalizer span; tests `G0` hold |
| B4 | `weak_500hz_pota_qrp` | OHF500 | 500 Hz Moderate +5 dB PEP (-1.3 dB RX SNR) | Weak-signal POTA/SOTA 30m `N1 ↔ G0` survival floor |
| B5 | `lbt_qrm_busy_hold` | OHF2800 | Moderate +20 dB Wide session + 15 s external QRM window (`t=10..25 s`) | LBT channel-busy hold recovery & Gap 3D attribution (Wide sessions keep passband LBT while Connected; narrow sessions defer only to bursts on their own slot, #62) |
| B6 | `part97_cw_id_compliance` | OHF2800 | Moderate +20 dB, `cw_id_enabled=true` (35 s interval) | Quantifies § 97.119 periodic + EOT CW station ID air-time tax |
| B7 | `bidirectional_chat_during_file` | OHF2800 | Moderate +20 dB, A→B 8 KB file + 3 B→A urgent chats | Stream multiplexing, urgent preemption, and bidirectional SACK telemetry |
| B8 | `awgn_g7_34db` | OHF2800 | AWGN +34 dB PEP, Tier 1 Class AB (+26.7 dB RX SNR) | Exercises top-gear `G6`/`G7` ramp & steady-state raw incompressible ceiling |

---

## Notable Engineering Findings From the Extended Suite

1. **In-Band CW / Carrier QRM Notcher (`inband_cw_qrm`):** Adding a dual-gated Welch PSD narrowband notcher (`suppress_narrowband_qrm` in `ohf-phy::hum` and Python `BenchModem._suppress_narrowband_qrm`, zero wire changes, zero false positives on clean or 4.0 ms equal-amplitude multipath) boosted `inband_cw_qrm` from **409 bps → 1,188 bps (+190.5%)** and cut effective $E_b/N_0$ by **4.7 dB** (+21.2 → +16.5 dB).
2. **Equalizer Span Horizon (`longpath_echo_5ms`):** Wide 2400-baud L1 Wire v2 uses `l_pre = 3, l_post = 11` (`4.58 ms` post-cursor span), which covers ITU-R NVIS/Auroral (`4.0 ms`) cleanly, while a `5.0 ms` trans-equatorial echo falls 0.42 ms outside `l_post`. Narrow 400-baud `G0` (`l_post = 3` = `7.5 ms`) decodes the same echo at `+21 dB` SNR; holding `G0` when `delay_spread_ms >= 2.25 ms` prevents `G0 ↔ G1` ping-pong on extreme long-path echoes.
3. **Misconfigured Narrow IF Filter (`narrow_if_filter_2200hz`):** The 3-pass Turbo-FDE absorbed a causal 4th-order Butterworth 2.2 kHz IF filter offset by -80 Hz and still achieved `2,343 bps` (74.8% of Genie-L2) with 100% SHA-256 integrity.
4. **Automated TX Linearity Diagnosis (`overdriven_alc_pa_28db`):** On an overdriven ALC PA at +28 dB PEP, ACM stayed capped below `G7` (`4,145 bps`, 89.9% Genie-L2) and `ohf-scorecard` automatically diagnosed `TX PA/ALC linearity ceiling (mean EVM -19.0 dB vs 25.1 dB SNR on flat channel)`.
5. **Closed-Loop ACM & HARQ Gains:** Fixing multipath EVM clamping, steady-state RV0 hysteresis, HARQ NACK double-downshifting, and fading/asymmetric SACK robustness boosted core throughput across fading paths by **+23% to +178%** (e.g., `nvis_40m_3hz_20db`: 859 → 2,393 bps; `awgn_mid_18db`: 1,306 → 2,443 bps; `itur_moderate_20db`: 1,233 → 2,159 bps; `qsb_deep_fade_survival`: 1,057 → 1,616 bps).

---

## Live Client & Operator Coaching (Shipped in v0.5.0 / v0.5.1)

The P0 telemetry hooks emitted by `ohf-modemd` (`h_profile_db`, `doppler_hz`, `blanked_frac`, `noise_var`, `evm_db`, `delay_spread_ms`) power four operator-facing coaching features in `ohf-app::coaching`, **shipped in `v0.5.0`** (and available in both `ohf-gui` and `ohf-tui` as of `v0.5.1`):

1. **Live "TX ALC / Audio Drive Too Hot" Coaching Pill *(Shipped in v0.5.0)*:** When the peer's SACK reports flat-channel EVM worse than SNR beyond the linearity guard (`delay_spread_ms < 0.15 ms`), surfaces a non-intrusive `TX DRIVE HOT` status hint (*"Peer reports TX EVM -19 dB at +25 dB SNR — back off TX drive / ALC"*).
2. **Live "Narrow Rig IF Filter" Detector + 16-Bar Passband Sparkline *(Shipped in v0.5.0)*:** Inspects `ch_h_profile_db` across a rolling burst window, alerts operators (`NARROW IF FILTER`) when outer passband edges stay monotonically rolled off while the center stays flat, and renders a live 16-bin `H(f)` passband sparkline in the GUI/TUI RF deck.
3. **Live Channel-Health Strip *(Shipped in v0.5.0)*:** Displays live `Doppler (Hz)`, `Delay Spread (ms)`, and `QRN Blanked (%)` in the HUD so operators immediately see *why* ACM is holding `G2`/`G3` vs. climbing to `G5`/`G7`.
4. **In-App Post-QSO Gap-to-Capacity Summary *(Shipped in v0.5.0)*:** Computes a post-QSO efficiency line (*"Achieved X% of channel ceiling, L2 Eb/N0 = +Y dB"*) directly in `ohf-app` and includes it in exported `ohf-report-*.zip` bundles.
5. **Multi-Radio EVM Calibration Telemetry *(Shipped in v0.5.1)*:** `tx_check_report`, `tx_check_confirmed`, `startup`, `shutdown`, and `report.json` automatically record live CAT transceiver identity (`cat_rig_model`, `cat_rig_name`) alongside dial frequency and peer-reported EVM so field reports across Yaesu, Kenwood, Elecraft, FlexRadio, and Icom rigs build a multi-radio EVM-to-splatter dataset automatically.
6. **Future L1 v3 / v0.6 PHY Notes:** Optional QSB oscillation-damping heuristic (if field trials show cyclic HARQ churn under strong periodic Faraday QSB) and revisiting wide-mode `l_post` span if L1 wire geometry is ever revised beyond v2.
