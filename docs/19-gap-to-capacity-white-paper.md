# Closing the Gap to Capacity on Amateur HF Channels: Deterministic Virtual-Time Simulation, Passive ZC-UW Sounding, and a Four-Rung Efficiency Framework for `open-hf-2800`

**Project:** `open-hf-2800` (v0.5.0 Native Rust Core — `ohf-bench` / `ohf-scorecard`)  
**Date:** December 2026  
**Target Audience:** Amateur radio protocol designers, RF/DSP engineers, and HF propagation researchers  
**Companion Operator Guide:** [18-channel-benchmark-and-scorecard-guide.md](18-channel-benchmark-and-scorecard-guide.md) | **Scenario Catalog:** [benchmark-scenarios.md](benchmark-scenarios.md)

---

## Abstract

Historically, amateur high-frequency (HF) data modems have been evaluated through real-time soundcard loopback trials over two or three static Watterson channel presets, yielding empirical throughput (*bps vs. SNR*) lookup tables. While useful for coarse comparison, such tables cannot answer the central engineering question of a real over-the-air contact: *for a given frequency-selective fading channel, power-amplifier linearity constraint, impulsive noise environment, and half-duplex transceiver turnaround, how close did a two-station QSO get to the physical information-theoretic limit, and which specific subsystem caused the remaining loss?*

This paper presents the design, mathematical formulation, and experimental validation of `ohf-bench` (`ohf-scorecard`), an open-source, pure-Rust benchmarking and diagnostic framework built for the `open-hf-2800` HF data modem (designed for the post-2024 FCC 47 CFR § 97.307(f)(3) 2.8 kHz emission envelope and § 97.221(c)(2) 500 Hz ACDS sub-bands). The framework unifies three capabilities: (1) a deterministic, lockstep virtual-time simulator executing two full `OpenHFLinkEngine` and `HarqPhyModem` stacks across continuous-time ITU-R F.1487 Watterson fading, Rapp solid-state power amplifier (SSPA) nonlinearity, Middleton Class A impulsive QRN, slow QSB, CFO/SRO/mains hum, causal 4th-order Butterworth SSB IF filtering, and keyed in-band CW interference at 100×–500× wall-clock speed; (2) a four-rung **Gap-to-Capacity** mathematical hierarchy bridging ergodic frequency-selective Shannon capacity, Polyanskiy–Poor–Verdú (PPV) finite-blocklength bounds, IR-HARQ Genie-PHY, half-duplex Genie-L2, and actual SHA-256-verified L2 goodput with automated loss-budget attribution; and (3) a passive Zadoff–Chu Unique Word (ZC-UW) channel sounder and **Digital Twin** replayer that grade real on-air QSOs directly from exported diagnostic bundles (`ohf-report-*.zip`) and USB-DATA WAV recordings. Across a 26-scenario benchmark suite using strictly incompressible payloads, the framework exposed six concrete physical-layer and link-layer bottlenecks whose remediation improved fading-channel goodput by **+23.3% to +190.5%** (reducing effective L2 $E_b/N_0$ by up to **4.7 dB**) while maintaining 100% end-to-end SHA-256 integrity.

---

## 1. Introduction & Motivation

The January 2024 revision of FCC 47 CFR § 97.307(f)(3) replaced the legacy 300-baud HF symbol-rate cap in the United States with a **2.8 kHz occupied bandwidth limit**, enabling modern single-carrier and multicarrier amateur waveforms to compete directly in spectral efficiency with commercial and defense HF modems. `open-hf-2800` exploits this regulatory envelope using a Unique-Word Single-Carrier Frequency-Domain Equalization (`UW-SC-FDE`) physical layer paired with concentric APSK constellations, short-block (`N = 576`) quasi-cyclic LDPC codes, Type-II incremental-redundancy HARQ (IR-HARQ), and a closed-loop half-duplex ARQ link engine.

Designing a high-throughput HF waveform is only half the engineering problem. Validating that two real stations actually approach the theoretical ceiling on a dynamic ionospheric path is substantially harder because throughput losses compound across four distinct domains:

1. **Fundamental Information Theory & Waveform Geometry:** Discrete concentric constellations, finite-blocklength (`N = 576`) coding dispersion, Unique Word (UW) pilot overhead, and equalizer noise enhancement across Rayleigh spectral notches.
2. **Half-Duplex RF Hardware & Framing Physics:** Preamble acquisition, L1/L2 headers, reverse `SACK` air time, relay/PTT turnaround delays ($2 T_{\text{PTT}}$), and ionospheric flight time ($2 T_{\text{prop}}$).
3. **Closed-Loop Link-Control Dynamics:** Adaptive Coding and Modulation (ACM) upshift lag, false downshifts during multipath notches, HARQ retry churn, lost `SACK` timeouts, Listen-Before-Talk (LBT) busy holds, and § 97.119 station identification.
4. **Station & RF-Chain Defects:** Overdriven Class AB power amplifiers / ALC compression, misconfigured narrow SSB IF filters (< 2.8 kHz), receiver AGC pumping, soundcard clock drift (SRO), and mains hum.

Conventional amateur modem benchmarks collapse all four domains into a single scalar (*bps at a nominal SNR*). When a modem delivers 1,233 bps on an ITU-R Moderate channel at +13.4 dB RX SNR, a raw throughput table gives no indication whether 1,233 bps is 95% of what physics permits or whether a subtle ACM clamping bug is silently discarding 40% of available capacity.

`ohf-bench` resolves this ambiguity by treating **gap-to-capacity decomposition** as a first-class engineering instrument—both offline in deterministic simulation and post-hoc on real on-air contacts.

---

## 2. Prior Art & Positioning

`open-hf-2800`'s benchmark framework stands on the shoulders of four distinct technical traditions in amateur, scientific, and defense HF communications, while closing an integration gap that none of them addresses in a single open toolchain:

| Tradition / System | Primary Focus | Key Strengths | Gap Addressed by `ohf-bench` / `ohf-scorecard` |
| :--- | :--- | :--- | :--- |
| **WSJT-X Family** (K1JT, K9AN, G4WJS, et al.) [1, 2] | Weak-signal fixed-rate synchronous messaging (JT65, WSPR, FT8, FT4, FST4, Q65) | Gold-standard amateur information-theoretic analysis against AWGN Shannon & finite-blocklength bounds; open-source Watterson simulators (`ft8sim`, `q65sim`, `fst4sim`); global WSPRnet / PSK Reporter telemetry. | One-way fixed-length frames; no closed-loop bidirectional ARQ/IR-HARQ, no adaptive modulation gearbox, no half-duplex L2 loss budgeting. |
| **Codec 2 & FreeDV** (VK5DGR, et al.) [3] | Open-source HF digital voice (FreeDV 1600, 700D/E, 2020, RADE) | Rigorous open-source HF DSP culture (`ch` Watterson simulator, LDPC PER curves vs. theory, repeatable over-the-air WAV capture/replay). | Primarily streaming one-way voice; lacks closed-loop bidirectional ARQ/HARQ throughput decomposition and multi-rung L2 attribution. |
| **HF ARQ Modems & PathSim / IONOS** (PACTOR-3/4, VARA HF, WINMOR/ARDOP, FreeDATA) [4, 5, 6] | Half-duplex adaptive HF data transfer | Practical two-modem evaluation over real-time audio-loopback Watterson emulators (PathSim by AE4JY, IONOS) and Winlink on-air speed tables. | Real-time loopback requires wall-clock minutes per run; proprietary modems lack inspectable internals; produces raw *bps* tables without Shannon/PPV/Genie-L2 ceilings or passive CIR extraction from QSO bursts. |
| **HamSCI** (W2NAF & citizen-science community) [7] | Ionospheric physics & propagation observation (PSWS, Grape, TangerineSDR) | Rigorous Doppler/delay sounding correlated with NOAA SWPC geomagnetic indices, GIRO ionosondes, WSPR, and RBN. | Focuses on geophysical observation rather than closing the loop into an adaptive data modem's Shannon efficiency and L2 control-loop loss budget. |
| **Defense HF Standards & Testbeds** (STANAG 4539/5066, MIL-STD-188-110C/D) [8, 9] | 3 kHz and wideband military adaptive HF data | Combines Watterson / Vogler–Hoffmeyer channel emulation, sounding, replay, and efficiency analysis. | Relies on proprietary / ITAR-restricted toolchains and expensive dedicated RF channel-emulation hardware; inaccessible to amateur operators. |

