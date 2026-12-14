# `open-hf-2800` Master Project Roadmap & Phase Tracker

This document consolidates the physical-layer, simulation, RF bench validation, networking, and frontier-mode phases across [`docs/02-architecture-plan.md`](02-architecture-plan.md), [`docs/04-design-rationale.md`](04-design-rationale.md), and [`docs/06-upper-layers-and-networking.md`](06-upper-layers-and-networking.md) into a single milestone and exit-criteria tracker.

> **Host policy:** Keep `ghostwheel` (laptop) build-free — author code, docs, unit tests, and plots locally, and run heavy Monte Carlo sweeps or native builds on `random`.

---

## Status Overview

| Phase | Scope | Status | Primary Artifacts |
| :--- | :--- | :---: | :--- |
| **Phase 0** | Regulatory envelope, architecture, rationale, primers & interactive browser sandbox | **Done** | `docs/01`–`06`, `sandbox/hf_modulation_sandbox.html` |
| **Phase 1A** | Core Python/NumPy sim: `UW-SC-FDE` (APSK + Turbo-FDE) vs. `W-OFDM` (QAM), Rapp PA −43 dBc calibration (design target, stricter than the rule), Watterson + Middleton Class A QRN | **Done** | `sim/open_hf_sim/`, `sim/results/` |
| **Phase 1B** | Complete sim matrix: `OTFS` Delay-Doppler receiver (NVIS/Auroral), kurtosis-gated adaptive QRN blanker, `2×2 Dual-Pol HF MIMO` | **Done** | `sim/open_hf_sim/waveforms/otfs.py`, `mimo_sc_fde.py`, `sim/results/fig5`–`6` |
| **Phase 2** | Bench RF loopback toolchain: async ZC/chirp preamble sync, CFO/SRO tracking, 1.5 kHz USB-DATA WAV/IQ TX-RX CLI, real rig dummy-load tests | **Verified (IC-7300 → IC-705 G0–G7 10.5 kbps PASS)** | `bench/ohf_bench.py`, `bench/ic7300_tx.py`, `bench/open_hf_bench/` |
| **Phase 3** | Live on-air prototype: cross-platform audio/PTT daemon (`sounddevice`/PipeWire + `flrig`/`rigctld`/CI-V/RTS), Type-II IR-HARQ + ACM, § 97.119 ID, L2 Link API, Profile 1 & Operator Guide | **Live Two-Rig RF Verified (IC-7300 ↔ IC-705 G6 9 kbps)** | `pyproject.toml`, `modem/`, `docs/08-operator-setup-guide.md` |
| **Phase 4** | **Compiled Native Core, GUI/TUI Clients, Auto-Updater, Benchmark Scorecard & Packaging:** Rust core (`ohf-phy`, `ohf-l2`, `ohf-rig`, `ohf-modemd`), `ohf-bench`/`ohf-scorecard`, native GUI (`ohf-gui`) & TUI (`ohf-tui`), cross-platform one-click auto-updater, headless `systemd` service, and 5-target cross-platform releases | **In Progress (`v0.5.0` Core + `v0.5.1` Updater/TUI Done; `v0.5.2` Roundtable & QSY Next)** | `native/crates/ohf-*`, `packaging/`, `.github/workflows/release.yml` |
| **Phase 5** | Public wire spec (RFC), Profile 2 (`ohf-ipd` Split-TCP PEP + ROHC/SCHC + Part 97 firewall), Profile 3 (Cleartext DTN / BPv7), deep-SNR beacons & on-air OTFS / 2×2 MIMO | **Planned** | RFC spec, `ohf-ipd`, DTN CL, SDR frontier modes |

---

## Detailed Phase Breakdown & Exit Criteria

