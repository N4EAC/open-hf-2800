# `open-hf-2800` Desktop GUI Operator Guide (`ohf-gui`)

`ohf-gui` is the native Rust (`egui` + `wgpu`) desktop client for `open-hf-2800`. It gives everyday ham operators a snappy, zero-terminal interface with a **30–144 Hz GPU-accelerated waterfall and spectrum scope**, live equalized **constellation**, **`tx_check` cleanliness HUD**, **regional bandplan profiles**, **Chat & Resumable Files** with **fail-safe coordinated CAT QSY**, **4-Slot Rapid QSO / POTA / SOTA**, **`#TALKGROUP` Roundtable & FLAMP-style multicast bulletins**, and a built-in **Winlink / Pat P2P** bridge.

> **Hybrid Daemon Model:** By default, `ohf-gui` automatically launches and supervises the native modem daemon `ohf-modemd` behind the scenes (with a fail-safe dead-man's switch so closing or crashing the GUI immediately unkeys PTT and exits the daemon cleanly). You can also switch to **Remote Daemon** mode to control a headless Raspberry Pi or shack server running `ohf-modemd` over your LAN or Tailscale.

---

## 1. Installing & Launching `ohf-gui`

### Recommended — Prebuilt Native Packages (Zero Dependencies)

Download the package for your OS from **[GitHub Releases](https://github.com/NT7S/open-hf-2800/releases)**. Every release bundles **`ohf-gui`**, the native terminal UI **`ohf-tui`**, and the native Rust modem daemon **`ohf-modemd`** — no Python, NumPy, PortAudio, or Rust installation is required:

- **Windows 10 / 11 (x64):** Run `open-hf-2800-<version>-windows-x64-setup.exe` (per-user installer, no admin rights required, bundles Hamlib 4.7.2 `rigctld.exe`, upgrades cleanly over `v0.4.x`) or extract `-portable.zip`, then launch **open-hf-2800** from the Start Menu. *(Unsigned open-source build: click **More info → Run anyway** in SmartScreen; see **[WINDOWS.md](../WINDOWS.md)** for full Windows setup tips.)*
- **Debian / Ubuntu (x86_64) & Raspberry Pi 4/5 (ARM64):**
  ```bash
  sudo apt install ./open-hf-2800-<version>-linux-x86_64.deb   # or -linux-arm64.deb on Pi
  ohf-gui                                                     # or launch from your app menu
  ```
  *(Portable `.AppImage` and `.tar.gz` archives are also attached on GitHub Releases.)*
- **Arch Linux / Omarchy (x86_64):**
  ```bash
  sudo pacman -U open-hf-2800-*.pkg.tar.zst                   # or `makepkg -si` from packaging/arch/PKGBUILD
  ohf-gui                                                     # or launch from your app menu
  ```
- **macOS Apple Silicon (ARM64):** Open `open-hf-2800-<version>-macos-arm64.dmg` and drag **open-hf-2800.app** into Applications. *(Ad-hoc signed: on first launch right-click **open-hf-2800.app → Open**, or run `xattr -dr com.apple.quarantine /Applications/open-hf-2800.app`.)*

Once installed, jump straight to **[Section 2](#2-first-run-setup--calibration-setup--calibration-tab)**.

### One-Click In-App Auto-Updater (All Platforms)
When a newer release is available on GitHub, `ohf-gui` displays an update banner in the Top HUD (and `ohf-tui` supports `/update` to check and `/update-install` to install). Every update is **SHA-256 verified** against the release's `SHA256SUMS.txt` and cleanly stops any managed `ohf-modemd` before installing:
- **Windows:** Runs the per-user setup `.exe` silently (or atomically swaps portable `.zip` binaries) and relaunches `ohf-gui`.
- **Linux AppImage:** Atomically replaces the `.AppImage` file in place and relaunches.
- **Debian / Ubuntu / Raspberry Pi (`.deb`) & Arch / Omarchy (`.pkg.tar.zst`):** Runs `apt`/`pacman` via `pkexec` (polkit authentication prompt), with a clear manual-command fallback if `pkexec` is unavailable or canceled.
- **macOS (`.app` bundle):** Stages the verified `.tar.gz`, swaps `open-hf-2800.app` with automatic rollback on failure, and relaunches.

- **Multiple Rigs / Station Profiles (`--profile <name>`):** Pass `--profile <name>` (or `-p <name>`) to run an independent configuration, inbox, log folder, and window title—ideal for switching between a home rig and a portable rig, or running two rigs side-by-side:
  ```bash
  ohf-gui                   # Default profile (client.toml)
  ohf-gui --profile ic705   # Named profile (client_ic705.toml, Winlink off by default)
  ohf-tui --local -p ic705  # Native Terminal UI using the exact same profile
  ```

### Building from Source (Developers)
If you prefer to compile from git, install the standard [Rust toolchain](https://rustup.rs/) (`rustup` / `cargo` 1.95+). On Debian/Ubuntu also install `pkg-config libasound2-dev libudev-dev libxkbcommon-dev libwayland-dev libfontconfig1-dev`; on Arch, `rust pkgconf alsa-lib fontconfig libglvnd libxkbcommon wayland`.

```bash
git clone https://github.com/NT7S/open-hf-2800.git
cd open-hf-2800/native
cargo build --release --locked -p ohf-gui -p ohf-tui -p ohf-modemd
cd ..
./native/target/release/ohf-gui
```

Keep both binaries in the same folder: `ohf-gui` auto-discovers the sibling `ohf-modemd` next to it (auto-discovery order: (1) configured **Daemon Binary Override**, (2) sibling `ohf-modemd(.exe)` or legacy bundled `ohf-daemon(.exe)`, (3) repo-local `.venv/bin/ohf-daemon`, (4) `ohf-modemd` / `ohf-daemon` on `PATH`, (5) `modem/ohf_daemon.py`).

### Legacy Python Reference Daemon *(Deprecated for Normal Installs)*
The older Python reference daemon (`ohf-daemon`) and CLI scripts (`ohf-chat`, `ohf-file`, `ohf-qso`) are deprecated for everyday operation, though still retained in `modem/` for parity testing and development (`python -m venv .venv && pip install -e .`). Set **Daemon Binary Override** in Setup only if you specifically want to test against a venv's `ohf-daemon`.

---

## 2. First-Run Setup & Calibration (`Setup & Calibration` Tab)

**N4EAC fork — AetherSDR TCI:** Select **AetherSDR TCI audio + control** under **Radio connection (CAT / PTT / TCI)** for RX and TX audio without local DAX devices. Both GUI and TUI use the same saved host, port, and receiver. See [TCI audio setup and validation](22-tci-station-setup.md).

Before transmitting, verify your transceiver settings using Section 3 of the [Operator Setup Guide](08-operator-setup-guide.md) (**`USB-DATA`**, `2.8–3.0 kHz` filter, **NB / NR / COMP / ANF OFF**, **`AGC-SLOW`**, OS playback volume near **100%** with output power set at the rig, and rig **TOT = 3 min** enabled).

On first launch, `ohf-gui` opens directly to the **Setup & Calibration** tab and immediately scans your local audio and serial devices. Work top-to-bottom:

![Setup and Calibration tab annotated walkthrough](images/gui_04_setup.png)

### Step 1 — Station Identity & Daemon Mode
- **Callsign (with optional `-SSID`):** Enter your FCC/amateur callsign, e.g. `NT7S` or `NT7S-1` (SSIDs `-0`..`-15` supported; `-0` is omitted automatically). This callsign is embedded in every L1 burst header and automatic § 97.119 ID.
- **Maidenhead Grid:** 4-char (`CN85`) or 6-char (`CN85kc`) locator used in micro-beacons, CQ macros, and ADIF logs.
- **Daemon Connection Mode:**
  - **Managed Local (Auto-Start):** Recommended for desktop use. `ohf-gui` spawns and stops `ohf-modemd` automatically on ephemeral ports.
  - **Remote Daemon (LAN / Pi):** Connect to an already-running `ohf-modemd` (or Python `ohf-daemon`) on another machine (`host`, API port `7350`, OHFT telemetry port `7351`).
- **Daemon Binary Override (optional):** Leave blank to use the `ohf-modemd` installed next to `ohf-gui`; set it only to run a daemon from somewhere else (for example the Python `ohf-daemon` in a venv).
- **Mode Options:**
  - **500 Hz Narrow Only (30m / ACDS):** Hard-locks transmit gears to `G0` + `N1`–`N3` (≤ 500 Hz OBW).
  - **4-Slot 500 Hz RX:** Simultaneously decodes all four 500 Hz slots (`600 / 1150 / 1700 / 2250 Hz`) inside your 2.8 kHz passband. Unchecked by default to keep CPU light on older shack laptops; enable it for 4-slot POTA/SOTA/contest monitoring.
  - **Monitor All QSOs:** Forwards overheard `DGRAM` exchanges into the Rapid QSO feed and Heard List so you can follow POTA/SOTA activations and tail-end cleanly.
  - **CW ID (EOT / 10m):** Sends a clean raised-cosine audio CW ID (`DE <CALL>`, ≤ 20 WPM) on disconnect/EOT and at the 10-minute § 97.119 interval (enabled by default).
- **Bandplan Profile (Country & Region):**
  - Pick your active bandplan & regulatory profile (**`us-fcc`**, **`uk-rsgb`**, **`iaru-r1`**, **`iaru-r2`**, **`iaru-r3`**, or **`unrestricted`**). The profile drives the Top HUD's Wide/Narrow calling presets, automatic ID interval, statutory **legal** transmit guards, and voluntary **bandplan** advisories (e.g., RSGB's 500 Hz segment on 80 m `3.570–3.600 MHz`).
  - Toggle **Enforce bandplan bandwidth limits (strict)** (`--enforce-bandplan`) if you want advisory segments to hard-block Wide TX instead of showing a warning pill.
  - Use **Import (.toml)…**, **Duplicate & Customize…**, or **Check Verified Profiles** (SHA-256 verified against the repository's `profiles/manifest.json`) to add or customize regional profiles.
- **Auto-Join Talkgroups:** Comma-separated `#GROUP` names (up to 8, e.g. `#OREGON, #POTA, #ARES`) that `ohf-modemd` joins automatically whenever the modem starts so you never miss local net traffic.
- **Coordinated CAT QSY Policy:**
  - **Auto-accept clean same-band QSY (<= 25 kHz):** Enabled by default; lets a connected peer smoothly shift you ±3 to ±25 kHz off a calling channel when CAT is live and no bandplan advisory applies.
  - **Auto-QSY Antenna Bands (`auto_bands`):** Leave blank (default) to always require explicit operator confirmation before any **cross-band** QSY. Only list bands (e.g., `40m, 20m`) if your antenna/ATU switches between them automatically without manual tuning. Both QSY settings push live to a running daemon immediately.

### PSKReporter Spotting (Opt-In)
- **Off by Default (Opt-In):** Check **Report decoded stations to PSKReporter** in Step 1 to enable reporting (`ohf-tui`'s **Setup** tab has the same **PSKReporter Spotting** toggle and **Antenna** / **Rig** fields). While unchecked, no reporter thread is started and no UDP packets are sent.
- **Receiver-Only:** PSKReporter spotting never transmits on RF; it only uploads reception reports over UDP.
- **What Is Sent & Active Monitor Visibility:** Your station callsign (without `-SSID`), Maidenhead grid, optional antenna and rig descriptions, decoder software string (`open-hf-2800 <version>`), and fully decoded spots (sender callsign without any `-SSID`, RF frequency, SNR, mode, sender grid when present, and UTC timestamp). Header-only decodes whose payload failed CRC (`HDR_ONLY`) are excluded by default (`--pskreporter-include-hdr-only` enables them). Receiver-only heartbeats update your locator on PSKReporter, while PSKReporter lists your station in its active-monitor map/feed once at least one decoded spot has been reported.
- **Requirements:** Set both your **Callsign** and a valid 4-, 6-, 8- or 10-character (sent as 6) **Maidenhead Grid** (reporting pauses without them), plus live **CAT** or a **manual dial frequency** so decoded spots have an RF frequency.
- **Callsign Validation:** The placeholder callsign `N0CALL` or an invalid callsign pauses reporting with a log line.
- **Optional Antenna & Rig Fields:** Leave blank to use automatic fallbacks. **Antenna** falls back to **QSL Antenna** (`qsl_ant`). **Rig** falls back to the selected radio preset's display name when **Start rigctld for me** matches a preset (for example **FlexRadio SmartSDR CAT (TCP)**), otherwise **QSL Rig** (`qsl_rig`), and is omitted when none of those are set.
- **Collector, Mode & Applying Changes:** Defaults to `report.pskreporter.info:4739`. Spots are reported with their own mode, `OHF2800` (wide) or `OHF500` (narrow), unless `--pskreporter-mode` / `pskreporter_mode` overrides it. Changes take effect in Managed Local mode when you click **Save & Start / Restart Modem** (`ohf-gui`) or press **`S`** (*Save & Reconnect* in `ohf-tui`). In **Remote** daemon mode, configure PSKReporter directly on the remote host (`--pskreporter` / `modemd.env`).
- **Narrow-Mode SNR Normalization:** Narrow-mode (`OHF500`) spot SNR is reduced by 7.8 dB so it is referenced to the ~2500 Hz bandwidth used by wide and WSJT-X/JS8Call reports.
- **Simulated UDP Backend Safety:** With the simulated UDP backend (`--backend udp` / `BACKEND=udp`), live reporting to `report.pskreporter.info:4739` is skipped and a notice is logged; a loopback or custom test host still works.
- **Cadence & Deduplication:** Batches flush about every **5 minutes** plus up to **60 s** of random jitter; spots still pending when the modem stops (Save & Start, restart, shutdown) are sent right away instead of being dropped. Repeat spots for the same station on the same band are rate-limited (at least 5 minutes between reports, 1 hour when frequency and mode are unchanged, or earlier after 5 minutes on a `≥ 500 Hz` shift).
- **Verifying in the Logs:** Startup, pause, flush, and send-error events are written to both `ohf-modemd` stderr (shown in the GUI **Daemon Log** drawer prefixed `[stderr]`) and the JSONL session log (`startup.pskreporter_enabled` plus `kind: "pskreporter"` records):
  - On startup: `[ohf-modemd] PSKReporter: started <CALL>/<GRID> -> <host>:<port> (mode <mode>, rig <rig>)`
  - After each flush: `[ohf-modemd] PSKReporter: sent N spot(s) to <host>:<port>`, with ` (receiver-only)` appended when N is 0.

### Step 2 — USB-DATA Audio Interfaces, BUSY Sensitivity & TX Gain
- Click **Refresh Devices** if you plugged your rig in after opening the app.
- Pick your radio's input and output from the **RX Audio Input** and **TX Audio Output** dropdowns (saved by device name and audio API, e.g. `USB Audio CODEC (IC-7300) — ALSA`, so USB re-indexing won't shift your choice), or type a unique name substring in **or type a name**.
- **BUSY Sensitivity:** Choose **`Normal`** (default) or **`Low`** (+3 dB thresholds, 7-of-9 hop persistence for noisy/fluctuating bands), plus an optional **Extra offset (dB)** trim.
- **Auto-expire pending TX (seconds):** Leave blank (`never`) so queued messages wait until BUSY/TX Hold clears, or set a timeout in seconds to auto-drop stale queued items.
- **Digital TX Gain:** Start at **`0.50`**. Keep your OS playback slider near **100%** and adjust transmitter drive at the radio (`USB MOD` / `RF POWER`) so you don't crush codec dynamic range.

### Step 3 — CAT & PTT Control
Choose your PTT driver:
- **FLRIG (XML-RPC):** Easiest if you already run `flrig` (`127.0.0.1:12345`) — gives both PTT and live dial frequency.
- **Hamlib `rigctld`:** Connects to `rigctld` (`127.0.0.1:4532`) for 250+ transceivers, or tick **Start rigctld for me** with a radio preset to let `ohf-modemd` manage `rigctld` automatically.
- **Icom CI-V Serial:** Pick your radio from **Detected...** (e.g., `/dev/ttyUSB0` or `COM3`), baud **`19200`**, and hex CI-V address (**`0x94`** IC-7300, **`0xA4`** IC-705, **`0x98`** IC-7610). *Important:* Set your Icom's **USB SEND** and **USB Keying** to **OFF** so opening the serial port never keys TX.
- **Kenwood / Flex / Elecraft CAT:** Direct serial CAT (`FA;` dial readout + `TX;`/`RX;` or optional split RTS/DTR PTT) with no `rigctld` or `flrig` needed.
- **Serial RTS / DTR:** Hardware pin keying for Digirig, SCU-17, Yaesu/Kenwood interfaces.
- **VOX / SignaLink / External App (TCP 8300 PTT):** Audio-triggered PTT or external-app PTT over TCP `8300` (use the frequency box or QSY dropdown in the Top HUD for spot/ADIF logging).

### Start the Modem & Run Step 4 — Hardware Verification & Zero-ALC Calibration
1. Click **Save & Start / Restart Modem** right below Step 3.
2. Watch the green status text next to the button: it should switch to **`Modem live · CAT 14.1450 MHz`** (if CAT is active) and the **Spectrum + Waterfall** above will come alive immediately.
3. Put your rig into a **dummy load** (or confirm the frequency is clear) and click **Test PTT (0.5 s)**. The rig should key for half a second and unkey cleanly, and a green notice will confirm `PTT test OK`.
4. Press and hold **Hold to Calibrate TX** (momentary), or click **Start Calibration TX (15s)** (hands-free toggle with automatic 15 s watchdog limit; click **STOP** or press **Esc** anytime) while watching your rig's power and ALC meters settle. Adjust your rig's **USB MOD** / **RF POWER** — or drag the **Live Digital TX Gain** slider in Step 4 in real time and click **Save Gain** — so ALC stays at **0 to barely tickling 1 bar**.

### Where Files Are Stored
| Platform | Config (`client.toml`) | Inbox, JSONL Logs & ADIF (`ohf_qso_log.adi`) |
| :--- | :--- | :--- |
| **Linux** | `~/.config/open-hf-2800/` | `~/.local/share/open-hf-2800/` |
| **Windows** | `%APPDATA%\open-hf-2800\open-hf-2800\config\` | `%LOCALAPPDATA%\open-hf-2800\open-hf-2800\data\` |
| **macOS** | `~/Library/Application Support/org.open-hf-2800.open-hf-2800/` | `~/Library/Application Support/org.open-hf-2800.open-hf-2800/` |

*(Named profiles `--profile foo` use `client_foo.toml`, `inbox_foo/`, and `logs_foo/`.)*

---

## 3. Tour of the GUI Elements

![open-hf-2800 Main Window overview with Top HUD, Spectrum/Waterfall, Constellation, and Chat & Files](images/gui_01_overview_chat_files.png)

### Top HUD (Two Compact Status Rows)
- **Row 1 — Station, Daemon & Frequency:**
  - **Callsign pill** (plus a purple `[profile]` pill if launched with `--profile`).
  - **Daemon pill:** Green `LOCAL :<api>/:<ohft>` or `REMOTE :<api>`, yellow `STARTING...`, red `ERROR` (hover for details), or `OFFLINE`, paired with **Start / Stop**.
  - **Dial Frequency:** Live yellow CAT readout (`14.1450 MHz`) when CAT is active, or an editable MHz box (press Enter to set manual frequency for spots and ADIF logs).
  - **Compact Band QSY Dropdown (Profile-Aware):** One-click calling presets driven by your active **Bandplan Profile** (`us-fcc`, `uk-rsgb`, `iaru-r1`, `iaru-r2`, `iaru-r3`, `unrestricted`, or custom/imported `.toml` profiles configured in **Setup → Bandplan Profile**; see the [full frequency table](08-operator-setup-guide.md#6-recommended-operating-frequencies--regional-bandplan-profiles)). Entries are tagged with short labels (`20m W`, `20m N`) and color-coded **`[Wide 2.8k]` / `[Wide 2.7k]`** (cyan) vs. **`[Narrow+OHFD]`** (amber). When **Auto-switch Wide/Narrow on presets** is enabled (on by default), picking a preset switches session mode in both directions (Wide ↔ 500 Hz Narrow+OHFD) without overriding a permanent Setup / `--narrow-only` lock. Tuning into a voluntary 500 Hz bandplan segment while in Wide mode surfaces a non-blocking **`BANDPLAN: ≤500 Hz`** pill with a one-click **`Switch to 500 Hz Narrow`** button (or enable strict enforcement in Setup / `--enforce-bandplan`).
  - **`Report` button & `Logs` toggle (far right):** **Report** opens the 1-click Diagnostics & Feedback dialog (exports a privacy-safe `ohf-report-*.zip` bundle containing `report.json`, recent UTC `.jsonl` session logs, daemon output, and optional failed-burst WAVs, with buttons to open a pre-filled GitHub Issue, open your email client, or copy a plain-text summary). **Logs** toggles the live bottom daemon diagnostics drawer.
- **Row 2 — Live RF & Link Telemetry:**
  - **RF State pill:** **`RX`** (green, clear), **`BUSY`** (amber, non-protocol signal or burst detected on channel), or **`TX`** (red, transmitting).
  - **Shared-Channel MAC pills (`NAV` & `CSMA`):** On shared calling and roundtable channels, **`NAV X.Xs`** (Virtual Carrier Sense / Network Allocation Vector from overheard third-party bursts) and **`CSMA X.Xs`** (slotted random contention backoff) show why a queued datagram is politely holding off rather than colliding with another QSO.
  - **`QSY <PHASE>` pill & `Cancel QSY`:** Appears whenever a coordinated CAT QSY handshake is active (`PROPOSING`, `AWAITING_APPROVAL`, `TUNING`, or `PROBING` with fallback countdown). Click **`Cancel QSY`** anytime to abort the move (and immediately roll CAT back to the original frequency if already probing).
  - **`Override BUSY` checkbox:** Attended-operator override if heavy local noise (S9+ QRN/plasma RFI) keeps the busy detector tripped (also bypasses NAV/CSMA backoff). Always listen first! Disabled in `--unattended` mode.
  - **`TX Hold` & `Abort` buttons:** **`TX Hold`** pauses all transmissions immediately (halting any in-progress burst and holding queued items until released); red **`Abort`** cancels any active TX, connect, or retry loop right away.
  - **Active Link pill & Global `CONNECTED` Session Banner:** Shows `IDLE · G2 (1800 bps)` when idle, or turns bright green (`CONNECTED · <PEER> · G4 (5400 bps)`) alongside an always-visible full-width green **`CONNECTED`** banner across every tab (with peer callsign, live gear/bps, RX SNR, quick **`Open Chat`** jump when on another tab, **`Disconnect`**, and **`Abort`**).
  - **`ID XXs` button:** Counts down to the next automatic **FCC § 97.119** 10-minute station ID; click anytime to transmit an explicit ID frame on demand.
  - **`TX CHECK` badge:** Live transmitter-cleanliness self-check from peer EVM reports (hover for full details):
    - Grey **`TX CHECK: --`**: No wide-gear peer reports yet.
    - Amber **`TX UNCONF (-21.0 dB)`**: Reports received, none yet ≤ −26 dB EVM (normal on noisy/fading paths).
    - Green **`TX CLEAN (-27.5 dB)`**: Peer measured ≤ −26 dB EVM — proves your transmitter splatter is well inside the 2.8 kHz Part 97 limit with margin.
    - Red **`CHECK ALC (-16.0 dB)`**: 10+ reports all worse than −20 dB EVM — check rig drive, ALC, or RF feedback.
  - **Live Operator Coaching & Channel Health (`ohf-app::coaching`):**
    - **Channel-Health Strip:** Shows live `Doppler (Hz)`, `Delay Spread (ms)`, and `QRN Blanked (%)` so you can see immediately why ACM is holding a lower gear vs. climbing.
    - **`TX DRIVE HOT` & `NARROW IF FILTER` coaching pills:** Automatically flags flat-channel TX EVM/SNR divergence (ALC/drive too hot) or consistent outer-edge IF filter roll-off, paired with a compact **16-bin `H(f)` passband sparkline** next to the constellation.
    - **Post-QSO Efficiency Summary:** Displays your achieved `% of channel ceiling` and effective L2 `Eb/N0` after connected transfers and records it inside `ohf-report-*.zip`.

### RF Instrument Deck (Drag the Horizontal Bar Below It to Resize)
- **Spectrum Scope (top-left):**
  - **Cyan trace:** Live smoothed RX audio spectrum (`0 – 3,600 Hz`, showing both the 2.8 kHz SSB passband and adjacent filter skirt roll-off).
  - **Amber trace:** Decaying peak-hold (toggle with **Peak**, clear with **Clr**).
  - **Passband / Slot Overlays:** Shaded `200 – 2,800 Hz` wide passband plus the four 500 Hz narrow slots **`S1` (600 Hz)**, **`S2` (1150 Hz)**, **`S3` (1700 Hz)**, and **`S4` (2250 Hz)**.
  - Hover anywhere for a live **Hz crosshair**.
- **GPU Ring-Buffer Waterfall (bottom-left):**
  - Smoothly scrolls newest spectrum rows downward at your selected refresh rate (**`30 / 60 / 90 / 120 / 144 Hz`**, with actual measured `(fps)` displayed right beside it).
  - **Click anywhere on the spectrum or waterfall** to snap your active TX/RX slot to **`S1`–`S4`** (narrow) or **`1500 Hz`** (wide).
  - **Floating Callsign Tags:** Decoded bursts and micro-beacons stamp a green pill (`NT7S-2 G2 +22dB`) directly onto the waterfall that scrolls down in lockstep with the signal.
  - **Controls strip:** `FPS` selector, **`Ref` (dB)** ceiling, **`Span` (dB)** dynamic range, **`Colormap`** (`Classic SDR`, `Viridis`, `Inferno`, `Amber Mono`), **`Peak`** toggle, and **`Clr`**.
- **Constellation Scope (top-right):**
  - Plots the equalized I/Q symbol cloud from the most recent decoded burst along with Gear (`G0`–`G7` / `N1`–`N3`), **SNR**, **EVM**, and carrier frequency. Tight dots mean a clean linear link; smeared or compressed outer rings indicate noise, QSB, or transmitter overdrive.
- **RX & TX Audio Level Meters (bottom-right):**
  - Shows short-window RMS bar + amber Peak tick in dBFS. Keep idle RX band noise roughly between **−60 and −25 dBFS** so strong signals never hit `0 dBFS` (the **`RX`** label turns red if ADC clipping occurs).

---

## 4. Section-by-Section Guide

### Tab 1 — `Chat & Files` (1-to-1 Reliable ARQ Sessions & General CQ)
Built for full keyboard-to-keyboard conversations and resumable file transfers over a single connected L2 session:
- **Top Session Bar:**
  - **`IDLE` / `CONNECTED` pill** + **`Peer:`** field (automatically fills and locks when another station connects to you, and clears automatically when the link disconnects).
  - **`Heard...` dropdown:** Quick-pick any recently heard callsign.
  - **Initial Gear dropdown (`G0`–`G7`, `N1`–`N3`):** Starting gear for `CONNECT` or `Send CQ` (once connected, ACM automatically climbs up to `G7` or drops down to `G0` as SNR changes).
  - **`Connect` / `Disconnect` / `Abort` buttons:** Opens a 1-RTT L2 link, gracefully closes the session (sending an automatic § 97.119 EOT ID — plus raised-cosine audio CW ID at 18 WPM / 750 Hz when **CW ID (EOT / 10m)** is enabled in Setup), or immediately cancels any active TX / connect / retry loop via the red **`Abort`** button (also available in the Top HUD).
  - **One-Click CQ Connect:** Incoming `CQ` / datagram rows in the Chat pane include an inline **`Connect <CALL>`** button when `IDLE` so you can answer a CQ in one click without re-typing the callsign.
  - **`CQ` box + `Send CQ` button:** Transmits a single-shot FEC-protected `CQ` datagram on the active slot (`Stream #0`, zero ARQ turnaround).
  - **`🔁 Auto-CQ` + `⏱ 45s / 30m` Timer Settings:** Periodically calls CQ at your chosen interval (`15–600 s`, presets `30/45/60/90/120 s`) with an automatic **safety timeout** (`1–240 min`, presets `10/15/30/60/120 m`) so you can drum up activity without ever leaving your rig calling indefinitely. Defers automatically if the channel is busy/RX-synced, displays a live countdown strip (and a clickable `⏹ AUTO-CQ MM:SS` stop badge in the Top HUD across all tabs), and **automatically stops** the moment a peer connects or sends a reply addressed to your callsign.
- **Coordinated CAT QSY Strip (shown when `CONNECTED` with live CAT — Rust `ohf-modemd` only):**
  - Move an active 1-to-1 session off a busy calling channel—or across bands as propagation shifts—without dropping the session: click **`+5 kHz`** / **`-5 kHz`**, or enter any relative offset (`+10`), frequency (`14.120`), or band (`40m`) with an optional **`500 Hz`** narrow toggle and click **`QSY Peer`**.
  - **Fail-safe 2-phase handshake & atomic rollback:** The peer acknowledges `accept` on the old frequency before either rig retunes, then both sides perform LBT-gated `confirm` probes on the target frequency (followed by an initiator `commit` notice and a responder post-commit guard). If the target slot is busy or dead and bidirectional contact isn't verified within `fallback_sec` (default `30 s`), or if the session drops mid-probe, both radios **atomically roll back** to the original dial frequency and Wide/Narrow mode.
  - **Bandplan & Cross-Band Safety:** Statutory `legal` restrictions block unsafe targets automatically. Voluntary bandplan advisories and **cross-band** moves (for bands not listed in Setup's `auto_bands`) pop up an explicit **Confirm Coordinated QSY** modal on the initiator and an **Incoming Coordinated CAT QSY Request** (`Accept QSY` / `Decline`) modal on the responder so no station ever transmits into the wrong antenna.
- **Left Pane — Interactive Chat (`URGENT` Stream `#1`):**
  - Full 8-bit clean **UTF-8 & emoji** support, with each message stamped with its UTC time and RF frequency (e.g., `14.1465 MHz`) so earlier messages stay clear even after you change bands.
  - Press **Enter** or click **Send** to transmit. Because chat uses `URGENT` Stream `#1`, your typed messages immediately preempt any background file transfer mid-stream!
- **Right Pane — Resumable Files, QSL Studio & Inbox (`Stream #2`):**
  - **`📁 Choose & Send File...`:** Opens your OS file picker without freezing the waterfall, packs the file with a CBOR metadata header + SHA-256 hash, and queues it over `DATA_BURST` reliable transfer.
  - **`🪪 Send QSL...` (Template-Based QSL Card Studio):** Opens a live preview dialog that auto-populates an ASCII QSL card with your callsign, peer callsign/grid, UTC time, live CAT frequency/band, active gear, RX SNR bar, EVM, multipath delay spread, and `tx_check` report, then transmits it over Stream `#2` (archiving a copy and bumping your serial counter). Supports drop-in custom `.txt` / `.qsl` templates via **`📥 Import Template...`** or **`📂 Templates Folder`** — complete with an auto-seeded `AGENT_INSTRUCTIONS.md` tag guide for humans and AI agents (see [docs/17-qsl-templates-and-agent-guide.md](17-qsl-templates-and-agent-guide.md)).
  - **Paste path / Drag-and-drop:** You can also paste a path (`file://` prefixes stripped automatically) or drop a file directly onto the window (on X11, Windows, and macOS; on Wayland/Hyprland use **Choose & Send File...**).
  - **Abort Active Transfer:** Click the red **`Abort`** button on any active outgoing (`TX`) or incoming (`RX`) file card to cancel that file transfer and notify the peer without dropping your connected chat QSO.
  - **Always-On Auto-Inbox:** Incoming files save automatically without any action by the receiver, verify **`SHA-256 PASS`**, and automatically resume (`STREAM_RESUME`) if propagation drops and you reconnect.
  - **Opening Received Files:** **Double-click** anywhere on a completed transfer card (or click its **`Open`** button) to open the file in your system default app, or click **`Open Inbox`** at the top right to browse your inbox folder.

### Tab 2 — `Rapid QSO (4-Slot)` (Zero-Handshake POTA / SOTA / Contest & Beacons)
Built for fast connectionless exchanges (`StreamID.QSO`) and propagation micro-beacons without session overhead or FT8's 15-second clock grid:

![Rapid QSO 4-Slot tab annotated walkthrough](images/gui_02_rapid_qso.png)

- **Slot & Beacon Bar:** Click **`S1 (600 Hz)`**, **`S2 (1150 Hz)`**, **`S3 (1700 Hz)`**, **`S4 (2250 Hz)`**, or **`Wide (1500 Hz)`** (synced with clicks on the waterfall), or click **`Send Micro-Beacon`** to transmit an L1 header-only beacon carrying your callsign+SSID, 4/6-char grid, TX power, and capability flags (**0.45 s** in Wide `G1`, **3.14 s** in 500 Hz Narrow `G0`).
- **QSO Macro & Logging Bar:**
  - Fields: **`Work:`** (target callsign), **`Grid:`**, **`S:`** (sent SNR report), **`R:`** (received SNR report), **`Note:`** (e.g., `POTA US-1234`).
  - **Editable CQ Message (`CQ Msg:`):** Defaults to **`CQ DE {CALL} {GRID}`** (`{CALL}` and `{GRID}` expand automatically from Setup, or type any literal CQ text such as `CQ POTA US-1234 DE {CALL} {GRID}`). Saved automatically in your config.
  - One-click macros: **`CQ`** (transmits your configured CQ message), **`Reply`** (`<THEM> DE <YOU> <S> <GRID>`), **`RRR 73`**, plus a free-text **`Send QSO Burst`** box.
  - **`Log ADIF`:** Appends a standard **ADIF 3.1.4** record (`MODE=DATA`, `SUBMODE=OHF2800` or `OHF500`, `FREQ`, `BAND`, `RST_SENT/RCVD`, `GRIDSQUARE`, `COMMENT`) to `ohf_qso_log.adi`.
- **Heard Stations (left table):**
  - Lists every station decoded from CQs, QSOs, micro-beacons, or data frames with Slot, Gear, SNR, Grid, and Age.
  - **Single-click** highlights a row.
  - **Double-click** any row to automatically populate **`Work:`**, **`Grid:`**, **`S:`**, snap the waterfall to that station's **Slot**, *and* pre-fill **`Peer:`** in the Chat & Files tab!
- **Live 4-Slot Activity (right feed):**
  - Real-time stream of all overheard QSOs and beacons across all four 500 Hz slots and Wide mode, labeled with UTC time, RF frequency (when known), audio carrier slot, and SNR. **Double-click** any `SRC -> DST` callsign here to populate `Work:` and `Peer:` too.

### Tab 3 — `Roundtable` (`#TALKGROUP` Nets, 1-Hop Skip-Zone Relay & Multicast Bulletins)
Built for multi-station HF nets, EmComm traffic, and group ragchews on a shared channel using `open-hf-2800`'s Virtual Carrier Sense (`NAV`) and slotted `CSMA/CA` backoff *(Rust `ohf-modemd` only)*:

![Roundtable tab with #TALKGROUP chat, 1-hop skip-zone relay, and FLAMP multicast bulletins](images/gui_05_roundtable.png)

- **Left Pane — `#TALKGROUP` Roundtable Chat & 1-Hop Skip-Zone Relay:**
  - **Active Talkgroups:** Type a group name (e.g., `#OREGON`, `#POTA`, `#ARES` — leading `#` added automatically) and click **`Join`**. Joined groups appear as clickable pills; click **`×`** to leave a group, or save persistent groups in **Setup → Auto-Join Talkgroups**.
  - **Group Chat Feed:** Talkgroup messages stay cleanly separated from 1-to-1 **Chat & Files** and **Rapid QSO**. Select a joined `#GROUP`, type a message, and press **Enter** or click **`Send`** to broadcast an FEC-protected talkgroup datagram.
  - **Attended 1-Hop Skip-Zone Relay (`StreamId::Relay = 14`):** Toggle **`1-Hop Auto-Relay (Attended)`** to automatically re-broadcast heard `#TALKGROUP` messages once (TTL = 1 hop, duplicate-suppressed, randomized backoff with overhear suppression so only one relay station keys up), or click **`Relay Last`** to manually repeat the latest heard message to help stations in each other's skip zone. Relayed messages display a **`via <CALL>`** badge. *Safety:* Relay TX is **attended-only** and hard-refused in `--unattended` mode.
- **Right Pane — FLAMP-Style Multicast Bulletins (`StreamId::Bulletin = 13`):**
  - **Send a Bulletin:** Pick a destination (`#GROUP` or `QST`), enter a title, and either type short text and click **`Send Text Bulletin`**, or choose any file up to **64 KiB** via **`Browse…`** and click **`Send File`** (`zstd`-compressed, split into numbered blocks with a SHA-256 digest).
  - **Passive Receive & Missing-Block Fills:** All listening stations passively assemble incoming bulletin blocks (shown as live `[have/total]` progress cards keyed by `(origin, bid)`). When every block arrives and verifies **`SHA OK`** (SHA-256), the bulletin saves automatically to your inbox with an **`Open`** button.
  - **`Request Fills` / `Send Fills` / `Rebroadcast All`:** If fading knocked out a few blocks, click **`Request Fills`** on the incomplete card to transmit a compact missing-block list. Either the original sender or **any third station** holding the complete bulletin can click **`Send Fills`** to transmit only the missing blocks (or **`Rebroadcast All`** to resend the entire bulletin). *Safety:* All bulletin TX (send, request fills, send fills) is **attended-only** and disabled/refused in `--unattended` mode; passive bulletin reception remains active.

### Tab 4 — `Deep-SNR (OHFD)` (Asynchronous `OHFD30/60/120` Beacons & Telemetry, `v0.6.0+`)

- **Zoomed Slow Waterfall & Fine Spectrum (`200 Hz` span):** Monitors `ohfd_center_hz ± 100 Hz` (default `2500–2700 Hz`, shaded with a `D` band on the main RF Deck) at `0.78125 Hz/bin` with toggleable **`1s/row (4m)`** / **`2s/row (8m)`** scroll, **`RX Listening`** toggle, **`Center (Hz)`** tuning, and **`Dump IQ`** rolling 800 Hz capture export.
- **OHFD TX Composer:** Select **`OHFD30`** (27.5 s / 50 Hz), **`OHFD60`** (55 s / 25 Hz), or **`OHFD120`** (110 s / 12.5 Hz), choose **Beacon** (Schema 0, optional 5-char tag) or **Short Text** (Schema 4, up to 6 chars), leave **Offset Hz** blank for automatic random spread, and click **`Transmit`** (requires an idle link and clear channel).
- **Decodes Table & Opt-In `ohf-igate`:** Displays live decodes (`UTC`, `Tier`, `Callsign`, `Grid`, `Pwr`, `SNR`, `Drift`, `Stage`, `Audio Hz`, `Payload`) logged to `ohfd_decodes_YYYY-MM-DD.jsonl`, plus a status banner when opt-in **APRS-IS**, **SondeHub Amateur**, or **PSKReporter OHFD** fan-out is enabled in **Setup & Calibration**. See **[docs/21-ohfd-deep-snr-and-igate-guide.md](21-ohfd-deep-snr-and-igate-guide.md)** for the full waveform, 8-schema, and iGate specification.

### Tab 5 — `Winlink / Pat` (VARA-HF Compatible P2P & KISS TNC Bridges)

![Winlink, Pat, and KISS TNC Bridges tab annotated walkthrough](images/gui_03_winlink.png)

- **1. VARA-HF Compatible TCP TNC (`127.0.0.1:8300` / `:8301`):** Toggle **Enable VARA-HF compatible TCP TNC Shim** (applies on daemon restart), monitor live Pat / Winlink Express / BPQ32 client connection state and in-flight B2F buffer bytes, and copy the ready-to-use `varahf` JSON snippet for `pat configure`.
- **2. Optional KISS-over-TCP TNC (`127.0.0.1:8100`):** Enable KISS-over-TCP (applies on daemon restart) to bridge APRSISCE/32, PinPoint, YAAC, or BPQ32 KISS frames onto FEC-only Stream `#12` with automatic § 97.119 ID and LBT.
- While Pat transfers P2P email or EmComm forms, you can watch the entire session live on `ohf-gui`'s waterfall, constellation, and `TX CHECK` HUD!

---

## 5. How to Make QSOs (Step-by-Step Playbooks)

### Playbook A — Calling CQ & Running a 1-to-1 Chat + File QSO (Wide 2.8 kHz)
1. Tune your rig (`USB-DATA`, 2.8–3.0 kHz filter) to an open trial frequency (e.g., `14.145 MHz` or `7.088 MHz`). Confirm the RF pill reads **`RX`** (clear).
2. In **`Chat & Files`**, check that the active slot is **Wide (`1500 Hz`)** and initial gear is **`G2`** (good balance of speed and sensitivity; use `G1` on noisy bands).
3. Edit the CQ box if desired (e.g., `CQ CQ OPEN-HF-2800 CN85`) and click **`Send CQ`**.
4. When another station answers with `CONNECT`, your window automatically switches to **`CONNECTED`**, populates and locks **`Peer:`** with their callsign, and prints `Link state -> CONNECTED`.
5. Type in the chat box and press **Enter** to chat—ACM automatically climbs to `G4`/`G6`/`G7` if SNR supports it.
6. To send a photo, weather chart, or text file during the QSO, click **`📁 Choose & Send File...`**. Keep chatting while it transfers—your chat lines preempt the file chunks automatically!
7. When finished, click **`Disconnect`**. Both stations cleanly return to **`IDLE`**, clear `Peer:`, and satisfy § 97.119 EOT identification automatically.

### Playbook B — Answering a CQ (Search & Pounce Connected QSO)
1. Watch the waterfall for a floating green callsign tag or check **`Heard Stations`** in **`Rapid QSO`** (or the **`Heard...`** dropdown in **`Chat & Files`**).
2. **Double-click** their callsign in **Heard Stations** (or pick them from **`Heard...`**) to fill **`Peer:`**.
3. Switch to **`Chat & Files`** (if not already there) and click **`Connect`**.
4. Once the badge turns green **`CONNECTED`**, type your greeting and press **Enter**.

### Playbook C — Fast POTA / SOTA / Contest QSOs on the 4×500 Hz Slots (Zero Handshake)
Four narrowband QSOs can share a single 2.8 kHz SSB passband simultaneously without interfering:
1. Open the **`Rapid QSO (4-Slot)`** tab.
2. **If activating / calling CQ:**
   - Click an open 500 Hz slot (`S1 600`..`S4 2250 Hz`) either on the waterfall or the slot bar.
   - Optionally click **`Send Micro-Beacon`** (3.14 s `G0` burst with your grid & power) so weak-signal hunters spot you.
   - Click **`CQ`** to send a rugged `N1` (240 bps, QPSK R1/2) CQ burst on that slot.
   - When a hunter replies, **double-click** their callsign in **Heard Stations** or the **Live 4-Slot Activity** feed → `Work:`, `Grid:`, `S:`, and their exact slot auto-fill.
   - Click **`Reply`**, wait for their report, enter their received report in **`R:`**, click **`RRR 73`**, and click **`Log ADIF`**.
3. **If hunting (S&P):**
   - Leave your VFO parked on the calling frequency—all 4 slots (`S1`–`S4`) decode simultaneously!
   - Spot an activator in **Heard Stations** or the activity feed and **double-click** them (your TX slot snaps to their exact 500 Hz channel automatically).
   - Click **`Reply`** when their burst ends, finish with **`RRR 73`**, and click **`Log ADIF`**.

### Playbook D — Peer-to-Peer Winlink Email with Pat
1. In `ohf-gui`, open the **`Winlink / Pat`** tab and ensure the TNC Shim is enabled (`127.0.0.1:8300` / `:8301`).
2. Configure Pat (`pat configure`) using the snippet shown in the tab (keep `"ptt_ctrl": false` so the modem daemon owns PTT; use `"bandwidth": 2750` for Wide or `"bandwidth": 500` for 30 m / narrowband).
3. On the listening station, run `pat http` (auto-arms `LISTEN ON`).
4. On the sending station, compose a **P2P Only** message in Pat and connect via `VARA HF` → target callsign (`P2P`). Watch the live signal, constellation, and gear climb right inside `ohf-gui`!

### Playbook E — Two-Rig Dummy-Load Bench Test on One PC
You can test every feature end-to-end on your bench with two transceivers connected to the same computer:
1. Put both rigs on **dummy loads**, low power, same `USB-DATA` frequency (e.g., `14.145 MHz`).
2. Launch two independent GUI profiles:
   ```bash
   ohf-gui &                 # Window 1: e.g. NT7S-1 on IC-7300 (CI-V 0x94)
   ohf-gui --profile ic705 & # Window 2: e.g. NT7S-2 on IC-705  (CI-V 0xA4)
   ```
3. Configure each window's callsign+SSID, USB audio codec, and CI-V port in **Setup & Calibration**, click **Save & Start / Restart Modem** in both, verify **Test PTT**, and run live RF chat, file transfers, micro-beacons, and 4-slot QSOs side-by-side!

### Playbook F — Running a `#TALKGROUP` Net, 1-Hop Relay & Multicast Bulletin
1. Tune all net stations to the same calling/net frequency (respecting your active **Bandplan Profile**; switch to **500 Hz Narrow** if your region's bandplan calls for ≤ 500 Hz there).
2. Open the **`Roundtable`** tab (or **`3`** in `ohf-tui`), join your net's group (e.g., `#ARES` or `/join #ARES`), and optionally add it to **Setup → Auto-Join Talkgroups**.
3. Check in and exchange messages in the **Roundtable** chat box. Because every station runs Virtual Carrier Sense (`NAV`) and slotted `CSMA/CA` backoff, stations defer politely when they hear other bursts on channel instead of doubling.
4. If two stations cannot copy each other directly across a skip zone, one mid-path attended station can enable **`1-Hop Relay`** (or click **`Relay Last`** / `/relay last`). Relayed lines appear with a `via <CALL>` badge and never loop.
5. To distribute a net schedule, ICS-213 form, or weather advisory (≤ 64 KiB) to everyone at once, send it from the **Multicast Bulletins** pane (or `/bulletin file #ARES advisory.txt`). Any station missing blocks clicks **`Request Fills`**, and Net Control (or any station with 100% copy) clicks **`Send Fills`** until every station shows **`SHA OK`**.

### Playbook G — Fail-Safe Coordinated CAT QSY Off a Calling Channel
1. Connect 1-to-1 on a shared calling frequency (e.g., `14.145 MHz`) with live CAT active on both rigs (`FLRIG`, `rigctld`, CI-V, or Kenwood).
2. In **`Chat & Files`**, look at the **Coord QSY** strip below the session bar, type **`-3`** in its box and click **`QSY Peer`** (in `ohf-tui`, run `/qsy-peer -3`). Avoid the **`+5 kHz`** button on `14.145 MHz`: it lands on `14.150 MHz`, above the US data segment, so the `us-fcc` profile refuses it; **`-5 kHz`** lands on the `14.140 MHz` TransCanada Net.
3. If the move is same-band (≤ 25 kHz) with no bandplan advisory and the peer has **Auto-accept clean same-band QSY** enabled, the peer replies `accept`, both rigs retune to `14.142 MHz`, verify the slot via LBT-gated `confirm`/`commit` probes, and seamlessly continue the existing L2 session without reconnecting.
4. If `14.142 MHz` turns out to be busy or dead (or you click **`Cancel QSY`**), both rigs automatically roll back to `14.145 MHz` within `fallback_sec` (default 30 s) with your session still intact.
5. For a **cross-band QSY** (e.g., moving from `20m` to `40m` at dusk), both operators get an explicit confirmation prompt to verify antennas/ATUs first (unless the target band is already listed in **Setup → Auto-QSY Antenna Bands**).

---

## 5a. Native Terminal UI (`ohf-tui`) for SSH, Headless & Modest PCs

`ohf-tui` is a lightweight, keyboard-first native Rust terminal interface (`ratatui` / `crossterm`) bundled alongside `ohf-gui` and `ohf-modemd` on all five release platforms (Windows, Linux x86_64 `.deb`/`.AppImage`/`.tar.gz`, Arch/Omarchy, Raspberry Pi ARM64 `.deb`, and macOS ARM64). It shares the exact same `ohf-app` core and `client.toml` profiles as `ohf-gui` under a compiler-enforced **GUI ↔ TUI parity contract** (`ohf-app::parity`), with zero GPU or desktop environment required.

### Launch Modes
```bash
# 1. Default (Attach): connects to an already-running ohf-modemd (e.g., over SSH on a Raspberry Pi)
#    Quitting ohf-tui leaves ohf-modemd running uninterrupted!
ohf-tui
ohf-tui --host 100.64.0.12 --api-port 7350 --telemetry-port 7351

# 2. Standalone Local: spawns & supervises ohf-modemd using your saved client.toml profile
ohf-tui --local
ohf-tui --local --profile ic705 --fps 15 --no-rf-deck

# 3. Linux AppImage: pass --tui to launch ohf-tui directly from the single AppImage file
./open-hf-2800-*-linux-x86_64.AppImage --tui --local
```
*(On Windows, launch **Start Menu → open-hf-2800 → open-hf-2800 Terminal UI (TUI)** or run `ohf-tui.exe` from PowerShell/Command Prompt.)*

### Chat & Files Workflow in `ohf-tui` (Tab `1`)

![ohf-tui Chat and Files annotated walkthrough](images/tui_01_chat_files.png)

`ohf-tui` uses a clean two-mode bottom bar (**`[NORMAL]`** for navigation/hotkeys, **`[INPUT]`** for typing) so you never accidentally transmit while switching tabs:

1. **Tune & check the channel:** Press `/` and type `/qsy 20m` (or `/qsy 14.145` / `/qsy -3`), then confirm the top bar shows your dial frequency and the RF Deck (`F2` toggles it) shows a clean RX floor.
2. **Call CQ or connect:**
   - **Call CQ:** Press `/` → `/cq CQ CQ DE NT7S-1 CN85` + `Enter` (or `/autocq start 45 30` for timed Auto-CQ; stops automatically on reply/connect).
   - **Connect directly:** Press `/` → `/connect W7AW` (or `/c W7AW G2`) + `Enter`. The top status bar switches to `CONNECTED -> W7AW · G4 (5400 bps)`.
3. **Chat (preemptive URGENT Stream `#1`):** Press **`i`** (or `Enter`) to enter **`[INPUT]`** mode, type your message, and press **`Enter`** to transmit. Press **`Esc`** whenever you want to return to **`[NORMAL]`** mode (use `j`/`k` or `PgUp`/`PgDn` to scroll history, `End` to snap back to latest).
4. **Send & receive files mid-QSO (`Stream #2`):** Press `/` → `/file ~/Documents/report.pdf` + `Enter`. Live TX progress appears in the right-hand **File Transfers** pane while you keep chatting (chat automatically jumps ahead of file chunks). Incoming files save to your inbox automatically with **`OK (SHA256)`**.
5. **Finish cleanly:** Press `/` → `/disconnect` (triggers § 97.119 EOT ID), then **`Ctrl+Q`** to quit (detaching leaves a remote/Pi `ohf-modemd` running).

### Rapid QSO (4-Slot) Workflow in `ohf-tui` (Tab `2`)

![ohf-tui Rapid QSO 4-Slot annotated walkthrough](images/tui_02_rapid_qso.png)

Press **`2`** in `[NORMAL]` mode to switch to **Rapid QSO**, designed for fast one-key POTA/SOTA/contest operation across the four 500 Hz slots (`600 / 1150 / 1700 / 2250 Hz`) and Wide (`1500 Hz`):

1. **Pick a slot & watch activity:** Press **`s`** to cycle your active TX carrier slot (`600` → `1150` → `1700` → `2250` → `1500 Hz`, shown in the panel title `s=Slot(600Hz)`). Overheard CQs, beacons, and exchanges stream into the **4-Slot Rapid QSO Feed** at bottom-left, with calls addressed to your callsign highlighted in bright green, while **Channel Health & Coaching** at bottom-right shows live Doppler, Delay Spread, QRN Blanked %, and ACM status.
2. **Call CQ or Auto-CQ with one key:** Press **`c`** to transmit a CQ burst on your active slot, **`a`** to toggle Auto-CQ, or `/` → `/beacon` to send a propagation micro-beacon.
3. **Answer a heard station:** Use **`↑`/`↓`** (or `j`/`k`) to highlight any row in **Heard Stations** (cyan bar), then press **`Enter`** to connect directly on **their exact carrier frequency** (e.g., `K7POTA` on `600 Hz`) — or press `/` → `/cq K7POTA DE NT7S-1 +14 CN85` for a zero-handshake QSO burst.
4. **Log to ADIF 3.1.4:** Press **`l`** for an instant one-key ADIF entry using the highlighted station's callsign, frequency, `OHF500`/`OHF2800` submode, SNR, and grid — or press `/` → `/log K7POTA +14 +12 CN85 POTA US-3182` to include both RST reports and a park/summit note. Press **`C`** (`Shift+C`) to clear the heard table.

### Roundtable, Bulletins & Coordinated CAT QSY in `ohf-tui` (Tab `3` & Slash Commands)

![ohf-tui Roundtable Tab 3 with #TALKGROUP chat, 1-hop relay, and FLAMP bulletins](images/tui_03_roundtable.png)

Press **`3`** in `[NORMAL]` mode to open the **Roundtable** tab (active `#TALKGROUP` pills, live talkgroup feed with `via` relay tags, and FLAMP bulletin progress cards):
- **Talkgroups & Relay:** `/join #OREGON`, `/say #OREGON Good evening net`, `/leave #OREGON`, `/relay on|off`, `/relay last`.
- **Multicast Bulletins:** `/bulletin list`, `/bulletin send #OREGON Net Check | 0200Z net open`, `/bulletin file #OREGON form.txt`, `/bulletin req <ORIG> <BID> [DST]`, `/bulletin fill <BID> [DST]`.
- **Coordinated CAT QSY (when `CONNECTED` with live CAT):** `/qsy-peer +5` (or `/qsy-peer 40m --confirm` for cross-band / bandplan-advisory confirmation). When a peer proposes a QSY that requires approval, the header bar highlights the pending request — respond with `/qsy-accept` or `/qsy-decline`, or abort an active move with `/qsy-cancel`.

### Global Safety Hotkeys, Slash Commands & Setup Tab
- **Always-Active Global Safety Hotkeys:**
  - **`F10` / `Ctrl+A`:** Immediate **Abort TX & Auto-CQ** (works from any tab or `[INPUT]` mode).
  - **`F8` / `Ctrl+T`:** Toggle **TX Hold** (halts in-flight TX and pauses queued items).
  - **`F9`:** Send explicit § 97.119 **CW / Station ID** now.
  - **`F2`:** Collapse/expand the live **RF Spectrum & RX/TX Audio Meter Deck**.
  - **`1`–`7` / `F1`:** Switch tabs (**`1` Chat**, **`2` Rapid QSO**, **`3` Roundtable**, **`4` Queue**, **`5` Setup**, **`6` Help**, **`7` OHFD Deep-SNR**).
  - **`Ctrl+Q`:** Clean quit (detaches without stopping remote/systemd daemons; stops managed `--local` daemons cleanly).
- **Command-Bar Slash Commands (press `/` from any tab):**
  - Link: `/connect <CALL> [gear] [carrier_hz]` (`/c`), `/disconnect` (`/d`), `/abort`
  - Calling: `/cq [text]`, `/autocq [start [interval_s] [timeout_m] [msg] | stop]`, `/beacon`, `/id`
  - Roundtable & Bulletins: `/join <#GROUP>`, `/leave <#GROUP>`, `/groups`, `/say <#GROUP> <message>`, `/relay [on|off|last [#GROUP]]`, `/bulletin list`, `/bulletin send <#GROUP|QST> <title> | <text>`, `/bulletin file <#GROUP|QST> <path>`, `/bulletin req <ORIG> <BID> [DST]`, `/bulletin fill <BID> [DST]`
  - Files & queue: `/file <path>`, `/cancel [seq|all]`, `/hold [on|off]`, `/tx-expire <seconds|off>`
  - Radio: `/qsy <freq|band|+kHz|-kHz>` (e.g. `/qsy 14.145`, `/qsy 80m`, `/qsy 80m n`, `/qsy -3`), `/qsy-peer <freq|band|+kHz|-kHz> [fallback_s] [--narrow] [--confirm]`, `/qsy-accept`, `/qsy-decline`, `/qsy-cancel`, `/narrow on|off`, `/tx-gain <0.05..1.50>`, `/ptt-test [ms]`
  - Bandplan profiles: `/profile` (list), `/profile <id>`, `/profile sync`, `/profile import [--force] <path.toml>`, `/profile duplicate <new-id> [name]`, `/profile enforce on|off`, `/profile reload`
  - Channel: `/busy <normal|low> [extra_offset_db]`, `/ignore-busy [on|off]`, `/clear-heard`
  - Deep-SNR OHFD & iGate: `/ohfd [status|log|on|off|freq <400..3200>|tx [OHFD30|OHFD60|OHFD120] [text]|dump]`, `/igate [status|aprs|sondehub|psk [on|off]]` (plus Tab **`7:OHFD`** hotkeys: `t` tier, `b`×2 transmit, `e` toggle RX, `v` 1s/2s scroll, `d` dump IQ, `c` clear list; see [docs/21](21-ohfd-deep-snr-and-igate-guide.md))
  - Logging & support: `/log <CALL> [rst_sent] [rst_rcvd] [grid] [comment]`, `/diag [summary]` (exports an `ohf-report-*.zip`)
  - Updates: `/update` (check GitHub Releases), `/update-install` (install a release found by `/update`)
  - `/help` (`/?`), `/quit` (`/q`, `/exit`)
- **Setup Tab (`5`):** Full keyboard configuration of callsign, grid, active Bandplan Profile, Auto-Join Talkgroups, QSY auto-accept & `auto_bands` whitelist (pushed live to an attached daemon), audio devices, CAT/PTT driver, BUSY sensitivity and mode toggles. Keys that key the radio or interrupt operation ask for a second press within 3 s: **Test PTT (`t`)**, **Install update (`u`**, when one is available; stops the modem and exits `ohf-tui`), and **Save & reconnect (`s`)** while a link is up. `D` exports a diagnostics bundle.

---

## 6. Quick Troubleshooting

| Symptom | Likely Cause & Fix |
| :--- | :--- |
| **Audio devices list is empty on first run** | Confirm `ohf-modemd` sits next to `ohf-gui` (or set **Daemon Binary Override**), then click **Refresh Devices** in Setup. On Linux, make sure your user can open the sound card (usually the `audio` group). |
| **Test PTT doesn't key the rig** | Click **Save & Start / Restart Modem** *above* Step 4 first so your CAT/PTT settings are active. For Icom CI-V, double-check baud (`19200`), hex address (`0x94` IC-7300 / `0xA4` IC-705), Linux serial permissions (`uucp`/`dialout` group), and `USB SEND = OFF`. |
| **Transmit holds off with `BUSY` in local noise** | Enable **`Override BUSY`** in the Top HUD (attended mode only) after listening to confirm the frequency is clear. |
| **Top HUD shows `RX CPU LOAD` / `RX CPU LAG` (amber) or `RX DROPS` (red)** | The RX audio scanner is saturating your CPU or the audio driver dropped input chunks (decoding fails while drops occur). Amber `RX CPU LOAD` clears automatically after 30 s once load subsides; red `RX DROPS` remains visible for the session. Hover the badge for exact queue depth and shed-block counts; switch Windows off **Battery Saver**, keep **`4-Slot 500 Hz RX`** unchecked in Setup (opt-in for faster 2018+ CPUs), keep Waterfall FPS at **30 Hz** (or **15 Hz**), and close heavy apps. See `README.md` for PC requirements. |
| **Waterfall looks hot or RX level jumps back up after transmitting (Windows)** | `open-hf-2800` has no software RX gain or auto-scaling; Windows **Audio Enhancements** / mic AGC on `Microphone (USB Audio CODEC)` can re-boost capture gain when TX playback opens. Run `mmsys.cpl` → **Recording** → `USB Audio CODEC` → turn **Audio Enhancements OFF**, set **Levels** near `0.0 dB` (~40–55% on IC-7300/PCM2901 rigs), set **Communications** to **Do nothing**, and trim RX level at the radio (`Ref`/`Span` adjust display contrast only). See [WINDOWS.md](../WINDOWS.md#4-audio-levels--zero-alc-calibration). |
| **Constellation looks smeared or `TX CHECK` warns `CHECK ALC`** | Check rig filter width (2.8–3.0 kHz), confirm NB/NR/COMP are **OFF**, set **AGC-SLOW**, keep OS playback near 100%, and reduce rig USB MOD / RF POWER until ALC is 0–1 bar. |
| **Drag-and-drop doesn't work on Linux Wayland/Hyprland** | Upstream `winit 0.30` Wayland doesn't wire file drops yet—use **`📁 Choose & Send File...`** (uses native `xdg-desktop-portal`). |
| **Need to report a bug, trial result, or enhancement** | Click **`Report`** in the top-right corner of `ohf-gui` → **`Export Diagnostics .zip`** to pack `report.json`, recent `.jsonl` logs, daemon output, and optional `failed_bursts/*.wav` into one `.zip`, then click **`Open GitHub Issue`** — or **`Email Report`** (addressed to `milldrum@gmail.com` with `[open-hf-2800]` in the subject) if you don't have a GitHub account. |