`ohf-bench` brings defense-grade channel emulation, information-theoretic gap decomposition, passive channel sounding, and space-weather-contextualized Digital Twin replay into an MIT-licensed, zero-hardware-dependency Rust crate runnable on commodity amateur workstations.

---

## 3. Waveform Context & Deterministic Virtual-Time Architecture

### 3.1 Frozen Layer 1 Wire v2 (`UW-SC-FDE`) Parameters

All benchmarks execute the exact production Rust physical layer (`ohf-phy`, bit-exact with the Python reference implementation) and production Layer 2 state machine (`ohf-l2`). Layer 1 Wire v2 (`0x42`) operates at complex baseband sample rate $f_{s,\text{bb}} = 19{,}200\text{ Hz}$ (USB audio carrier $f_c = 1{,}500\text{ Hz}$):

- **Wide mode (`OHF2800`):** Symbol rate $R_s = 2{,}400\text{ Bd}$, RRC roll-off $\alpha = 0.15$ (26 dB bandwidth $\le 2{,}800\text{ Hz}$), block structure $N_{\text{data}} = 96$ data symbols + $N_{\text{UW}} = 32$ CAZAC Zadoff–Chu Unique Word symbols (`ZC_ROOT = 5`, $N_{\text{blk}} = 128$, block duration $T_b = 53.33\text{ ms}$, pilot efficiency $\eta_{\text{UW}} = 96/128 = 0.75$). Time-domain LMMSE equalizer tap span: $l_{\text{pre}} = 3$, $l_{\text{post}} = 11$ (15 taps total; post-cursor horizon $11 / 2400 = 4.583\text{ ms}$).
- **Narrow mode (`OHF500` / `G0` survival):** Symbol rate $R_s = 400\text{ Bd}$, RRC roll-off $\alpha = 0.25$ (26 dB bandwidth $\le 500\text{ Hz}$), block structure $N_{\text{data}} = 24$ + $N_{\text{UW}} = 16$ ($N_{\text{blk}} = 40$, block duration $T_b = 100.0\text{ ms}$, $\eta_{\text{UW}} = 24/40 = 0.60$). Equalizer tap span: $l_{\text{pre}} = 1$, $l_{\text{post}} = 3$ (post-cursor horizon $3 / 400 = 7.50\text{ ms}$).
- **FEC & Type-II IR-HARQ:** Systematic QC-LDPC with codeword length $N = 576$ bits (lifting factor $Z = 24$), rate-compatible 288-bit incremental-redundancy extensions (`RV0`–`RV3`), and 3-pass Turbo-FDE soft interference cancellation.
- **Gear Ladder (`GEAR_LADDER` & `NARROW_GEAR_LADDER`):**

| Gear | Mode | Modulation | LDPC Rate | Nominal PHY Rate (bps) | Keep Floor `min_snr_db` (dB) | Upshift Threshold (dB) | Max `DATA_BURST` App Bytes |
| :---: | :---: | :--- | :---: | ---: | ---: | ---: | ---: |
| `G0` | Narrow 400 Bd | $\pi/2$-BPSK | $1/3$ | 80 | −10.0 *(0.0 in OHF500)* | −99.0 | 48 |
| `G1` | Wide 2400 Bd | $\pi/2$-BPSK | $1/3$ | 600 | −2.0 | 0.0 | 256 (`128 × 2`) |
| `G2` | Wide 2400 Bd | QPSK | $1/2$ | 1,800 | +4.5 | +6.5 | 1,024 (`256 × 4`) |
| `G3` | Wide 2400 Bd | 8-PSK | $2/3$ | 3,600 | +10.0 | +12.0 | 1,792 (`448 × 4`) |
| `G4` | Wide 2400 Bd | 16-APSK | $3/4$ | 5,400 | +14.5 | +16.5 | 3,200 (`640 × 5`) |
| `G5` | Wide 2400 Bd | 32-APSK | $3/4$ | 6,750 *(7,500 nom.)* | +18.5 | +20.5 | 4,160 (`832 × 5`) |
| `G6` | Wide 2400 Bd | 64-APSK | $5/6$ | 9,000 | +21.5 | +23.0 | 4,800 (`960 × 5`) |
| `G7` | Wide 2400 Bd | 128-APSK | $5/6$ | 10,500 | +24.0 | +25.5 | 6,480 (`1080 × 6`) |
| `N1` | Narrow 400 Bd | QPSK | $1/2$ | 240 | +5.0 | +6.5 | 96 (`96 × 1`) |
| `N2` | Narrow 400 Bd | 8-PSK | $2/3$ | 480 | +10.0 | +11.5 | 320 (`160 × 2`) |
| `N3` | Narrow 400 Bd | 16-APSK | $3/4$ | 720 | +14.0 | +15.5 | 448 (`224 × 2`) |

### 3.2 Lockstep Virtual-Time Harness (`SimClock` + `DuplexHfLink`)

Real-time HF channel simulators block on audio hardware or `sleep()` calls; simulating 26 multi-minute QSOs would take over an hour and remain nondeterministic due to OS thread jitter. Instead, `ohf-l2` abstracts time behind a `Clock` trait (`SystemClock` in production, `SimClock` in simulation) and seeds internal protocol jitter via `EngineConfig::deterministic_seed`.

```mermaid
flowchart TD
    CLK["Shared SimClock (Virtual RF Time t)"] --> LOOP["Synchronous Lockstep Tick Loop"]
    LOOP -->|"run_tick(ZERO)"| A["Station A: OpenHFLinkEngine\n(Seeded L2 + ACM + HARQ)"]
    LOOP -->|"run_tick(ZERO)"| B["Station B: OpenHFLinkEngine\n(Seeded L2 + ACM + HARQ)"]
    A <-->|"L2RigBackend Trait (TX IQ / RX Burst)"| LINK["DuplexHfLink\n(Asymmetric A->B & B->A PathProfiles)"]
    LINK <-->|"Continuous Phase Indexed by t"| B
    LINK -->|"BurstChannelTruth\n(True SNR, |H(t,f)|^2, PA EVM, tau, fd)"| REC["Ground-Truth Recorder"]
    LOOP -->|"Idle? Jump t -> min(next_timer_deadline, busy_end)"| CLK
    REC --> CAP["4-Rung Gap-to-Capacity Scorecard"]
```

When Station A transmits a burst at virtual time $t$, `DuplexHfLink`:
1. Advances `SimClock` by the configured PTT turnaround $T_{\text{PTT}}$ plus exact burst air time $T_{\text{burst}}$ and propagation flight time $T_{\text{prop}}$.
2. Passes the 19.2 kHz complex baseband IQ burst through the directional RF impairment pipeline (Section 4) indexed by continuous RF time $t_0$.
3. Records an exact `BurstChannelTruth` snapshot (true PA OBO/EVM, time-averaged channel power spectrum $|H(t,f)|^2$, true instantaneous SNR, post-blanker SNR, RMS delay spread, and Doppler spread).
4. Enqueues the impaired burst into Station B's virtual receiver buffer, which runs the **unmodified production `HarqPhyModem::decode_harq_baseband`**.
5. When neither station has pending TX or RX work (e.g., waiting for an ACK timeout or external LBT busy window), the loop queries `eng_a.next_timer_deadline()` and `eng_b.next_timer_deadline()` and jumps `SimClock` directly to the earliest deadline + 1 ms with zero wall-clock sleeping.

To guarantee that every reported throughput measures pure RF/L2 efficiency rather than payload entropy, the harness generates deterministic pseudorandom payloads (`Rng64`) and explicitly sets `compress = Some(false)` on `send_stream_data`. End-to-end delivery is verified by `AutoFileReceiver` SHA-256 hash comparison. The entire 26-scenario extended suite executes in ~80 seconds on a single workstation CPU (~150× faster than real time) with bit-for-bit repeatability.

---

## 4. Physical Channel, Transceiver, and Environmental Models

For each directional burst $x[n]$ transmitted at virtual RF time $t_0$ with sample period $T_s = 1 / f_{s,\text{bb}}$, `DuplexHfLink` synthesizes the received complex baseband signal through the following cascaded physical stages:

### 4.1 Rapp Solid-State Power Amplifier (SSPA) Nonlinearity & Part 97 Backoff