### Phase 0 — Architecture, Regulatory Envelope & Interactive Sandbox *(Done)*
- [x] Document US FCC Part 97 rules post–Jan 8, 2024 (`01-regulatory-envelope.md`: 2.8 kHz cap, 500 Hz ACDS, −43 dBc spurious, § 97.119 ID, § 97.309(a)(4) / § 97.113(a)(4) openness).
- [x] Define baseline `UW-SC-FDE + APSK + QC-LDPC + IR-HARQ` architecture, Tier 1 SSB vs. Tier 2 SDR ladder, and design rationale (`02`–`05`).
- [x] Define Layer 2 Link API and Upper-Layer Profiles 1–3 (`06-upper-layers-and-networking.md`).
- [x] Build interactive browser baseband DSP & real-time USB audio sandbox (`sandbox/hf_modulation_sandbox.html`).

---

### Phase 1 — Quantitative RF/DSP Simulation Suite (`sim/`)

#### Phase 1A — Baseline `UW-SC-FDE` vs. `W-OFDM` *(Done)*
- [x] Modular pure-Python/NumPy package (`sim/open_hf_sim/`) with unit & physics test suite (`sim/tests/test_suite.py`).
- [x] Exact Rapp SSPA backoff calibration (`pa.py`) enforcing a $\le -43.2\text{ dBc}$ ACPR design target and $<2.8\text{ kHz}$ OBW in simulation ($<500\text{ Hz}$ for narrow `G0`) under 100 W PEP for Tier 1 Class AB vs. Tier 2 DPD.
- [x] ITU-R F.1487 Watterson channels (`awgn`, `quiet`, `moderate`, `disturbed`, `nvis`) + Middleton Class A QRN + pre-FFT blanking.
- [x] Real $N=576$ dual-diagonal QC-LDPC ($R=1/3..5/6$) + blind UW LMMSE CIR estimation + 3-pass Iterative Turbo-FDE vs. Wiener-interpolated `W-OFDM`.
- [x] Full 12-scenario sweep on `random` (`run_on_random.sh`) confirming:
  - **1.8×–2.4×** more clean average TX Watts for `UW-SC-FDE` vs. `W-OFDM` at −43 dBc ACPR.
  - **+112% to +173%** net goodput gain across 0 to +24 dB PEP-referenced SNR (10.5 kbps clean AWGN Tier 2 ceiling).
  - **+24%** Turbo-FDE throughput gain over 1-pass Linear MMSE on ITU-R Disturbed (+24 dB).
  - Identified two concrete engineering targets for Phase 1B: (1) kurtosis-gated adaptive QRN blanking to prevent high-SNR peak clipping, and (2) severe-Doppler NVIS plateau (~3.6 kbps) motivating OTFS.

#### Phase 1B — `OTFS` Receiver, Adaptive QRN Blanker & `2×2 Dual-Pol MIMO` *(Done)*
- [x] **Kurtosis-Gated Adaptive Pre-FFT Blanker (`blanker.py`):** Measures complex excess kurtosis ($\kappa_{\text{ex}} \ge 2.5$ gate) to engage impulse soft-clipping only when heavy-tailed QRN is present — preserving +10 to +14 dB QRN recovery while eliminating high-SNR peak clipping (`5,325` vs. `5,400 bps` at +30 dB).
- [x] **Full `Zak-OTFS` Delay-Doppler Receiver (`waveforms/otfs.py`):** 2,400 baud RRC front-end, 64×9 Delay-Doppler grid (576 data symbols), 25 Hz Zadoff-Chu pilot strips with non-periodic Catmull-Rom cubic time-varying CIR interpolation, and full-frame matrix-free CG-LMMSE equalization.
- [x] **High-Doppler Crossover Benchmark:** Added Severe Auroral (`auroral`: 4.0 ms, 6.0 Hz Doppler) alongside Disturbed NVIS (4.0 ms, 3.0 Hz) on `random` (2,193 cells, 125.3 s). Quantified the exact crossover: `UW-SC-FDE` dominates up to ~1–2 Hz Doppler (`6,712` vs. `4,300 bps` on Moderate Tier 2), `Zak-OTFS` overtakes at +26 dB on 3 Hz NVIS (`4,300` vs. `3,600 bps`), and `Zak-OTFS` delivers **2.3×** higher throughput on 6 Hz Severe Auroral (`4,133` vs. `1,800 bps` ceiling).
- [x] **`2×2 Dual-Pol HF MIMO` (`waveforms/mimo_sc_fde.py`):** Tier 2 SDR dual-polarization (50 W + 50 W = 100 W total station PEP, orthogonal 40-sym ZC UWs, vectorized 2×2 MMSE/Turbo-FDE, Kronecker $\rho=0.25$) reaching **16,208 bps** on AWGN, **6,875 bps** on Quiet, and **7,936 bps** on Moderate inside the simulated 2.8 kHz / −43 dBc design mask.
- [x] **Exit criteria:** Full 14-scenario sweep completed on `random`, Figs 1–6 rendered and verified, all Phase 1A + 1B unit/physics tests passing.

