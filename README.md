# open-hf-2800

**An open-source (MIT), cross-platform HF data modem built from scratch for the FCC's 2.8 kHz bandwidth limit** — delivering up to **10.5 kbps PHY burst** (~6.5–7.5 kbps sustained L2) on ordinary 100 W Class AB SSB transceivers, down to **80 bps** weak-signal and **500 Hz** narrowband modes, with **zero UTC/NTP clock sync** required.

> **Try it in your browser first:** Watch and listen to `UW-SC-FDE` vs. `W-OFDM` through a 100 W Class AB amplifier, HF multipath fading, and lightning QRN in the live **[Interactive DSP Sandbox](https://nt7s.github.io/open-hf-2800/)**.
>
> **Looking for on-air beta testers (`v0.5.x` — Native Rust Core, GUI + TUI):**
> - **Recommended — Native install packages (Windows x64, Debian/Ubuntu `.deb`/`.AppImage`/`.tar.gz`, Arch/Omarchy `.pkg.tar.zst`, Raspberry Pi ARM64 `.deb`, macOS Apple Silicon `.dmg`):** Download directly from **[GitHub Releases](https://github.com/NT7S/open-hf-2800/releases)** — zero Python, NumPy, PortAudio, or Rust toolchain needed! Includes one-click SHA-256 verified in-app updates across Windows, Linux, and macOS. Jump to **[Install & Quick Start](#install--quick-start-native-packages)** or the **[GUI & TUI Operator Guide](docs/16-gui-operator-guide.md)**.
> - **Windows users:** See **[WINDOWS.md](WINDOWS.md)** for the per-user installer, audio/Zero-ALC walkthrough, bundled Hamlib `rigctld`, and `ohf-tui.exe`.

![open-hf-2800 v0.5.2 native desktop GUI with GPU waterfall, 16-APSK constellation, H(f) coaching, Coord QSY, Auto-CQ, QSL Studio, and Chat & Files](docs/images/gui_01_overview_chat_files.png)

---

## Why `open-hf-2800`?

When the FCC lifted the 300-baud HF symbol-rate cap in January 2024 and replaced it with a **2.8 kHz bandwidth limit** (47 CFR § 97.307(f)(3)), high-speed HF data became legal on standard SSB rigs—yet the practical default for 5–10 kbps HF chat, file transfer, and Winlink email remained closed-source, proprietary, Windows-only software.

`open-hf-2800` is a fully open, documented (§ 97.309(a)(4)) alternative engineered around real amateur RF hardware:

- **Single-Carrier `UW-SC-FDE` + APSK instead of OFDM:** Multi-carrier OFDM has high Peak-to-Average Power Ratio (PAPR), forcing a stock Class AB SSB amplifier to back way down or splatter outside 2.8 kHz. Unique-Word Single-Carrier Frequency-Domain Equalization (`UW-SC-FDE`) with concentric **APSK** constellations keeps PAPR low (~2× more clean average RF watts on a 100 W Class AB rig) while still equalizing HF multipath notches in the frequency domain—plus kurtosis-gated QRN blanking and automatic blind 50/60 Hz mains-hum cancellation.
- **Closed-Loop Adaptive Gearbox + Type-II IR-HARQ:** Frozen QC-LDPC codes with incremental redundancy smoothly shift from **`G7` (10,500 bps PHY burst, 128-APSK)** down to **`G0` (80 bps in 500 Hz)** below the noise floor, plus three higher-speed 500 Hz narrowband gears (**`N1`–`N3`**, 240–720 bps) for 30 m, crowded bands, and § 97.221(c)(2) automatic control. Multi-subframe `DATA_BURST` aggregation (L2 Wire v2 `0x32`) sustains **~60–75% of PHY burst rate** on bulk transfers.
- **Deep-SNR Asynchronous Beacons & `ohf-igate` (`OHFD30`/`OHFD60`/`OHFD120`, `v0.6.0+`):** Ultra-weak-signal (`−20` to `−28 dB` SNR) asynchronous 8-FSK beacon and telemetry mode in a dedicated `2500–2700 Hz` sub-band (clear of the four 500 Hz Narrow QSO slots) with zero NTP/UTC clock sync, full 8-char Base-38 callsigns (zero hashes), 8 typed payload schemas (Beacon, Balloon, Weather, APRS `T#`, ShortText, ExtendedCall, PrecisionPos, Raw), a zero-allocation MIT C99 MCU TX encoder (`Si5351` Arduino example included), and opt-in receive-only **APRS-IS**, **SondeHub Amateur**, and **PSKReporter** fan-out (`ohf-igate`). See **[docs/21-ohfd-deep-snr-and-igate-guide.md](docs/21-ohfd-deep-snr-and-igate-guide.md)**.
- **Built for Real Ham Workflows (Linux, macOS, Windows):**
  - **`ohf-gui` (Native Rust + `egui`/`wgpu` Desktop Client):** High-refresh **30–144 Hz GPU waterfall & spectrum scope**, live equalized constellation, `TX CHECK` cleanliness HUD & live operator coaching (`H(f)` passband sparkline, Doppler/Delay/QRN health strip, `TX DRIVE HOT` / `NARROW IF FILTER` hints, post-QSO capacity summary), **country & regional bandplan profiles** (`us-fcc`, `uk-rsgb`, `iaru-r1/r2/r3`, `unrestricted` + custom/imported `.toml` & SHA-256 verified catalog sync), `TX Hold` & instant `Abort`, first-run Setup & Zero-ALC Calibration wizard, Chat & Resumable Files with **in-session file-transfer abort**, RF frequency stamps, and **fail-safe coordinated CAT QSY** (atomic fallback rollback + `auto_bands` cross-band guard), **Auto-CQ with safety timeout timer**, **Template-Based ASCII QSL Card Studio**, 4-slot Rapid QSO (editable CQ message + ADIF logging), **opt-in PSKReporter IPFIX spotting (`OHF2800`/`OHF500`)**, **`#TALKGROUP` Roundtable, attended 1-hop skip-zone relay & FLAMP-style multicast bulletins**, Winlink/Pat & KISS TNC bridge toggles, **one-click SHA-256 verified auto-updater**, and `--profile <name>` multi-rig support—auto-launching and supervising `ohf-modemd` with zero terminal commands.
  - **`ohf-tui` (Native Rust `ratatui` Terminal UI):** Keyboard-first terminal interface bundled across all 5 platforms, sharing `ohf-app` with `ohf-gui` under a compiler-enforced GUI ↔ TUI parity contract (including Bandplan Profiles, PSKReporter Setup, `/fileabort`, Roundtable/Bulletins Tab 3, and `/qsy-peer` coordinated CAT QSY). Attaches cleanly to an already-running `ohf-modemd` over SSH/LAN by default (`ohf-tui` / `ohf-tui --host <ip>` without stopping the daemon on exit — ideal for headless Raspberry Pi stations), or runs standalone with `ohf-tui --local` (or `./open-hf-2800-*.AppImage --tui`).
  - **`ohf-modemd` (Native Rust Modem Daemon):** Compiled zero-runtime-dependency background daemon (`cpal` native audio + exact rational polyphase 44.1→48 kHz resampling + runtime-dispatched **AVX2+FMA / ARM64 NEON SIMD** DSP kernels + `flrig`/`rigctld`/CI-V/Kenwood/RTS/DTR/VOX), mode-independent `fix11` listen-before-talk busy detector, **Virtual Carrier Sense (NAV) + slotted CSMA/CA shared-channel MAC**, **`#TALKGROUP` roundtable, attended-only 1-hop relay & SHA-256 verified multicast bulletins**, **fail-safe coordinated CAT QSY (`QSY_REQ`/`QSY_ACK`)**, opt-in **PSKReporter IPFIX** receiver spotting, layered regional bandplan & statutory TX policy enforcement, raised-cosine CW ID + `--unattended` automatic-control guards, `:7351` `OHFT` binary waterfall telemetry, `:8100` KISS-over-TCP, and a built-in **VARA-HF-compatible TCP TNC shim (`8300`/`8301`)** for **Pat / Winlink P2P** email (100% over-the-air compatible with `v0.4.x` stations for 1-to-1 sessions, chat, files, Rapid QSO, and Winlink).
  - **`ohf-ffi` (`libohf` + `ohf.h` C ABI SDK):** Self-contained C99/C++11 shared & static library exposing L1 PHY, streaming detector & `fix11` BUSY, and the full callback-driven Layer 2 ARQ engine for third-party apps (C, C++, Go, Python, SDR suites) with cross-platform SDK archives on every release. See **[docs/20-c-abi-embedding.md](docs/20-c-abi-embedding.md)**.
  - **`ohf-scorecard` (`ohf-bench`):** Pure-Rust virtual-time HF channel benchmark, passive ZC-UW WAV channel sounder, and 4-rung **Gap-to-Capacity** on-air QSO grader (`ohf-report-*.zip` → Shannon / Genie-PHY / Genie-L2 / Digital Twin). See **[docs/18-channel-benchmark-and-scorecard-guide.md](docs/18-channel-benchmark-and-scorecard-guide.md)**.

---

## Bench-Verified Part 97 RF Compliance

Before inviting stations on the air, `open-hf-2800` was measured on real transceivers (**IC-7300** and **IC-705** into a dummy load via a 20 dB coupler, 40 dB of pads, a Rigol DSA815, and a stepped AGC-off IC-705 direct-sampling receiver out to ±30 kHz). Every rule citation, raw measurement table, and reproduction script is in **[docs/14-part97-spectrum-compliance.md](docs/14-part97-spectrum-compliance.md)** and **[docs/13-spectrum-results.md](docs/13-spectrum-results.md)**:

- **26 dB bandwidth (§ 97.3(a)(8) / § 97.307(f)(3)):** Ideal wide gears (`G1`–`G7`) are 2,585–2,603 Hz. Measured on real RF across **160 m, 80 m, 40 m, 20 m, and 10 m**: **2,631–2,696 Hz** on the IC-7300 and **2,592–2,593 Hz** on the IC-705 (limit: **2,800 Hz**). Narrow gears on the IC-7300 measured **446 Hz (`G0`)** and **450–454 Hz (`N3`)** at 45–100 W PEP (limit: **500 Hz**).
- **Far-out emissions & § 97.307(d) spurious domain:** At **±10 kHz** (start of the ITU-R SM.1539 spurious domain), IC-7300 `G4` drops to **−101 to −107 dBc/Hz** with worst discrete peak **−78.7 dBc** at 100 W (**−82.9 dBc** at 45 W) against the **−43 dBc** limit. Total power beyond ±5 kHz is ≤0.0034%, adding only **1–2 Hz** to the full-span 26 dB bandwidth. Harmonics on 80 m, 20 m, and 10 m are all **≥56 dB down**.
- **Built-in transmitter self-check (`tx_check`):** On real HF rigs, your transmitter's amplifier linearity—not the waveform—decides bandwidth margin. Because distortion that splatters outside the channel also adds Error Vector Magnitude (EVM) inside it, peers return your EVM in every `SACK`. Watch the **`TX CHECK`** badge in `ohf-gui`'s Top HUD (or `/status` over the L2 API): a peer report of **−26 dB EVM or better** (`TX CLEAN`) proves your transmitter is inside 2.8 kHz with margin, with no spectrum analyzer required.

---

## Install & Quick Start (Native Packages)

Download the latest release from **[GitHub Releases](https://github.com/NT7S/open-hf-2800/releases)** — every package bundles **`ohf-gui`**, **`ohf-tui`**, and the native Rust modem daemon **`ohf-modemd`** with **no Python, NumPy, PortAudio, or Rust installation required** (and includes one-click in-app updates verified against `SHA256SUMS.txt`):

| Platform | Package | Install & Launch |
| :--- | :--- | :--- |
| **Windows 10/11 (x64)** | `open-hf-2800-<ver>-windows-x64-setup.exe` *(recommended)* or `-portable.zip` | Run the per-user installer (no admin required; bundles Hamlib 4.7.2 `rigctld.exe`; upgrades cleanly over `v0.4.x`) and launch **open-hf-2800** from Start Menu. Unsigned open-source build: click **More info → Run anyway** in SmartScreen. See **[WINDOWS.md](WINDOWS.md)**. |
| **Debian / Ubuntu (x86_64)** | `open-hf-2800-<ver>-linux-x86_64.deb` *(or portable `.AppImage` / `.tar.gz`)* | `sudo apt install ./open-hf-2800-*-linux-x86_64.deb`, then launch **open-hf-2800** from your app launcher or run `ohf-gui`. Includes `/usr/lib/systemd/system/ohf-modemd.service` for headless use. |
| **Raspberry Pi 4 / 5 (ARM64)** | `open-hf-2800-<ver>-linux-arm64.deb` *(or `.tar.gz`)* | `sudo apt install ./open-hf-2800-*-linux-arm64.deb`. Supports desktop `ohf-gui` or headless `ohf-modemd.service` (see below). *Not yet field-tested on real Pi hardware for this beta; reports welcome.* |
| **Arch Linux / Omarchy (x86_64)** | `open-hf-2800-*.pkg.tar.zst` | `sudo pacman -U open-hf-2800-*.pkg.tar.zst` (or build locally from [`packaging/arch/PKGBUILD`](packaging/arch/PKGBUILD) with `makepkg -si`), then launch **open-hf-2800** or `ohf-gui`. |
| **macOS Apple Silicon (ARM64)** | `open-hf-2800-<ver>-macos-arm64.dmg` *(or `.tar.gz`)* | Open the `.dmg` and drag **open-hf-2800.app** to Applications. Ad-hoc signed: on first run right-click **open-hf-2800.app → Open** (or run `xattr -dr com.apple.quarantine /Applications/open-hf-2800.app`). |

- **Multiple rigs / profiles:** Launch a second independent station window anytime with `ohf-gui --profile ic705` or `ohf-tui --local --profile ic705` (separate config, inbox, and logs).
- **Terminal / SSH operation:** Run `ohf-tui` to attach to a running `ohf-modemd` (e.g., over SSH on a Raspberry Pi), `ohf-tui --local` to spawn a supervised local daemon, or `./open-hf-2800-*.AppImage --tui` on Linux. See **[docs/16-gui-operator-guide.md](docs/16-gui-operator-guide.md#5a-native-terminal-ui-ohf-tui-for-ssh-headless--modest-pcs)**.

### System Requirements (`v0.5.x` Native Rust Core)

Both the desktop GUI (`ohf-gui`) and the Layer 1/Layer 2 DSP modem daemon (`ohf-modemd`) are compiled native Rust binaries with runtime-dispatched SIMD (`x86_64` AVX2+FMA, `aarch64` NEON, portable scalar fallback; set `OHF_SIMD=scalar` for bit-identical cross-CPU bench/interop runs) (~7–10 MiB RSS, low steady-state RX CPU on modern desktops):

- **Desktop / Field Laptops (Windows, Linux, macOS):** Any 64-bit x86_64 or ARM64 machine with 2+ GB RAM; hardware GPU (DirectX 12 / Vulkan / Metal) or software renderer at 30 Hz waterfall.
- **Single-Board Computers (Raspberry Pi 4 / 5, Linux ARM64):** Supported natively via the `.deb` and `.tar.gz` ARM64 packages.

### Standalone / Headless TNC Mode (`ohf-modemd`: Pat, Winlink Express, BPQ32, KISS)

`ohf-modemd` is installed alongside `ohf-gui` and can run headless as a drop-in soundcard TNC—even when a third-party client owns CAT/PTT (`--ptt vox` emits `PTT ON`/`PTT OFF` over TCP `8300`):
- **TCP `8300` / `8301` (VARA-HF compatible control + binary data):** `MYCALL`, `LISTEN ON|OFF|CQ`, `CONNECT`, `DISCONNECT`, `ABORT`, `BW500`/`BW2300`/`BW2750`, `PING`/`PONG`, `PENDING`/`CANCELPENDING`, `IAMALIVE`, `SN`, `BITRATE`, `BUFFER`, `BUSY`, `PTT ON`/`PTT OFF`.
- **Optional TCP `8100` (KISS-over-TCP):** pass `--kiss-port 8100` (or toggle in the GUI TNC tab) for APRS / AX.25 UI / BPQ32 KISS clients (prefer `:8300/:8301` for connected bulk traffic to avoid double-ARQ).

```bash
ohf-modemd --callsign NT7S --audio-in "USB Audio" --audio-out "USB Audio" --ptt vox --tnc-ctrl-port 8300 --tnc-data-port 8301 --kiss-port 8100
```

**Running `ohf-modemd` as a `systemd` service (Debian/Ubuntu, Raspberry Pi, Arch/Omarchy):** the `.deb` and Arch packages install `/usr/lib/systemd/system/ohf-modemd.service`, configured via `/etc/open-hf-2800/modemd.env`. The service is not enabled on install, and refuses to start (exit status 2) until you set `CALLSIGN`. Because it runs as its own system user outside your desktop login, it opens ALSA directly and **cannot use a desktop PipeWire or PulseAudio session**:
- Pick a hardware device for `AUDIO_IN` / `AUDIO_OUT` (run `ohf-modemd --list-audio` and choose an `hw:` / `plughw:` entry for your USB codec), not `default` or `pipewire`.
- On a machine that also runs a desktop, ensure the desktop audio server isn't already holding that card open (or use a headless OS such as Raspberry Pi OS Lite).
- Enable and watch logs: `sudo systemctl enable --now ohf-modemd && journalctl -u ohf-modemd -f`.

### Guides, Calling Frequencies & Beta Feedback

- **Full GUI & TUI walkthrough (setup, Bandplan Profiles, waterfall/constellation, Chat & Files, Coordinated CAT QSY, Auto-CQ, QSL Studio, 4-Slot Rapid QSO, `#TALKGROUP` Roundtable & FLAMP Bulletins, Winlink/Pat & KISS bridges & QSO playbooks):** **[docs/16-gui-operator-guide.md](docs/16-gui-operator-guide.md)**
- **Windows installer, audio/Zero-ALC & bundled Hamlib guide:** **[WINDOWS.md](WINDOWS.md)**
- **Transceiver checklist, CLI `ohf-modemd` flags & Pat P2P reference:** **[docs/08-operator-setup-guide.md](docs/08-operator-setup-guide.md)**
- **Custom ASCII QSL templates & AI agent design guide:** **[docs/17-qsl-templates-and-agent-guide.md](docs/17-qsl-templates-and-agent-guide.md)**
- **HF Channel Benchmark & Gap-to-Capacity Scorecard (`ohf-scorecard`):** **[docs/18-channel-benchmark-and-scorecard-guide.md](docs/18-channel-benchmark-and-scorecard-guide.md)**
- **Embedding via the C ABI SDK (`libohf` + `ohf.h`):** **[docs/20-c-abi-embedding.md](docs/20-c-abi-embedding.md)**
- **OHFD Deep-SNR Beacons, Telemetry Schemas, `ohf-igate` & Si5351 QRP Beacons:** **[docs/21-ohfd-deep-snr-and-igate-guide.md](docs/21-ohfd-deep-snr-and-igate-guide.md)**
- **Calling frequencies (profile-driven in `v0.5.2+`, split Wide / Narrow+OHFD in `v0.6.0+`):** Built-in regional profiles (`us-fcc`, `uk-rsgb`, `iaru-r1`, `iaru-r2`, `iaru-r3`, `unrestricted`) supply separate Wide (`2.8`/`2.7 kHz`) and Narrow+OHFD (`500 Hz` slots + `2500–2700 Hz` `OHFD30/60/120` sub-band) calling presets so wide transmissions never wipe out `OHFD` beacons — see the **[full multi-profile frequency table](docs/08-operator-setup-guide.md#6-recommended-operating-frequencies--regional-bandplan-profiles)**. Default US/FCC Wide USB-D frequencies: 160 m `1.845`, 80 m `3.581`, 60 m Ch 1–5 (`5.3305 / 5.3465 / 5.3570 / 5.3715 / 5.4035`), 40 m `7.088`, 20 m `14.145`, 17 m `18.095`, 15 m `21.165`, 12 m `24.908`, 10 m `28.110`, 6 m `50.330 MHz`. Unified global Narrow+OHFD frequencies: 160 m `1.850`, 80 m `3.585`, 60 m `5.354` (non-US; US shares Ch 2/Ch 4), 40 m `7.044`, 30 m `10.145`, 20 m `14.085`, 17 m `18.1062`, 15 m `21.085`, 12 m `24.926`, 10 m `28.105`, 6 m `50.335 MHz` (UK 4 m `70.275 MHz`).
- **Beta-tester feedback:** In `ohf-gui`, click **`Report`** (top-right) → **`Export Diagnostics .zip`** and either click **`Open GitHub Issue`** or **`Email Report`** (`milldrum@gmail.com` with `[open-hf-2800]` in the subject if you don't have a GitHub account). Headless CLI users: pass `--log-dir ./ohf_logs --save-failed-wavs`. Reports from **Yaesu, Kenwood, Elecraft, FlexRadio, and Hermes-Lite 2 / ANAN (PureSignal DPD)** across Windows, macOS, and Linux are especially helpful!

---

## Building from Source (Developers)

Requires the standard [Rust toolchain](https://rustup.rs/) (`cargo` 1.95+; on Debian/Ubuntu install `pkg-config libasound2-dev libudev-dev libxkbcommon-dev libwayland-dev libfontconfig1-dev`; on Arch install `rust pkgconf alsa-lib fontconfig libglvnd libxkbcommon wayland`):

```bash
git clone https://github.com/NT7S/open-hf-2800.git
cd open-hf-2800/native
cargo build --release --locked -p ohf-gui -p ohf-tui -p ohf-modemd
# Optional: build the C ABI shared/static library (`libohf` + `ohf.h`) standalone (no ALSA/cpal deps):
cargo build --release --locked -p ohf-ffi
# Optional: build the Gap-to-Capacity channel simulator & on-air QSO grader:
cargo build --release --locked -p ohf-bench --bin ohf-scorecard
cd ..

# Launch GUI (auto-discovers sibling native/target/release/ohf-modemd):
./native/target/release/ohf-gui          # Windows: .\native\target\release\ohf-gui.exe
# Or launch the native Terminal UI (attaches to running daemon by default, or --local):
./native/target/release/ohf-tui --local
```

### Legacy Python Reference & CLI Tools *(Deprecated for Normal Installs)*

> **Deprecated for everyday use:** Installing via Python/`pip` and running the old Phase 3 Python `ohf-daemon` is **no longer recommended** — use the prebuilt native packages (or Rust build above) for `ohf-gui`, `ohf-tui`, and `ohf-modemd`.

The Python codebase in `modem/` is retained as a reference implementation for golden-vector parity tests, research, and legacy single-purpose CLI scripts (`ohf-chat`, `ohf-file`, `ohf-qso`, `ohf_qsl.py`; for interactive terminal operation, prefer the native Rust **`ohf-tui`** bundled in every release):

```bash
python -m venv .venv
source .venv/bin/activate   # Windows PowerShell: .\.venv\Scripts\Activate.ps1
pip install -e .
```

---

## Interactive Browser DSP Sandbox

Try the live demo at **[nt7s.github.io/open-hf-2800](https://nt7s.github.io/open-hf-2800/)** (or open [`sandbox/hf_modulation_sandbox.html`](sandbox/hf_modulation_sandbox.html) locally) to explore:
- Real-time RF spectrum against the **2.8 kHz / 500 Hz Part 97 26 dB bandwidth** (the −43 dBc line is a stricter illustrative design target; see [docs/14](docs/14-part97-spectrum-compliance.md))
- Head-to-head **UW-SC-FDE (APSK)** vs. **W-OFDM (QAM)** through the same 100 W Class AB PA or Tier 2 SDR + DPD
- Full L1 v2 gearset (**`G0`–`G7`** up to 128-APSK + **`N1`–`N3`** 400 Bd 500 Hz narrow gears), Watterson multipath/Doppler notches, lightning QRN blanking, Turbo-FDE equalization, and Auto-Gearbox fallback
- Live **Web Audio USB/SSB audio synthesis** (1.5 kHz passband, AGC-Slow, S-meter, RX 2.8 kHz / RX Wideband splatter / TX Post-PA monitor taps, and A/B auditioning)

---

## Repository Layout

```text
open-hf-2800/
├── README.md
├── WINDOWS.md                           # Standalone Windows 10/11 x64 installer, audio/ALC, CAT/PTT & troubleshooting guide
├── pyproject.toml                       # Legacy/reference Python CLI entry points (ohf-daemon, ohf-chat, ohf-file, ohf-qso)
├── requirements.txt                     # Python reference deps (`numpy`, `sounddevice`, `pyserial`)
├── packaging/
│   ├── windows/                         # Native Rust Windows x64 installer (Hamlib 4.7.2, Inno Setup 6, smoke tests)
│   ├── linux/                           # Linux x86_64 & ARM64 `.deb`, `.AppImage`, `.tar.gz` + `ohf-modemd.service`
│   ├── arch/                            # Arch Linux / Omarchy `PKGBUILD` & `.pkg.tar.zst` builder
│   ├── macos/                           # Apple Silicon `.app`, `.dmg` & `.tar.gz` builder
│   └── sdk/                             # Cross-platform C ABI SDK (`libohf` + `ohf.h` + `ohf.pc`) packager & smoke tester
├── profiles/                            # Verified country/regional TOML bandplan profiles (`us-fcc`, `uk-rsgb`, `iaru-r1/r2/r3`, `unrestricted`) + `manifest.json`
├── scripts/
│   └── capture_field_trial.py           # Zero-dependency on-air WAV + NOAA SWPC field-trial capture helper
├── docs/
│   ├── 01-regulatory-envelope.md        # Current FCC Part 97 constraints (post-Jan 2024)
│   ├── 02-architecture-plan.md          # PHY/MAC design, hardware tiers, and phased roadmap
│   ├── 03-dsp-primer.md                 # Plain-English RF & DSP concept reference
│   ├── 04-design-rationale.md           # Detailed design choices, trade-offs & discarded alternatives
│   ├── 05-average-ham-primer.md         # Approachable guide for the everyday ham operator
│   ├── 06-upper-layers-and-networking.md # L2 Link API, Native Streams, Split-TCP IP & DTN
│   ├── 07-roadmap.md                    # Master roadmap, phases & exit criteria
│   ├── 08-operator-setup-guide.md       # Native install, rig checklist, headless `ohf-modemd`, Pat P2P & HF frequencies
│   ├── 09-wave2-fixes.md                # Wave 2 L2 reliability & HARQ/fade review notes
│   ├── 10-wave3-fixes.md                # Wave 3 L1 Wire Freeze v2 (narrow fading & 11-char callsigns) notes
│   ├── 11-wave4-fixes.md                # Wave 4 L2 Wire v2 (0x32 DATA_BURST & session_id) notes
│   ├── 12-spectrum-measurement.md       # DSA815 transmit spectrum measurement procedure
│   ├── 13-spectrum-results.md           # IC-7300 & IC-705 multi-band, narrow, far-skirt & EVM bench tables
│   ├── 14-part97-spectrum-compliance.md # Complete Part 97 compliance account, rules quoted & EVM self-check
│   ├── 15-daemon-ipc-and-telemetry.md   # Daemon IPC (:7350 JSON-lines) & high-refresh OHFT (:7351) binary spec
│   ├── 16-gui-operator-guide.md         # Desktop GUI (`ohf-gui`) native install, UI tour & step-by-step QSO playbooks
│   ├── 17-qsl-templates-and-agent-guide.md # Custom ASCII QSL templates (`{{TAG:width}}`) & AI agent design guide
│   ├── 18-channel-benchmark-and-scorecard-guide.md # Virtual-time HF simulator, WAV sounder & Gap-to-Capacity grader
│   ├── 19-gap-to-capacity-white-paper.md # Mathematical derivation, prior art & ACM/HARQ optimization case studies
│   ├── 20-c-abi-embedding.md            # C99/C++11 embedding guide for `libohf` + `ohf.h` (`ohf-ffi` SDK)
│   ├── 21-ohfd-deep-snr-and-igate-guide.md # OHFD30/60/120 waveform, 8 telemetry schemas, `ohf-igate` & Si5351 beacons
│   ├── benchmark-scenarios.md           # `ohf-scorecard` benchmark catalog & live telemetry coaching reference
│   ├── images/                          # Annotated v0.5 `ohf-gui` operator screenshots
│   └── scripts/                         # Reproducible screenshot annotation script
├── native/                              # Native Rust workspace (v0.5 core, GUI, TUI, daemon & benchmark)
│   ├── Cargo.toml                       # Rust workspace manifest
│   ├── build_on_random.sh               # Remote build/test sync helper
│   ├── crates/                          # `ohf-proto`, `ohf-phy`, `ohf-l2`, `ohf-rig`, `ohf-igate`, `ohf-modemd`, `ohf-ffi`, `ohf-bench`, `ohf-app`, `ohf-gui`, `ohf-tui`
│   └── test_vectors/                    # Frozen golden parity vectors (`golden_l1_l2_v2.json`, `busy_replay_golden.json`)
├── sandbox/
│   └── hf_modulation_sandbox.html       # Interactive browser baseband DSP & Web Audio simulator
├── sim/
│   ├── README.md                        # Phase 1 quantitative RF/DSP simulation suite & results
│   ├── open_hf_sim/                     # Python/NumPy PHY, PA, Watterson/QRN, OTFS & 2×2 MIMO engine
│   └── tests/                           # Unit & RF physics verification suite
├── bench/
│   ├── README.md                        # Phase 2 bench RF loopback wiring guide & IC-7300 -> IC-705 results
│   ├── ohf_bench.py                     # CLI: 48 kHz USB-DATA WAV & .cf32 I/Q TX/RX/loopback/analyze
│   ├── ic7300_tx.py                     # Linux PipeWire + CI-V PTT helper for Icom bench bursts
│   ├── spectrum_test.py                 # Matched-PEP test WAV generator & 26 dB BW / splatter trace analyzer
│   ├── dsa815_lab.py                    # Rigol DSA815 LAN-controlled multi-band & harmonic sweep driver
│   ├── ic705_far_skirt.py               # Stepped IC-705 direct-sampling RX far-out skirt (±3 to ±30 kHz) tool
│   ├── evm_rx_cal.py                    # Burst-EVM receiver calibration tool (narrow gears & multi-rig)
│   ├── open_hf_bench/                   # Async sync, CFO/SRO tracker, blind hum canceller, L1 v2 framing & modem
│   └── tests/                           # Phase 2 loopback, L1 v2 golden vectors & multipath verification
└── modem/
    ├── README.md                        # Phase 3 live L2 daemon, IR-HARQ, ACM, L2 API & Profile 1 guide
    ├── ohf_daemon.py                    # Live Layer 2 modem daemon (sounddevice/PipeWire/UDP + 4-slot 500 Hz RX)
    ├── ohf_chat.py                      # Profile 1: Interactive UTF-8/emoji HF chat (URGENT Stream #1 + CQ)
    ├── ohf_file.py                      # Profile 1: Resumable chunked file transfer (Stream #2 + SHA-256)
    ├── ohf_qso.py                       # Profile 1: Async rapid QSO / POTA / SOTA / Contest client + ADIF logger
    ├── ohf_qsl.py                       # Live-filled ASCII QSL card generator & Stream #2 HF sender (`--template`)
    ├── open_hf_l2/                      # IR-HARQ, Wide+Narrow ACM, L2 v2 engine, tx_check, TCP API & Winlink shim
    └── tests/                           # Phase 3, Wave 1–4, QSO/APRS/Beacon, busy detector & tx_check suites
```