The unit-RMS baseband waveform is scaled to input backoff $\text{IBO}_{\text{dB}}$ relative to saturation amplitude $A_{\text{sat}} = 1.0$ (where $A_{\text{sat}}^2$ corresponds to rated PEP) so $u[n] = x[n] \cdot A_{\text{sat}} 10^{-\text{IBO}_{\text{dB}}/20}$. Each sample with envelope $r = |u[n]|$ and normalized amplitude $r_n = r / A_{\text{sat}}$ undergoes the Rapp AM/AM and AM/PM transfer function [10]:

$$y_{\text{PA}}[n] = u[n] \cdot \left(1 + r_n^{2p}\right)^{-\frac{1}{2p}} \exp\!\left(j\,\frac{\alpha_\phi r_n^{q_1}}{1 + (r_n / \beta_\phi)^{q_2}}\right)$$

Three calibrated hardware presets (plus an ideal linear bypass) model real amateur transmitters:
- **`Tier1ClassAb`** (100 W Class AB SSB transceiver, IC-7300 / FT-991A class): $p = 2.2$, $\alpha_\phi = 0.12\text{ rad}$, $\beta_\phi = 0.85$, $q_1 = q_2 = 4.0$, gear-dependent Part 97 IBO from $5.78\text{ dB}$ (`G0`) to $7.42\text{ dB}$ (`G7`).
- **`Tier2Dpd`** (100 W SDR with PureSignal digital predistortion): $p = 12.0$, $\alpha_\phi = 0$, gear-dependent IBO from $3.12\text{ dB}$ (`G0`) to $4.65\text{ dB}$ (`G7`), recovering ~2.7 dB of average TX power at identical PEP.
- **`OverdrivenAlc`** (misadjusted rig driven +6.0 dB above clean IBO into ALC compression): $p = 1.8$, $\alpha_\phi = 0.30\text{ rad}$, $\beta_\phi = 0.70$, $q_1 = q_2 = 3.0$, producing ~−19 dB nonlinear distortion EVM.

Output backoff ($\text{OBO}_{\text{dB}} = -10\log_{10}\mathbb{E}[|y_{\text{PA}}|^2]$) and true nonlinear distortion EVM are measured directly against the minimum-MSE complex linear gain $g_{\text{opt}} = \mathbb{E}[y_{\text{PA}} u^*] / \mathbb{E}[|u|^2]$:

$$\text{EVM}_{\text{PA,dB}} = 10\log_{10}\!\left(\frac{\mathbb{E}\!\left[|y_{\text{PA}} - g_{\text{opt}} u|^2\right]}{\mathbb{E}\!\left[|g_{\text{opt}} u|^2\right]}\right)$$

### 4.2 Continuous-Time ITU-R F.1487 Watterson Multipath Fading

Ionospheric skywave propagation is modeled as an $L$-path tapped delay line with independent complex Gaussian tap gains $g_\ell(t)$ having Gaussian Doppler power spectral density $S(f) \propto \exp(-f^2 / (2\sigma_f^2))$, where ITU-R F.1487 defines Doppler spread $f_d = 2\sigma_f$ [11, 12]:

$$y_{\text{ch}}(t) = \sum_{\ell=1}^{L} \sqrt{P_\ell}\, g_\ell(t)\, y_{\text{PA}}(t - \tau_\ell), \qquad \sum_{\ell=1}^{L} P_\ell = 1$$

Each tap gain is synthesized via a continuous-time sum of $M = 64$ unit-amplitude complex sinusoids whose Doppler frequencies $f_{\ell,m} = \sigma_f z_m$ are drawn from stratified zero-mean, unit-variance standard-normal quantiles $z_m = \Phi^{-1}\!\left((m + 0.5)/M\right)$ (randomly permuted per tap) with fixed random initial phases $\theta_{\ell,m} \sim \mathcal{U}[0, 2\pi)$:

$$g_\ell(t) = \frac{1}{\sqrt{M}} \sum_{m=1}^{M} \exp\!\left(j\,(2\pi f_{\ell,m} t + \theta_{\ell,m})\right)$$

Evaluating $g_\ell(t_0 + n T_s)$ directly against continuous virtual RF time $t_0$ preserves phase continuity across consecutive QSO bursts and `SACK`s without advancing state sample-by-sample during silent intervals. Sub-sample tap delays $\tau_\ell$ are applied causally via zero-padded FFT linear phase rotation. The exact time-averaged power transfer function across $K$ baseband frequency bins $f_k \in [-B/2, +B/2]$ is recorded analytically for Rung 1 capacity integration:

$$\overline{|H(f_k)|^2} = \frac{1}{N_{\text{obs}}} \sum_{n} \left|\sum_{\ell=1}^{L} \sqrt{P_\ell}\, g_\ell(t_n)\, e^{-j 2\pi f_k \tau_\ell}\right|^2$$

The true RMS delay spread is $\tau_{\text{rms}} = \sqrt{\sum_\ell P_\ell (\tau_\ell - \bar{\tau})^2}$, where $\bar{\tau} = \sum_\ell P_\ell \tau_\ell$. For an equal-power two-tap ITU-R preset with tap spacing $\Delta\tau$, $\tau_{\text{rms}} = \Delta\tau / 2$.

### 4.3 Slow QSB, RF Clock/Hum Impairments, SSB IF Filtering, and In-Band CW QRM

- **Slow QSB Attenuation:** Per-sample linear amplitude envelope $10^{\Delta_{\text{QSB}}(t)/20}$ supporting static, sinusoidal Faraday fading ($\Delta_{\text{QSB}}(t) = -\frac{D}{2}[1 - \cos(2\pi t / T_{\text{QSB}} + \phi_0)]$), raised-cosine step fades, linear dawn/dusk ramps, and piecewise-linear empirical SNR traces.
- **CFO, SRO, and Mains Hum:** Fractional sample-rate resampling by $1 + \text{SRO}_{\text{ppm}} \times 10^{-6}$, carrier frequency rotation $\exp(j 2\pi f_{\text{CFO}} t)$, and multiplicative supply ripple $1 + d_{\text{hum}} \sin(2\pi f_{\text{hum}} t)$.
- **Causal 4th-Order Butterworth SSB IF Filter:** Models misconfigured narrow transceiver crystal/DSP filters (e.g., 2.2 kHz passband with asymmetric $-80\text{ Hz}$ center offset $f_{\text{off}}$) via baseband frequency shift, two cascaded bilinear-transformed complex biquad sections with exact 4th-order Butterworth damping factors $d_1 = 2\cos(\pi/8) \approx 1.84776$ and $d_2 = 2\cos(3\pi/8) \approx 0.76537$ at cutoff $f_c = B_{\text{IF}}/2$, and frequency unshift. Its exact analytical magnitude-squared response $|H_{\text{IF}}(f)|^2 = \left[1 + (|f - f_{\text{off}}| / f_c)^8\right]^{-1}$ multiplies $\overline{|H(f_k)|^2}$ in Rung 1.
- **In-Band Keyed CW QRM:** Continuous-time 18 WPM Morse interferer at offset $f_{\text{CW}}$ with raised-cosine key-click shaping (5 ms edges) and PEP-referenced Signal-to-Interference Ratio $\text{SIR}_{\text{PEP}}$.

### 4.4 Middleton Class A Impulsive Atmospheric QRN

Noise power per complex sample at $f_{s,\text{bb}}$ is anchored to PEP in the standard $B_{\text{ref}} = 2{,}500\text{ Hz}$ HF reference bandwidth:

$$\sigma_{\text{nom}}^2 = \frac{A_{\text{sat}}^2}{B_{\text{ref}}\, 10^{\text{SNR}_{\text{PEP,dB}}/10}} \cdot f_{s,\text{bb}}$$

For atmospheric lightning noise, each sample draws a Poisson impulse multiplicity $m \sim \text{Poisson}(A)$ (capped at $m_{\max} = 12$) with Gaussian-to-impulsive variance ratio $\gamma = \sigma_G^2 / \sigma_I^2$ [13]. In canonical `TotalPower` mode ($\mathbb{E}[|w|^2] = \sigma_{\text{nom}}^2$):

$$w[n] \mid m \sim \mathcal{CN}\!\left(0,\; \sigma_{\text{nom}}^2\,\frac{m/A + \gamma}{1 + \gamma}\right), \qquad \sigma_{\text{floor}}^2 = \sigma_{\text{nom}}^2\,\frac{\gamma}{1 + \gamma}$$