---

### Phase 2 — Bench RF Loopback & Async Sync Prototype (`bench/`) *(Software Toolchain Done; Ready for Shack RF)*
- [x] **Async Acquisition & Tracking (`bench/open_hf_bench/sync.py`):** Dual-chirp CAZAC Zadoff-Chu preamble (thumbtack ambiguity function, ±250 Hz CFO capture) verified at **100% $P_d$ @ −12 dB (Narrow)** and **100% $P_d$ @ −8 dB (Wide)** with **0/50** noise false alarms, plus periodic UW fine CFO (<0.1 Hz error) and soundcard SRO tracking/resampling.
- [x] **Self-Describing Framing & § 97.119 ID (`bench/open_hf_bench/framing.py`):** 24-byte (192-bit) rugged $\pi/2$-BPSK $R=1/3$ header carrying gear, payload length, mandatory ASCII callsign, and CRC-16, followed by Turbo-FDE QC-LDPC payload blocks with CRC-32.
- [x] **USB-DATA Audio & Direct I/Q Loopback CLI (`bench/ohf_bench.py`):** 48 kHz mono WAV (1,500 Hz analytic Hilbert USB passband, >100 dB image rejection) and 19.2 kHz `.cf32` I/Q `tx` / `rx` / `loopback` / `analyze` / `verify-sync` commands plus 4-panel diagnostic report PNG (`diagnostics.py`).
- [x] **Synthetic Hostile Rig Validation (`bench/tests/test_bench.py`):** Verified bit-exact CRC-32 decode across `G0`–`G6` WAV/I/Q roundtrips and hostile loopback (dual 6th-order IIR SSB filters with ~2.5 ms group-delay ripple + Class AB PA + Moderate multipath + +125 Hz CFO + +60 ppm SRO + QRN).
- [x] **Bench Hardware Verification — Real RF Loopback (IC-7300 → Dummy Load → IC-705 8 kHz SD WAV, 14.100 MHz `USB-D`):**
  - Transmitted `G0` (100 bps Narrow), `G2` (1,800 bps QPSK), `G4` (5,400 bps 16-APSK), `G6` (9,000 bps 64-APSK), and **`G7` (10,500 bps uncompressed 128-APSK $R=5/6$)** via CI-V (`bench/ic7300_tx.py`) at 40% PipeWire drive (zero ALC).
  - Uncovered and solved real shack **120 Hz linear-PSU hum (`4.7°` PM + `1.1%` AM at −27 dBc)** via an F-test-gated blind UW-only harmonic canceller (`modem.py`), unlocking **`G7` 18/18 LDPC / 1,050 B bit-exact (`CRC-32 PASS`, −23.0 dB EVM, +26.3 dB EstSNR)**.