Canonical presets are `Summer40m` ($A = 0.02$, $\gamma = 0.05$) and `SevereStorm` ($A = 0.01$, $\gamma = 0.01$). Crucially, because `open-hf-2800`'s receiver includes an adaptive impulsive blanker that excises rare high-amplitude lightning spikes while leaving the lower Gaussian background floor $\sigma_{\text{floor}}^2$ intact, the harness tracks both the total-noise SNR and a **signal-aware post-blanker SNR** (accounting for blanking threshold relative to signal+floor power and capped at $+6\text{ dB}$ above total-noise SNR for Genie-PHY/Genie-L2 calibration).

### 4.5 Offline Propagation & Space-Weather Context

For on-air QSO grading (`ohf-scorecard score`), `ohf-bench::prop` computes an offline climatological reference envelope without external binaries:
- **Path & Geomagnetic Geometry:** Great-circle distance $d_{\text{km}}$ and path midpoint $(\phi_m, \lambda_m)$ from Maidenhead locators; centered-dipole geomagnetic latitude $\Phi_m$ using the IGRF-13 north geomagnetic pole ($80.65^\circ\text{ N}, -72.68^\circ\text{ E}$):
  $$\sin \Phi_m = \sin \phi \sin \phi_p + \cos \phi \cos \phi_p \cos(\lambda - \lambda_p)$$
- **Geomagnetic Regime Classifier:** Maps $(|\Phi_m|, K_p, d_{\text{km}}, f_{\text{MHz}})$ to the expected ITU-R F.1487 preset (`Auroral` if $|\Phi_m| \ge 60^\circ$ or $|\Phi_m| \ge 54^\circ \land K_p \ge 5$; `Nvis` for $d < 450\text{ km}, f \le 10.5\text{ MHz}, K_p \ge 3$; `Disturbed` for $K_p \ge 5$; `Moderate` for $K_p \ge 3$ or NVIS; else `Quiet`).
- **Skywave Link Budget Proxy & ITU-R P.372 Noise:** Combines multi-hop slant-range free-space path loss (F2 virtual height $260\text{ km}$ day / $320\text{ km}$ night), solar D-layer non-deviative absorption scaling as $(1 + 0.003(\text{SFI} - 70))\cos^{0.75}(\chi) / (f_{\text{MHz}} + 1.4)^2$, geomagnetic storm absorption proportional to $\max(K_p - 2, 0)$, and ITU-R P.372 atmospheric/man-made/galactic noise floors (`quiet_rural`, `rural`, `residential`, `city`) [14], reporting 10th/50th/90th percentile SNR bounds.
- **Optional VOACAP Cross-Check (`--voacap`):** If external `voacapl` [15] is installed on `PATH`, `ohf-scorecard` optionally invokes it for monthly-median comparison. `voacapl` is deliberately *never* bundled (avoiding Fortran/data packaging complexity) and is treated strictly as secondary climatology—because monthly medians cannot capture real-time geomagnetic storms, sporadic-E, or instantaneous fading, whereas the 4-rung capacity scorecard measures the **actual instantaneous channel observed during the QSO**.

---

## 5. The Four-Rung Gap-to-Capacity Mathematical Framework

To rigorously separate fundamental physics from protocol and implementation losses, every simulated or on-air QSO is evaluated across four nested capacity rungs:

$$R_{\text{Actual,L2}} \le C_{\text{Genie,L2}} \le C_{\text{Genie,PHY}} \le C_{\text{Shannon,RX}} \le C_{\text{Shannon,PEP}}$$

### 5.1 Rung 1: Ergodic Frequency-Selective Fading Shannon Capacity

Given occupied bandwidth $B$ ($2{,}400\text{ Hz}$ wide or $400\text{ Hz}$ narrow), received average SNR inside $B$, $\text{SNR}_{\text{occ}} = \text{SNR}_{\text{ref}} \cdot (B_{\text{ref}} / B)$, and normalized channel power bins $\tilde{P}_k = \overline{|H(f_k)|^2} / \left(\frac{1}{K}\sum_{j=0}^{K-1} \overline{|H(f_j)|^2}\right)$, Rung 1A computes the ergodic fading Shannon capacity [16, 17]:

$$C_{\text{Shannon,RX}} = \frac{B}{K} \sum_{k=0}^{K-1} \log_2\!\left(1 + \text{SNR}_{\text{occ}}\,\tilde{P}_k\right) \quad [\text{bps}]$$

Rung 1B ($C_{\text{Shannon,PEP}}$) evaluates the same integral at rated PEP ($\text{SNR}_{\text{PEP,occ}}$), quantifying the unavoidable power cost of PA backoff (OBO) required to meet Part 97 spectral purity.

### 5.2 Rung 2A: Polyanskiy–Poor–Verdú Finite-Blocklength Ceiling

Short-block HF bursts (`N = 576` QC-LDPC bits) cannot achieve asymptotic Shannon capacity without finite-blocklength dispersion loss. Applying the Polyanskiy–Poor–Verdú (PPV) normal approximation [18] for a complex AWGN channel with SNR $\gamma$, complex channel dispersion $V(\gamma)$, target block error rate $\epsilon = 10^{-2}$, UW pilot efficiency $\eta_{\text{UW}}$, and approximate complex symbols per codeword $n = 576 / \text{clamp}(\log_2(1 + \gamma), 1, 7)$:

$$V(\gamma) = \frac{\gamma(\gamma + 2)}{(\gamma + 1)^2}\,(\log_2 e)^2$$

$$R^*(n, \epsilon) = \log_2(1 + \gamma) - \sqrt{\frac{V(\gamma)}{n}}\,Q^{-1}(\epsilon) + \frac{\log_2 n}{2n}$$

$$C_{\text{PPV}} = \frac{B\,\eta_{\text{UW}}}{K} \sum_{k=0}^{K-1} R^*\!\left(n, \epsilon;\, \gamma\,\tilde{P}_k\right)$$

### 5.3 Rung 2B: IR-HARQ Genie-PHY Ceiling

Rung 2B models an omniscient physical-layer oracle constrained to `open-hf-2800`'s exact frozen gear ladder. First, an effective post-equalizer SINR combines thermal noise, transmitter PA distortion floor, super-quadratic Doppler tracking/ICI degradation (calibrated to 3-pass Turbo-FDE behavior), and Rayleigh notch loss $\Delta_{\text{fade}}(\tau_{\text{rms}}) \in \{0, 1.0, 1.8, 2.0\}\text{ dB}$:

$$\text{SINR}_{\text{eff,dB}} = -10\log_{10}\!\left(\frac{1}{\text{SNR}_{\text{lin}}} + 10^{\text{EVM}_{\text{PA,dB}}/10} + c_1 (f_d T_b)^2 + c_2 (f_d T_b)^4\right) - \Delta_{\text{fade}}(\tau_{\text{rms}})$$

with $(c_1, c_2) = (0.45, 3.0)$ in wide mode ($T_b = 128/2400\text{ s}$) and $(0.60, 2.5)$ in narrow mode ($T_b = 0.100\text{ s}$). For each gear $g$ in the ladder, single-shot `RV0` decode probability follows a logistic waterfall calibrated to the QC-LDPC 50% cliff at $\gamma_{50}(g) = \text{min\_snr\_db}(g) - 1.8\text{ dB}$ (slope width $w = 1.6\text{ dB}$ fading, $0.75\text{ dB}$ flat):

$$p_{\text{ok}}(g) = \frac{1}{1 + \exp\!\left(-(\text{SINR}_{\text{eff,dB}} - \gamma_{50}(g)) / w\right)}$$

Accounting for half-length Type-II IR-HARQ `RV1` repairs (relative air-time factor $0.58$):

$$C_{\text{Genie,PHY}} = \max_{g \in \mathcal{G}} \begin{cases} \dfrac{R_{\text{PHY}}(g)}{1 + 0.58\,(1 - p_{\text{ok}}(g))}, & p_{\text{ok}}(g) \ge 0.15 \\[8pt] R_{\text{PHY}}(g)\,p_{\text{ok}}(g), & p_{\text{ok}}(g) < 0.15 \end{cases}$$

### 5.4 Rung 3: Half-Duplex Genie-L2 Ceiling

On a real half-duplex HF transceiver, every `DATA_BURST` carrying $B_{\text{app}}(g)$ application bytes (packed into $B_{\text{wire}}(g)$ wire bytes including L2 header, burst directory, and per-subframe headers) incurs exact `ohf-phy` air time:

$$T_{\text{burst}}(g, B_{\text{wire}}, \text{RV}) = \frac{N_{\text{pre}} + N_{\text{UW}} + (N_{\text{hdr\_blk}} + N_{\text{pay\_blk}}(g, B_{\text{wire}}, \text{RV}))\,N_{\text{blk}} + N_{\text{RRC}}}{R_s}$$

plus a reverse compact binary `SACK` duration $T_{\text{SACK}}(g_{\text{rev}})$ and round-trip hardware/propagation turnaround $T_{\text{RTT}} = 2 T_{\text{PTT}} + 2 T_{\text{prop}}$. Including expected IR-HARQ repair cycles:

$$T_{\text{cycle}}(g) = T_{\text{burst}}(g) + T_{\text{SACK}} + T_{\text{RTT}} + (1 - p_{\text{ok}}(g))\left(0.58\,T_{\text{burst}}(g) + T_{\text{SACK}} + T_{\text{RTT}}\right)$$

$$C_{\text{Genie,L2}} = \max_{g \in \mathcal{G}} \frac{8\,B_{\text{app}}(g)}{T_{\text{cycle}}(g)} \quad (\text{scaled by } p_{\text{ok}}(g) \text{ if } p_{\text{ok}}(g) < 0.15)$$

### 5.5 Rung 4: Actual L2 Goodput, Normalized Efficiencies, $E_b/N_0$, and Loss Attribution

Actual application goodput over transfer window $T_{\text{xfer}}$ is $R_{\text{Actual,L2}} = 8\,B_{\text{delivered}} / T_{\text{xfer}}$. The scorecard reports:

$$\eta_{\text{GenieL2}} = \frac{R_{\text{Actual,L2}}}{C_{\text{Genie,L2}}}, \qquad \eta_{\text{Shannon}} = \frac{R_{\text{Actual,L2}}}{C_{\text{Shannon,RX}}}, \qquad \left(\frac{E_b}{N_0}\right)_{\text{L2,dB}} = \overline{\text{SNR}}_{2500,\text{dB}} + 10\log_{10}\!\left(\frac{2500}{R_{\text{Actual,L2}}}\right)$$

The total shortfall $C_{\text{Shannon,RX}} - R_{\text{Actual,L2}}$ is partitioned into an itemized waterfall budget:
- **Gap 1 (PHY Coding, Modulation & UW Pilot):** $C_{\text{Shannon,RX}} - C_{\text{Genie,PHY}}$.
- **Gap 2 (Half-Duplex Turnaround, Preamble & Framing):** $C_{\text{Genie,PHY}} - C_{\text{Genie,L2}}$.
- **Gap 3A (ACM Under-Gear / Lag):** Weighted share of forward data air time transmitted below the instantaneous oracle gear.
- **Gap 3B (HARQ Repair & Retry Air Time):** Fraction of transfer time spent on failed `RV0` attempts and `RV1`–`RV3` repairs.
- **Gap 3C (ACK Timeout & Lost SACK Dead Air):** $N_{\text{timeout}} \cdot T_{\text{ack\_to}} / T_{\text{xfer}}$.
- **Gap 3D (LBT Busy Holds & § 97.119 Station ID):** $(T_{\text{busy}} + T_{\text{CW\_ID}}) / T_{\text{xfer}}$.
- **Residual L2 Overhead:** Remaining burst-sizing / protocol ramp-up margin (when raw component sums exceed $C_{\text{Genie,L2}} - R_{\text{Actual,L2}}$, Gaps 3A–3D are proportionally normalized).

Finally, `build_scorecard` runs an automated hardware sanity check: whenever the channel is flat and static ($\bar{\tau}_{\text{rms}} < 0.10\text{ ms}$ and $\bar{f}_d < 0.08\text{ Hz}$) yet receiver-measured post-EQ EVM is at least $3.5\text{ dB}$ worse than SNR ($-\overline{\text{EVM}}_{\text{dB}} < \overline{\text{SNR}}_{\text{dB}} - 3.5$), the scorecard flags **`TX PA/ALC linearity ceiling`**, distinguishing transmitter overdrive from multipath equalizer noise enhancement.

---

## 6. Passive ZC-UW Channel Sounding & On-Air Digital Twin Methodology

A distinctive property of `UW-SC-FDE` is that **every transmitted packet already embeds periodic CAZAC Zadoff–Chu Unique Words** every $53.33\text{ ms}$ (wide) or $100\text{ ms}$ (narrow). `ohf-scorecard` exploits this structure in two complementary ways:

### 6.1 Passive Channel Sounding from WAV Recordings (`ohf-scorecard sound`)

Given any 16-bit PCM USB-DATA WAV recording (captured from a local transceiver, a remote KiwiSDR, or a WebSDR via `scripts/capture_field_trial.py`):
1. The audio is downconverted to 19.2 kHz complex baseband (`usb_audio_to_baseband`).
2. Overlapping 10-second windows (6-second stride) run `acquire_preamble` to detect every `open-hf-2800` burst, decode the L1 header to determine burst length, derotate by total CFO, matched-filter, and refine earliest-path timing.
3. For each block $k = 0 \dots N_{\text{blk}}$, `estimate_uw_cirs` extracts the complex impulse response vector $\mathbf{h}_k \in \mathbb{C}^{L_{\text{eq}}}$ ($15$ taps wide, $5$ taps narrow), producing timestamped `CirSnapshot` entries.
4. `measure_uw_channel_metrics` measures RMS delay spread $\tau_{\text{rms}}$ and adjacent-UW temporal correlation $\rho = \left|\langle \mathbf{h}_k, \mathbf{h}_{k+1}\rangle\right| / (\|\mathbf{h}_k\|\,\|\mathbf{h}_{k+1}\|)$, inverting the Gaussian Doppler autocorrelation $\rho = \exp(-\frac{1}{2}(\pi f_d T_b)^2)$ to estimate Doppler spread:
   $$\hat{f}_d = \frac{\sqrt{-2\ln \rho}}{\pi T_b}$$
5. All silent off-burst segments (excluding burst spans with guard margins) are harvested into an empirical complex baseband **noise pool** (with measured excess kurtosis capturing real atmospheric impulsiveness).

The resulting `EmpiricalChannelTrace` JSON can be fed directly back into `ohf-scorecard sim --empirical trace.json`, allowing two virtual `OpenHFLinkEngine` instances to run full file transfers over the exact recorded ionospheric transfer function and real-band noise floor.

### 6.2 On-Air Diagnostic Grading & Digital Twin Replay (`score` & `twin`)

In production v0.5.0, both `ohf-modemd` (Rust) and `ohf-daemon` (Python) log per-burst P0 telemetry fields (`h_profile_db` [16-bin passband power profile], `doppler_hz`, `delay_spread_ms`, `evm_db`, `blanked_frac`, `noise_var`) into `ohf_session_*.jsonl`, bundled inside `ohf-gui`'s exported `ohf-report-*.zip` alongside `report.json` station metadata.

- **`ohf-scorecard score`** ingests either paired (`--log-a`, `--log-b`) or single-ended (`--log-a`) `.zip` bundles or `.jsonl` files, auto-synthesizes `QsoMetadata` from `report.json` hints when omitted, computes Rungs 1–4 directly from the observed `h_profile_db` and channel metrics, and overlays the offline geomagnetic propagation envelope.
- **`ohf-scorecard twin`** fits a continuous-time Watterson channel ($\Delta\tau = 2\bar{\tau}_{\text{rms}}$, $f_d = \bar{f}_d$), empirical piecewise-linear QSB SNR trace, PA preset (`OverdrivenAlc` if flat-channel EVM capping triggered, else `Tier1ClassAb`), and QRN preset (`Summer40m` if $\max(\text{blanked\_frac}) \ge 0.005$) from the real QSO logs, then replays the same transfer size in virtual time. The ratio $R_{\text{on-air}} / R_{\text{twin}}$ acts as a quantitative shack-health diagnostic: agreement within $80\%\text{–}125\%$ confirms physics-consistent operation, whereas ratios $< 80\%$ immediately flag unmodeled real-world impairments (receiver AGC pumping, narrow SSB IF group delay, audio buffer underruns, or unlogged QRM).

---

## 7. Experimental Validation & Engineering Case Studies

### 7.1 Complete 26-Scenario Verified Benchmark Baseline

Table 1 reports the complete verified baseline from `ohf-scorecard sim --suite extended` on `open-hf-2800` v0.5.0 (all 26 scenarios passed with **100% SHA-256 bit-exact payload integrity** using strictly **incompressible** pseudorandom bytes with `zstd` disabled):