- [x] **Wideband RF IMD3 / ACPR Skirt Verification (Required Pre-Beta Gate — Before Wider On-Air Use):**
  - [x] 26 dB bandwidth and adjacent-channel splatter of G4/G7/N3/G0 on an IC-7300 across **160 m, 80 m, 40 m, 20 m, and 10 m** (minimum power to 100 W and into ALC), plus harmonics on 80 m/20 m/10 m ([13](13-spectrum-results.md), [14](14-part97-spectrum-compliance.md)).
  - [x] Per-station self-check: peer-reported EVM confirms the transmitter (`tx_quality.py`), calibrated against the IC-7300 within ±0.4 dB on wide G4 (−9.0 dB gap) and measured on narrow N3/G0 (−5.7 to −7.3 dB gap).
  - [x] Far skirt and spurious domain from ±3 kHz to ±30 kHz with the IC-705 stepped direct-sampling receiver (`bench/ic705_far_skirt.py`): −101 to −107 dBc/Hz at ±10 kHz (worst discrete peak −78.7 dBc vs. −43 dBc limit), adding only +1–2 Hz to the 26 dB bandwidth (2,635 Hz at 100 W; 2,707 Hz at 45 W).
  - [ ] Calibrate the EVM-to-splatter offset on additional radio models (Yaesu, Kenwood, Elecraft, an SDR with DPD) during multi-operator beta trials, and log mechanical relay T/R turnaround latency.

---