| Scenario | Mode | RX SNR (dB) | $\tau_{\text{rms}}$ / $f_d$ | Rung 1: Shannon RX (bps) | Rung 2: Genie-PHY (bps) | Rung 3: Genie-L2 (bps) | Rung 4: Actual L2 (bps) | $\eta_{\text{GenieL2}}$ | $\eta_{\text{Shannon}}$ | L2 $E_b/N_0$ (dB) | Primary Diagnosis |
| :--- | :---: | ---: | :---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| `awgn_g7_34db` | OHF2800 | +26.7 | 0.0 ms / 0.0 Hz | 21,418 | 10,473 | 7,582 | **6,048** | **79.8%** | 28.2% | +22.8 | burst sizing / startup |
| `awgn_high_28db` | OHF2800 | +20.7 | 0.0 ms / 0.0 Hz | 16,641 | 7,880 | 5,388 | **4,432** | **82.3%** | 26.6% | +18.2 | near-optimal L2 |
| `overdriven_alc_pa_28db` | OHF2800 | +25.1 | 0.0 ms / 0.0 Hz | 20,197 | 7,129 | 4,609 | **4,145** | **89.9%** | 20.5% | +22.9 | **TX PA/ALC ceiling** (−19.0 dB EVM) |
| `severe_storm_80m_qrn` | OHF2800 | +12.1 | 1.0 ms / 1.0 Hz | 9,805 | 5,500 | 3,555 | **3,820** | **107.4%** | 39.0% | +10.2 | near-optimal L2 (blanker gain) |
| `awgn_mid_18db` | OHF2800 | +11.6 | 0.0 ms / 0.0 Hz | 9,608 | 3,666 | 2,497 | **2,443** | **97.8%** | 25.4% | +11.7 | near-optimal L2 |
| `nvis_40m_3hz_20db` | OHF2800 | +13.8 | 2.0 ms / 3.0 Hz | 11,297 | 3,708 | 2,529 | **2,393** | **94.6%** | 21.2% | +14.0 | near-optimal L2 |
| `narrow_if_filter_2200hz` | OHF2800 | +15.6 | 0.5 ms / 0.5 Hz | 12,387 | 4,632 | 3,132 | **2,343** | **74.8%** | 18.9% | +15.9 | ACM gear cap (IF roll-off) |
| `summer_40m_qrn_18db` | OHF2800 | +11.1 | 0.5 ms / 0.5 Hz | 9,003 | 5,286 | 3,433 | **2,182** | **63.6%** | 24.2% | +11.7 | HARQ repair overhead |
| `puresignal_dpd_24db` | OHF2800 | +19.2 | 0.5 ms / 0.5 Hz | 15,343 | 6,055 | 3,985 | **2,160** | **54.2%** | 14.1% | +19.8 | ACM gear cap |
| `itur_moderate_20db` | OHF2800 | +13.2 | 0.5 ms / 0.5 Hz | 10,688 | 3,806 | 2,599 | **2,159** | **83.1%** | 20.2% | +13.8 | near-optimal L2 |
| `bidirectional_chat_during_file` | OHF2800 | +13.5 | 0.5 ms / 0.5 Hz | 10,712 | 3,936 | 2,700 | **2,066** | **76.5%** | 19.3% | +14.3 | ACM gear cap (mux chat) |
| `cfo_sro_hum_shack_stress` | OHF2800 | +14.2 | 0.5 ms / 0.5 Hz | 11,344 | 4,121 | 2,841 | **2,034** | **71.6%** | 17.9% | +15.1 | ACM gear cap |
| `part97_cw_id_compliance` | OHF2800 | +13.3 | 0.5 ms / 0.5 Hz | 10,684 | 3,800 | 2,593 | **1,707** | **65.8%** | 16.0% | +14.9 | ACM / § 97.119 CW ID |
| `qsb_deep_fade_survival` | OHF2800 | +13.1 | 0.5 ms / 0.5 Hz | 10,841 | 4,042 | 2,659 | **1,616** | **60.8%** | 14.9% | +15.0 | ACM fade recovery lag |
| `itur_quiet_22db` | OHF2800 | +12.6 | 0.2 ms / 0.1 Hz | 9,902 | 3,994 | 2,644 | **1,610** | **60.9%** | 16.3% | +14.5 | HARQ repair (deep slow notch) |
| `asymmetric_100w_vs_qrp` | OHF2800 | +15.5 | 0.5 ms / 0.5 Hz | 12,434 | 4,631 | 2,945 | **1,492** | **50.7%** | 12.0% | +17.7 | reverse SACK / ACM lag |
| `itur_disturbed_18db` | OHF2800 | +11.4 | 1.0 ms / 1.0 Hz | 9,361 | 3,151 | 2,089 | **1,429** | **68.4%** | 15.3% | +13.8 | HARQ repair overhead |
| `inband_cw_qrm` | OHF2800 | +13.2 | 0.5 ms / 0.5 Hz | 10,603 | 3,862 | 2,578 | **1,188** | **46.1%** | 11.2% | +16.5 | ACM cap under CW QRM |
| `lbt_qrm_busy_hold` | OHF2800 | +13.0 | 0.5 ms / 0.5 Hz | 10,439 | 3,834 | 2,624 | **1,152** | **43.9%** | 11.0% | +16.4 | LBT hold + ACM ramp |
| `auroral_6hz_22db` | OHF2800 | +15.5 | 2.0 ms / 6.0 Hz | 12,529 | 2,704 | 1,753 | **1,113** | **63.5%** | 8.9% | +19.0 | Doppler ceiling (`G2`) |
| `periodic_qsb_20s` | OHF2800 | +9.2 | 0.5 ms / 0.5 Hz | 7,872 | 2,722 | 1,834 | **913** | **49.8%** | 11.6% | +13.6 | burst sizing / QSB cycle |
| `awgn_weak_5db` | OHF2800 | +0.0 | 0.0 ms / 0.0 Hz | 2,492 | 598 | 327 | **292** | **89.3%** | 11.7% | +9.4 | near-optimal L2 |
| `narrow_500hz_moderate` | OHF500 | +7.0 | 0.5 ms / 0.5 Hz | 1,998 | 582 | 181 | **164** | **90.8%** | 8.2% | +18.8 | near-optimal L2 |
| `sub_zero_g0_fallback` | OHF2800 | −2.6 | 0.0 ms / 0.0 Hz | 1,854 | 461 | 248 | **121** | **49.0%** | 6.5% | +10.6 | ACK timeout during −9 dB fade |
| `longpath_echo_5ms` | OHF2800 | +14.7 | 2.5 ms / 0.8 Hz | 11,791 | 4,156 | 2,866 | **71** | **2.5%** | 0.6% | +30.2 | **EQ span horizon** (`G0` hold) |
| `weak_500hz_pota_qrp` | OHF500 | −1.3 | 0.5 ms / 0.5 Hz | 997 | 227 | 56 | **27** | **48.5%** | 2.7% | +18.4 | narrowband startup overhead |

*Notes on notable physical findings in Table 1:*
- **Raw Throughput Ceiling on Real HF:** Even on a pristine +26.7 dB RX SNR AWGN channel (`awgn_g7_34db`), half-duplex framing + `SACK` turnaround caps `Genie-L2` at **7,582 bps** and actual incompressible L2 goodput at **6,048 bps** (`79.8%` of Genie-L2). On realistic mid-latitude skywave (`+11` to `+15 dB` RX SNR), raw incompressible rates sit cleanly in the **1.4–2.4 kbps** range (`68%–95%` of Genie-L2), demonstrating why claims of sustained >4 kbps raw skywave throughput in 2.8 kHz require either exceptional SNR (> +20 dB) or payload compression (`zstd` typically multiplies real-world text/B2F throughput by 2.5×–6×).
- **Impulsive Blanker Super-Efficiency (`severe_storm_80m_qrn`):** Under Middleton Class A thunderstorm noise ($A = 0.01, \gamma = 0.01$), total impulsive variance is 20 dB above the Gaussian floor. Because the adaptive blanker strips sparse lightning spikes before FDE/LDPC decoding, the real receiver recovers ~8–9 dB above total-noise SNR (exceeding the conservative +6 dB Genie-L2 blanker cap, yielding $\eta_{\text{GenieL2}} = 107.4\%$ and an impressive $E_b/N_0 = +10.2\text{ dB}$).
- **Causal Narrow IF Filter Resilience (`narrow_if_filter_2200hz`):** Even when an operator mistakenly leaves a 2.2 kHz 4th-order Butterworth IF filter engaged and shifted −80 Hz off center, the 3-pass Turbo-FDE compensates for the amplitude roll-off and group delay to achieve **2,343 bps** (`74.8%` Genie-L2).

### 7.2 Closed-Loop Engineering Discoveries & Before/After Optimization Gains

Running the initial 4-rung scorecard immediately revealed why real fading-channel efficiency trailed `Genie-L2` at only 39%–62%. Six concrete defects—invisible to unit tests and static AWGN curves—were isolated and resolved symmetrically in both Rust (`ohf-phy` / `ohf-l2`) and Python (`bench/` / `modem/`):

| Scenario | Pre-Fix Baseline (bps) | Post-Fix v0.5.0 (bps) | Relative Gain | Pre-Fix $E_b/N_0$ (dB) | Post-Fix $E_b/N_0$ (dB) | Key Root Cause Fixed |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| `inband_cw_qrm` | 409 | **1,188** | **+190.5%** | +21.2 | **+16.5 (−4.7 dB)** | Dual-gated 128-pt Welch PSD complex CW notch filter |
| `nvis_40m_3hz_20db` | 859 | **2,393** | **+178.6%** | +18.2 | **+14.0 (−4.2 dB)** | Multipath EVM guard (+7.5 dB) + Doppler cap tuning |
| `awgn_mid_18db` | 1,306 | **2,443** | **+87.1%** | +14.3 | **+11.7 (−2.6 dB)** | Flat-channel EVM guard (+4.0 dB) + RV0 hysteresis |
| `itur_moderate_20db` | 1,233 | **2,159** | **+75.1%** | +16.5 | **+13.8 (−2.7 dB)** | Multipath EVM guard + HARQ single-step downshift |
| `itur_disturbed_18db` | 906 | **1,429** | **+57.7%** | +15.9 | **+13.8 (−2.1 dB)** | Multipath EVM guard + NACK `rv_used = 1` fix |
| `summer_40m_qrn_18db` | 1,416 | **2,182** | **+54.1%** | +13.8 | **+11.7 (−2.1 dB)** | Multipath EVM guard + HARQ repair stability |
| `qsb_deep_fade_survival` | 1,057 | **1,616** | **+52.9%** | +17.9 | **+15.0 (−2.9 dB)** | Robust `G1` NACK SACKs + fast survival escape ($\alpha = 0.65$) |
| `asymmetric_100w_vs_qrp` | 1,034 | **1,492** | **+44.3%** | +19.6 | **+17.7 (−1.9 dB)** | Immediate 1-shot `G1` retry on peer SACK NACK |
| `narrow_500hz_moderate` | 132 | **164** | **+24.2%** | +20.9 | **+18.8 (−2.1 dB)** | Multipath EVM guard propagated to `OHF500` (`N1`–`N3`) |
| `itur_quiet_22db` | 1,306 | **1,610** | **+23.3%** | +16.7 | **+14.5 (−2.2 dB)** | Multipath EVM guard + steady-state RV0 hysteresis |

Each engineering fix illustrates the diagnostic power of the 4-rung framework:

1. **Multipath-Aware Post-EQ EVM Guard (`acm.rs` / `acm.py`):** Previously, ACM clamped `eff_snr = min(snr_db, -evm_db + 1.5)`. Because MMSE-FDE notch inversion naturally depresses post-EQ EVM 4–7 dB below `est_snr_db` on frequency-selective skywave paths even with a pristine PA, the modem was falsely pinning +14 dB NVIS/Moderate QSOs in `G2`. Differentiating flat channels (`delay_spread_ms < 0.15 ms`, `+4.0 dB` allowance — still capping overdriven PAs below `G7`) from multipath channels (`>= 0.15 ms`, `+7.5 dB` allowance), paired with explicit coherence ceilings (`G2` if $\rho < 0.85$, `G3` if $\rho < 0.935$), immediately unlocked `G3`–`G4` on NVIS and Moderate channels.
2. **Steady-State RV0 Downshift Hysteresis & `CONN_ACK` Initialization:** Single-burst SNR dips no longer force premature downshifts during healthy `RV0` operation, while weak links (`awgn_weak_5db`) immediately step down from the default `G2` handshake gear to `G1` upon receiving `CONN_ACK` metrics instead of burning an initial failed `G2` burst.
3. **Eliminating HARQ NACK Double-Downshifting & Fast QSB Recovery:** Intermediate HARQ NACKs were previously credited as full failures (`rv_used = 2`), causing two-step gear collapses before IR-HARQ combining even finished. Fixing intermediate NACK accounting (`rv_used = 1`) and accelerating upward EWMA recovery ($\alpha = 0.65$) out of `G0`/`G1` survival floors cut post-fade recovery latency dramatically.
4. **Fading & Asymmetric SACK Robustness:** Reverse `SACK` frames with `ok = false` (NACKs requesting HARQ repair) are no longer sent at `G2` (protecting repair signaling during deep fades while preserving the `+8.0 dB` `G2` fast-SACK floor for `ok = true` ACKs), and a peer SACK NACK triggers an immediate one-shot `G1` retry plus duplicate-`seq` fallback when reverse links are weak (`asymmetric_100w_vs_qrp`).
5. **Dual-Gated 128-Point Welch PSD CW/Carrier QRM Notcher (`hum.rs` / `modem.py`):** In `inband_cw_qrm`, an 18 WPM Morse station inside the passband crushed goodput to 409 bps. We implemented a zero-wire-change receiver pre-filter using a 50%-overlapped **128-point Hann Welch PSD** (matching `open-hf-2800`'s exact 128-symbol wide block period to avoid periodic UW comb lines). A bin triggers a causal 1st-order complex notch ($H(z) = \frac{1 + r}{2}\frac{1 - z_0 z^{-1}}{1 - r z_0 z^{-1}}$, pole radius $r = 0.86$, parabolic log-PSD peak interpolation, up to 2 notches) **only** when it simultaneously exceeds both `5.0×` (`+7.0 dB`) the global PSD median and `4.0×` (`+6.0 dB`) its immediate $\pm 2\dots\pm 3$-bin collar median. Because the notch impulse response decays faster than $l_{\text{post}} = 11$ symbols, the 15-tap LMMSE equalizer absorbs the notch cleanly. Monte Carlo verification confirmed **0 / 2,800 false positives (0.00%)** across clean AWGN and 4.0 ms equal-amplitude multipath bursts, while boosting `inband_cw_qrm` by **+190.5%** (`409 → 1,188 bps`, **−4.7 dB $E_b/N_0$**).
6. **Equalizer Span Horizon (`longpath_echo_5ms`):** Testing a 5.0 ms trans-equatorial two-hop echo revealed the exact physical boundary of L1 Wire v2 wide mode: $l_{\text{post}} = 11$ symbols spans $4.583\text{ ms}$ at 2,400 baud, covering ITU-R NVIS/Auroral ($4.0\text{ ms}$) cleanly, whereas a $5.0\text{ ms}$ echo falls $0.42\text{ ms}$ outside the causal tap window. Narrow 400-baud `G0` ($l_{\text{post}} = 3 \Rightarrow 7.50\text{ ms}$) decodes the same echo at +21 dB SNR; holding `G0` when `delay_spread_ms >= 2.25 ms` prevents futile `G0 ↔ G1` ping-pong on extreme long-path echoes.

---

## 8. Limitations, On-Air Validation Protocol & Future Work

### 8.1 Current Modeling Boundaries

- **Receiver AGC & Front-End Intermodulation:** `DuplexHfLink` models static IF filtering, PA compression, and additive impulsive noise, but does not yet synthesize closed-loop transceiver AGC attack/decay pumping driven by strong adjacent-channel QRM outside the 2.8 kHz passband. This is precisely why **`ohf-scorecard twin`** flags ratios `< 80%` with an explicit prompt to inspect receiver AGC behavior.
- **Climatological vs. Real-Time Ionosphere:** Both the built-in skywave proxy and optional `voacapl` estimate climatological medians rather than real-time ionosonde profiles (`foF2`, `hmF2`). Integrating optional GIRO/DIDBase near-real-time ionosonde queries is an attractive future enhancement.
- **Wide-Mode Equalizer Span Beyond 4.58 ms:** Extending wide-mode operation onto >5 ms antipodal/long-path echoes without dropping to `G0` would require increasing `N_UW` and `l_post` in a future L1 Wire v3 revision (a trade-off against UW pilot efficiency $\eta_{\text{UW}}$).

### 8.2 On-Air Field-Trial Validation Protocol

To validate the Digital Twin and passive channel sounder against live ionospheric circuits prior to final v0.5.0 tagging, we recommend two low-friction field protocols supported out of the box:

1. **Paired Two-Rig Skywave QSO (40m NVIS and 20m Mid-Latitude):** Two stations transfer an 8–16 KB incompressible test file (`zstd` off, or noted in analysis) over real transceivers, export `ohf-report-*.zip` from `ohf-gui`, record simultaneous local RX audio via `scripts/capture_field_trial.py` (which snapshots live NOAA SWPC `SFI/Kp/Dst`), and run `ohf-scorecard score`, `ohf-scorecard twin`, and `ohf-scorecard sound`.
2. **One-Sided Solo Sounding via KiwiSDR / WebSDR:** A single operator transmits 3–5 brief CQ/CONNECT bursts (`--sound-via-api` with `--confirm-tx`) while capturing the skywave arrival on a remote KiwiSDR 300–1,500 km away, then extracts an `EmpiricalChannelTrace` with `ohf-scorecard sound` to benchmark `open-hf-2800` against authentic ionospheric CIRs and band noise.

### 8.3 Live Operator Coaching & Multi-Radio Calibration Telemetry (Shipped in v0.5.0 / v0.5.1)

The P0 telemetry emitted by `ohf-modemd` now drives four operator-coaching features shared across `ohf-gui` and `ohf-tui` via `ohf-app::coaching` (**shipped in `v0.5.0`**, documented in [benchmark-scenarios.md](benchmark-scenarios.md)):
1. Live **"TX ALC / Audio Drive Too Hot"** (`TX DRIVE HOT`) coaching pill triggered by flat-channel EVM/SNR divergence.
2. Live **"Narrow Rig IF Filter"** (`NARROW IF FILTER`) windowed passband detector and compact 16-bin `H(f)` passband sparkline driven by `h_profile_db`.
3. Live **Channel-Health Strip** (`Doppler Hz`, `Delay Spread ms`, `QRN Blanked %`) explaining ACM gear selection in real time.
4. Built-in **Post-QSO Gap-to-Capacity Summary** inside the live session HUD and exported `ohf-report-*.zip` bundles using pure-Rust capacity math.

In **`v0.5.1`**, session logs (`tx_check_report`, `tx_check_confirmed`, `shutdown`) and `ohf-report-*.zip` (`report.json`) also attach the CAT transceiver identity (while CAT is live) (`cat_rig_model`, `cat_rig_name`) and dial frequency automatically so multi-operator trials across Yaesu, Kenwood, Elecraft, FlexRadio, and Icom rigs build an empirical multi-radio EVM-to-splatter calibration dataset.

---

## 9. References

> *Note: Prior to external journal submission (e.g., QEX, TAPR DCC, or IEEE Communications Magazine), verify exact DOIs, volume/page numbers, and latest ITU-R recommendation revision suffixes against primary library sources.*

1. **Taylor, J. (K1JT), Franke, S. (K9AN), & Somerville, B. (G4WJS)** (2020), *"The FT4 and FT8 Communication Protocols"*, *QEX*, July/August 2020, pp. 7–17. (See also WSJT-X open-source channel simulators `ft8sim`, `q65sim`, `fst4sim`.)
2. **Franke, S. (K9AN), Somerville, B. (G4WJS), & Taylor, J. (K1JT)** (2021), *"The FST4 and FST4W Modes"*, WSJT-X Technical Documentation.
3. **Rowe, D. (VK5DGR)** (2018–2025), *Codec 2 and FreeDV HF Digital Voice Systems* (OFDM/LDPC HF channel simulation `ch`, FreeDV 700D/700E/2020/RADE), [https://freedv.org](https://freedv.org).
4. **Wheatley, M. (AE4JY)** (2000), *PathSim: HF Path Simulator for Amateur Digital Modes* (Watterson audio-loopback channel emulator).
5. **Muething, R. (KN6KB)** (2015–2019), *ARDOP (Amateur Radio Digital Open Protocol) Specification*, Winlink Development Team; and **Nieto Ros, J. A. (EA5HVK)**, *VARA HF Modem*.
6. **SCS GmbH & Co. KG**, *PACTOR-3 / PACTOR-4 Protocol Descriptions and ITU-R HF Modem Comparative Studies*.
7. **Frissell, N. A. (W2NAF), et al.** (2022–2025), *HamSCI: The Ham Radio Science Citizen Investigation — Personal Space Weather Station (PSWS), Grape Doppler Monitors, and Ionospheric Propagation Studies*, [https://hamsci.org](https://hamsci.org).
8. **NATO Standardization Office**, *STANAG 4539: Technical Standards for Non-Hopping HF Communications Waveforms* and *STANAG 5066: Profile for High Frequency (HF) Radio Data Communications*.
9. **U.S. Department of Defense**, *MIL-STD-188-110C / 110D: Interoperability and Performance Standards for Data Modems* (3 kHz and Wideband HF waveforms).
10. **Rapp, C.** (1991), *"Effects of HPA-Nonlinearity on a 4-DPSK/OFDM-Signal for a Digital Sound Broadcasting System"*, *Proc. 2nd European Conference on Satellite Communications (ECSC-2)*, Liège, Belgium, pp. 179–184.
11. **Watterson, C. C., Juroshek, J. R., & Bensema, W. D.** (1970), *"Experimental Confirmation of an HF Channel Model"*, *IEEE Transactions on Communication Technology*, Vol. 18, No. 6, pp. 792–803.
12. **ITU-R Recommendation F.1487** (2000), *Testing of HF Modems with Bandwidths of up to about 12 kHz Using Ionospheric Channel Simulators*, International Telecommunication Union, Geneva.
13. **Middleton, D.** (1977), *"Statistical-Physical Models of Electromagnetic Interference"*, *IEEE Transactions on Electromagnetic Compatibility*, Vol. EMC-19, No. 3, pp. 106–127.
14. **ITU-R Recommendation P.372** (latest rev.), *Radio Noise*, International Telecommunication Union, Geneva.
15. **ITU-R Recommendation P.533-14** (2019), *Method for the Prediction of the Performance of HF Circuits*; and **NTIA/ITS**, *VOACAP / ICEPAC HF Propagation Prediction Suite*.
16. **Shannon, C. E.** (1948), *"A Mathematical Theory of Communication"*, *Bell System Technical Journal*, Vol. 27, pp. 379–423 & 623–656.
17. **Goldsmith, A. J., & Varaiya, P. P.** (1997), *"Capacity of Fading Channels with Channel Side Information"*, *IEEE Transactions on Information Theory*, Vol. 43, No. 6, pp. 1986–1992.
18. **Polyanskiy, Y., Poor, H. V., & Verdú, S.** (2010), *"Channel Coding Rate in the Finite Blocklength Regime"*, *IEEE Transactions on Information Theory*, Vol. 56, No. 5, pp. 2307–2359.
19. **Caire, G., Taricco, G., & Biglieri, E.** (1998), *"Bit-Interleaved Coded Modulation"*, *IEEE Transactions on Information Theory*, Vol. 44, No. 3, pp. 927–946.
20. **Federal Communications Commission (FCC)**, *47 CFR Part 97 — Amateur Radio Service*: § 97.307(f)(3) (2.8 kHz HF data emission bandwidth), § 97.307(d) (spurious emissions), § 97.221(c)(2) (500 Hz ACDS), § 97.309(a)(4) (publicly documented digital codes), and § 97.119 (station identification).
21. **NOAA Space Weather Prediction Center (SWPC)**, *Public Space Weather JSON Products (`f107_cm_flux.json`, `noaa-planetary-k-index.json`, `kyoto-dst.json`)*, [https://services.swpc.noaa.gov](https://services.swpc.noaa.gov); and **GIRO (Global Ionospheric Radio Observatory)** / DIDBase ionosonde network.
22. **Internal `open-hf-2800` Architecture, Bench & Phase 1 Verification Records:** [docs/04-design-rationale.md](04-design-rationale.md), [docs/13-spectrum-results.md](13-spectrum-results.md), [docs/14-part97-spectrum-compliance.md](14-part97-spectrum-compliance.md), and [sim/README.md](../sim/README.md).