### Phase 3 — Live On-Air Prototype & Upper-Layer Profile 1 *(Software Verified; Ready for On-Air Trials)*
- [x] **Layer 2 ARQ & Framing Engine (`modem/open_hf_l2/`):** 5G-NR-style Extended QC-LDPC Type-II IR-HARQ (`RV0` 576b + 50%-length `RV1`/`RV2` +288b incremental parity + `RV3` Chase refresh), rugged `SACK` feedback bursts, closed-loop ACM (`G0`–`G7`) with hysteresis, compact 6-byte callsign+SSID addressing, `zstd`/`zlib` cross-version capability negotiation, and central **47 CFR § 97.119** periodic + EOT ID enforcement.
- [x] **Cross-Platform Daemon & Continuous Preamble RX (`modem/ohf_daemon.py`, `rig_io.py`, `pyproject.toml`):** One-command `pip install` (`ohf-daemon`, `ohf-chat`, `ohf-file`), Windows/Linux/macOS `SoundDeviceBackend` + Linux PipeWire + UDP loopback, universal PTT (`flrig`, Hamlib `rigctld`, serial `RTS`/`DTR`, cross-platform CI-V, `vox`), `--calibrate-tx` zero-ALC helper, and continuous sliding-window ZC preamble RX detector (acquires bursts down to −12 dB SNR with zero energy-squelch blind spots).
- [x] **Profile 1 Clients & Operator Documentation (`ohf_chat.py`, `ohf_file.py`, `ohf_qso.py`, `winlink_shim.py`, `docs/08-operator-setup-guide.md`):** Interactive UTF-8/emoji chat (`URGENT` Stream #1), resumable SHA-256 file transfer (`STREAM_RESUME`), async rapid QSO/POTA/SOTA client (`ohf-qso`), Pat/Winlink P2P VARA-compatible dual-port TCP TNC shim (`8300`/`8301` with `VERSION`/`COMPRESSION`/`LISTEN`/`BW500`→`N1`–`N3`/`PTT`/`BUSY`/in-flight `BUFFER` tracking for 1-to-1 Pat P2P & private `linbpq` gateways), and a complete ham operator & Pat P2P setup guide.
- [x] **End-to-End Verification (`modem/tests/test_phase3.py`):** Passed over modulated HF Watterson + CFO + SRO + live QSB fade, sliding-window weak-signal preamble RX, `zstd`/`zlib` negotiation, TCP L2 API, Winlink B2F TNC shim, and live two-daemon 48 kHz UDP audio file transfer.
- [x] **Two-Rig Local RF Verification (`IC-7300` ↔ `IC-705`, Dec 1, 2026):** Full live two-station RF QSO (`ghostwheel`/IC-7300 `NT7S-1` ↔ `random`/IC-705 `NT7S-2`, 14.100 MHz `USB-D` on dummy loads) — 100% first-shot `rv=0` decode (zero retries), live ACM climb `CONNECT → G4 → G5 → G6 (9,000 bps)`, `SNR +22.4 to +27.2 dB`, **`EVM −22.1 to −24.5 dB`**, blind `Hum=60Hz` auto-cancellation, **URGENT Stream `#1` chat preempting a live `README.md` (4,893 B) file transfer mid-stream**, bidirectional zero-command auto-inbox (`SHA-256 PASS` both ways), and automatic § 97.119 EOT `ID_FRAME`.
- [x] **Compact Binary `SACK`, TX Watchdog & `StreamID` Registry (`rig_io.py`, `frames.py`, `link_engine.py`, `telemetry.py`):** Replaced verbose CBOR `SACK` (79 B / 1.73 s at `G1`) with a compact **25-byte binary `SACK`** (0.61 s at `G2` when SNR ≥ +8 dB — **~3× faster turnaround**!), added an independent **`PttWatchdog` TOT thread** (`--tx-timeout 15` s + `atexit` unkey) & dead-peer auto-disconnect, added UTC JSONL field-trial logging (`--log-dir`) + capped failed-burst WAV capture (`--save-failed-wavs`) + startup RX audio self-check, and locked in the canonical 1-byte **`StreamID` Well-Known Application Registry (`0..255`)** + `CONNECT`/`CONN_ACK` capability (`caps`) discovery (moving `WinlinkTncShim` to `StreamID.WINLINK = 5`).
- [x] **500 Hz High-SNR Gears (`N1`–`N3`), Multi-Slot RX, Rapid QSO (`ohf-qso`), Micro-Beacons & APRS iGate Primitives *(Live Two-Rig RF Verified Dec 2, 2026)*:** Added 500 Hz narrowband gears **`N1` (300 bps QPSK)**, **`N2` (600 bps 8-PSK)**, and **`N3` (900 bps 16-APSK)** (<500 Hz OBW, `FLAG_NARROW` ACDS ACM), **`MultiSlotBurstDetector`** (4 simultaneous 500 Hz channels `600/1150/1700/2250 Hz` using a single shared Hilbert baseband + >90 dB Kaiser FIR channel filtering + preamble right-edge guard), **L1 Header-Only Micro-Beacons** (2.66 s Narrow / 0.45 s Wide carrying 6-char grid + dBm + `BeaconCaps`) + UW **multipath delay spread & Doppler coherence** in unified `SPOT_RX` + CAT dial-frequency polling (`flrig`/`rigctld`/CI-V), **`StreamID.QSO (10)`** + **`StreamID.APRS (11)`**, promiscuous `SET_MONITOR`, LBT + backoff + `DGRAM_CANCEL`, connectionless Chase `rv=3` repeats, named anycast (`APRS`/`IGATE`/`#TALKGROUP`), stateless 1-shot `FLAG_ACK_REQ` `SACK` + `(src, seq)` dedup, incremental UTF-8/emoji stream decoding, and the async POTA/SOTA/Contest **`ohf-qso`** client (`s 1..4` slot shorthand, auto-matched `w <CALL>`, live `[GEAR @SLOT]` prompt, ADIF 3.1.4 logging). Verified live over IC-7300 ↔ IC-705 RF across all 4 slots (`600/1150/1700/2250 Hz`) for both `G0` micro-beacons and bidirectional `N2` QSOs (+20.3 to +31.8 dB SNR, −22.3 dB EVM).
- [x] **Group Chat / Roundtable Mode & Shared-Channel MAC *(implemented in Rust core `v0.5.2`)*:** Named broadcast talkgroups (`/join #PNWNET` over `DGRAM` using existing broadcast addressing), Virtual Carrier Sense (NAV from overheard bursts to mitigate HF hidden nodes), CSMA/CA backoff, FLAMP-style multicast bulletin fills (`StreamId::Bulletin = 13`), and attended-only 1-hop skip-zone relay (`StreamId::Relay = 14`).
- [x] **Fail-Safe CAT QSY Handshake (`QSY_REQ` / `QSY_ACK`) *(implemented in Rust core `v0.5.2`)*:** Move active 1-to-1 sessions off shared calling channels (`±3` to `±15 kHz` same-band auto-QSY via `flrig` / `rigctld` / CI-V / Kenwood) or across bands as propagation shifts (**cross-band QSY requires explicit operator confirmation or a pre-configured `auto_bands` antenna/ATU whitelist**), with automatic fallback rollback to the original frequency if the new slot is noisy or dead within `fallback_sec`.
- [ ] **On-Air Field Trials (Multi-Operator Beta):** Benchmark live NVIS (80m/40m) and skywave (20m/15m/10m) goodput, turnaround efficiency, and weak-signal 500 Hz ACDS fallback across diverse transceivers & OSes.
- [ ] **Exit criteria:** Sustained two-station on-air file/email/chat sessions across NVIS and skywave with logged SNR vs. goodput curves matching simulation within ~2–3 dB.

---

### Phase 4 — Compiled Native Core, GUI/TUI Clients & Gateway Services
- [x] **Native Rust Core (`ohf-phy`, `ohf-l2`, `ohf-rig`, `ohf-modemd`):** Ported the complete L1 PHY (`UW-SC-FDE` + Turbo-FDE + QC-LDPC/IR-HARQ + hum canceller + QRN blanker + CW ID), L2 engine (`0x32` Wire v2 + Part 97 compliance + `AutoFileReceiver`), `cpal` 48 kHz audio + `fix11` BUSY detector + CAT/PTT + TOT watchdog, and `ohf-modemd` daemon (`:7350` API, `:7351` `OHFT`, `:8300/:8301` Winlink TNC, `:8100` KISS) into pure Rust.
- [x] **Bit-Exact Golden Vector & Live Cross-Stack Parity:** Validated `ohf-phy` and `ohf-rig` BUSY detector bit-for-bit against Python golden vectors (`golden_l1_l2_v2.json`, `busy_replay_golden.json`) and verified live bidirectional 48 kHz UDP interop (`ohf-modemd` ↔ `ohf-daemon`) in CI (`test_rust_python_interop.py`).
- [x] **Native Desktop GUI (`ohf-gui`) & Multi-Platform Packaging:** Shipped unified GitHub Releases for Windows x64 (`.exe`/`.zip` with Hamlib, zero Python/PortAudio), Linux x86_64 (`.deb`/`.AppImage`/`.tar.gz` + `ohf-modemd.service`), Arch Linux/Omarchy (`.pkg.tar.zst` + `packaging/arch/PKGBUILD`), Linux ARM64 Raspberry Pi (`.deb`/`.tar.gz`), and macOS ARM64 (`.dmg`/`.tar.gz`).
- [x] **Virtual-Time HF Channel Benchmark, Live Operator Coaching & Skywave ACM (`ohf-bench` / `ohf-gui` / `ohf-l2`):** Added a 27-scenario virtual-time QSO simulator, passive ZC-UW WAV channel sounder, 4-rung Gap-to-Capacity on-air grader (`ohf-report-*.zip` → Shannon / PPV / Genie-PHY / Genie-L2 / Digital Twin), live `H(f)` passband sparkline, channel-health strip, `TX DRIVE HOT` / windowed `NARROW IF FILTER` coaching pills, post-QSO efficiency summary, CW/carrier QRM notcher with low-entropy fallback, and 20m skywave weak-signal `N1` bridge + asymmetric SACK + collision-avoidance fixes (`docs/18`, `docs/19`).
- [x] **`v0.5.1` — Cross-Platform One-Click Auto-Updater, Native `ohf-tui` & Multi-Radio Calibration Telemetry:**
  - Cross-platform in-app one-click auto-updater (`ohf-app::updater`) verified against `SHA256SUMS.txt` on Windows (`.exe` installer / portable `.zip`), Linux (`.AppImage` atomic self-replace, `pkexec` `.deb`/Arch `.pkg.tar.zst` upgrade with fallback, portable `.tar.gz`), and macOS (`.app` bundle swap with rollback).
  - Native keyboard-first terminal UI **`ohf-tui`** (`ratatui`/`crossterm`) sharing `ohf-app` with a compiler-enforced GUI ↔ TUI parity contract (`ohf-app::parity`), default remote-attach mode for SSH/Raspberry Pi daemons (`--local` for supervised standalone operation), bundled across all 5 release targets.
  - Multi-radio EVM calibration telemetry recording live CAT rig identity (`cat_rig_model` / `cat_rig_name` from `rigctld`, FLRIG `rig.get_xcvr`, CI-V, and Kenwood/Flex CAT) in `tx_check_report`, `tx_check_confirmed`, `shutdown`, and `ohf-report-*.zip` (reported only while CAT is live; CI-V and Kenwood/Flex names are derived from the configured address/port).
- [x] **`v0.5.2` — Regional Bandplan Profiles, Shared-Channel MAC, `#TALKGROUP` Roundtable & Fail-Safe Coordinated CAT QSY (Rust-Only):**
  - [x] **Country & Regional Bandplan Profiles (`profiles/`, `ohf-proto::bandplan`, `ohf-l2`, `ohf-modemd`, `ohf-app`, `ohf-gui`, `ohf-tui`):** Layered TOML bandplan & regulatory profiles (`us-fcc`, `uk-rsgb`, `iaru-r1`, `iaru-r2`, `iaru-r3`, `unrestricted`), statutory `legal` vs. advisory `bandplan` enforcement tiers (with 1-click **Switch to 500 Hz Narrow** coaching pill and opt-in strict `--enforce-bandplan`), per-profile Wide/Narrow calling presets & station ID intervals, local `.toml` import + **Duplicate & Customize**, and SHA-256-verified GitHub profile catalog refresh.
  - [x] **Shared-Channel MAC, `#TALKGROUP` Roundtable & FLAMP-Style Multicast Bulletins (`ohf-proto`, `ohf-l2`, `ohf-modemd`, `ohf-app`, `ohf-gui`, `ohf-tui`):** Virtual Carrier Sense (NAV from overheard third-party bursts/frames) + slotted CSMA/CA backoff on shared-channel datagrams, named `#TALKGROUP` roundtable broadcast chat, attended-only 1-hop skip-zone relay (`StreamId::Relay = 14`, deduped, randomized backoff + relay suppression, hard-blocked in `--unattended`), and FLAMP-style multicast bulletins with missing-block fill requests (`StreamId::Bulletin = 13`, ≤ 64 KiB, SHA-256 verified, attended-only TX).
  - [x] **Fail-Safe Coordinated CAT QSY (`QSY_REQ` `0x0B` / `QSY_ACK` `0x0C`, `ohf-proto`, `ohf-l2`, `ohf-modemd`, `ohf-app`, `ohf-gui`, `ohf-tui`):** Session-isolated 2-phase coordinated CAT QSY with LBT-gated target probing, automatic atomic fallback rollback to original frequency/mode within `fallback_sec`, regional bandplan legal & advisory checks, and explicit cross-band confirmation unless whitelisted in `auto_bands`.
- [ ] **`v0.5.x` — Embedding & Performance:** C ABI shared library for third-party embedding and targeted SIMD optimization pass after field soak.

---

### Phase 5 — Open Spec Publication, IP Gateway, DTN & Frontier SDR Modes
- [ ] **Public Open Specification (RFC):** Publish complete wire format, FEC parity matrices, framing, and public `zstd` dictionary for **§ 97.309(a)(4)** compliance and independent third-party decoders.
- [ ] **Profile 2 (`ohf-ipd`):** User-space `tun0` IP gateway with Split-TCP PEP, ROHC/SCHC UDP/ICMP compression, and strict Part 97 outbound firewall (blocking OS chatter & encrypted transports under § 97.113(a)(4)).
- [ ] **Profile 3 (Cleartext Amateur DTN):** Bundle Protocol v7 convergence layer with store-and-forward custody transfer and optional Ed25519 authentication signatures (100% cleartext payload).
- [ ] **Deep-SNR WSPR-Class Propagation Mode & Spotter Bridges:** Optional ultra-low-rate coherent narrowband beacon mode targeting **−20 to −28 dB SNR** reach, plus turnkey `SPOT_RX` → PSKReporter IPFIX & `StreamID.APRS` → APRS-IS iGate bridge clients.
- [ ] **Tier 2 SDR Frontier Modes On Air:** Real-time `OTFS` disturbed-channel fallback (added to the native core) and coherent dual-channel SDR `2×2 Dual-Pol MIMO` trials.
