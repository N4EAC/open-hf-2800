# `open-hf-2800` Operator Setup & Field Trial Guide

This guide is written for motivated, experienced amateur HF digital-mode operators (familiar with WSJT-X, JS8Call, FLDIGI, or VARA/Winlink) who want to get `open-hf-2800` on the air quickly on **Windows, Linux, or macOS**.

> **Zero wall-clock sync required.** Unlike FT8/FT4, `open-hf-2800` uses an asynchronous Zadoff-Chu preamble — your computer clock does not need NTP/GPS accuracy.

---

## 1. Compatible Transceivers & Hardware

`open-hf-2800` operates at **48 kHz mono USB audio centered at 1,500 Hz** (`250 – 2,750 Hz` occupied passband) and works with virtually any **linear HF SSB or direct-sampling SDR transceiver**:

| Tier | Example Transceivers | Expected Peak PHY Burst Gear | Notes |
| :--- | :--- | :---: | :--- |
| **Tier 1 (Standard SSB + USB/Audio)** | Icom **IC-7300, IC-705, IC-7610, IC-7100**; Yaesu **FT-710, FT-DX10, FT-DX101, FT-991A, FT-891** (Digirig/SCU-17); Kenwood **TS-590S/SG, TS-890S**; Elecraft **K3/K3S, K4, KX2/KX3**; Xiegu **G90/X6100** | **`G5` – `G7`** (7,500 – 10,500 bps PHY burst rate) | Verified bit-exact through **`G7` (10,500 bps PHY)** on IC-7300 → IC-705! Keep ALC at **0–1 bar** (e.g., ~24 W avg at 100 W PEP on the IC-7300; see Section 3 item 5). |
| **Tier 2 (Direct-Sampling SDR + DPD)** | **FlexRadio 6000/8000** (DAX + CAT), **Hermes-Lite 2 / ANAN / Apache Labs** (Thetis / SparkSDR / piHPSDR + PureSignal DPD) | **`G7`** (10,500 bps PHY burst rate; ~35–44 W avg in models, not yet measured) | PureSignal / DPD removes Class AB AM/AM & AM/PM distortion. |
| **Not Supported for Wide APSK** | Constant-envelope / Class E polar rigs (**QMX, QDX, uSDX/truSDX**) | *(Not recommended)* | APSK relies on linear amplitude modulation across concentric rings. |

> **Note on PHY Burst Rate vs. Sustained L2 Throughput:** Gear bitrates (`G0 = 80 bps` through `G7 = 10,500 bps`) are **in-burst PHY rates**. With **L2 Wire v2 (`0x32`)** multi-subframe `DATA_BURST` aggregation (packing up to 2–6 independently CRC-32-checked subframes per ~3.5–5.5 s over with a single 32-byte 1-codeword selective-bitmap `SACK`), sustained bulk file/email throughput reaches roughly **60–75% of the PHY burst rate** (~6.5–7.5 kbps in `G7`, ~3.5–4.1 kbps in `G4`), while interactive `URGENT` chat preempts bulk bursts immediately as single `DATA` frames.

---

## 2. Installation (Prebuilt Native Packages — Recommended)

Download the release package for your platform from **[GitHub Releases](https://github.com/NT7S/open-hf-2800/releases)**. Every package bundles both the native Rust desktop GUI (**`ohf-gui`**) and the native Rust modem daemon (**`ohf-modemd`**) with **no Python, NumPy, PortAudio, or Rust installation required**:

| Platform | Package | Install & Launch |
| :--- | :--- | :--- |
| **Windows 10 / 11 (x64)** | `open-hf-2800-<ver>-windows-x64-setup.exe` *(or `-portable.zip`)* | Run the per-user installer (no admin required; bundles `ohf-gui.exe`, `ohf-modemd.exe`, and Hamlib 4.7.2 `rigctld.exe`). See **[WINDOWS.md](../WINDOWS.md)** for SmartScreen, audio, and Hamlib setup. |
| **Debian / Ubuntu (x86_64)** | `open-hf-2800-<ver>-linux-x86_64.deb` *(or `.AppImage` / `.tar.gz`)* | `sudo apt install ./open-hf-2800-*-linux-x86_64.deb` — installs `/usr/bin/ohf-gui`, `/usr/bin/ohf-modemd`, desktop entry, and `/usr/lib/systemd/system/ohf-modemd.service`. |
| **Raspberry Pi 4 / 5 (ARM64)** | `open-hf-2800-<ver>-linux-arm64.deb` *(or `.tar.gz`)* | `sudo apt install ./open-hf-2800-*-linux-arm64.deb` — supports desktop `ohf-gui` or headless `systemd` operation via `/etc/open-hf-2800/modemd.env`. |
| **Arch Linux / Omarchy (x86_64)** | `open-hf-2800-*.pkg.tar.zst` | `sudo pacman -U open-hf-2800-*.pkg.tar.zst` (or build locally from [`packaging/arch/PKGBUILD`](../packaging/arch/PKGBUILD) with `makepkg -si`). |
| **macOS Apple Silicon (ARM64)** | `open-hf-2800-<ver>-macos-arm64.dmg` *(or `.tar.gz`)* | Drag **open-hf-2800.app** into Applications. On first run right-click **open-hf-2800.app → Open** (or run `xattr -dr com.apple.quarantine /Applications/open-hf-2800.app`). |

For most desktop operators, launch **`ohf-gui`** and follow the **[Desktop GUI Operator Guide](16-gui-operator-guide.md)** — no command-line flags needed. Sections 4–5 below cover standalone/headless `ohf-modemd` CLI flags, `systemd` service setup, and Pat P2P integration.

Verify a headless CLI install by listing audio devices:
```bash
ohf-modemd --list-audio
```

### Building from Source (Rust Developers)
Requires [Rust / Cargo 1.95+](https://rustup.rs/) (Debian/Ubuntu: `pkg-config libasound2-dev libudev-dev libxkbcommon-dev libwayland-dev libfontconfig1-dev`; Arch: `rust pkgconf alsa-lib fontconfig libglvnd libxkbcommon wayland`):

```bash
git clone https://github.com/NT7S/open-hf-2800.git
cd open-hf-2800/native
cargo build --release --locked -p ohf-gui -p ohf-tui -p ohf-modemd
cd ..
./native/target/release/ohf-gui          # Windows: .\native\target\release\ohf-gui.exe
```

### Legacy Python Reference & Optional Terminal CLI Tools *(Deprecated for Normal Installs)*
> **Deprecated:** Installing via Python/`pip` and running the Phase 3 Python `ohf-daemon` is **deprecated for normal operation** — use the prebuilt native `ohf-gui` + `ohf-modemd` packages above.

If you specifically need the legacy single-purpose Python CLI scripts (`ohf-chat`, `ohf-file`, `ohf-qso`) or want the Python reference implementation for comparison, install into a Python 3.10+ virtual environment — those scripts connect directly to the native Rust **`ohf-modemd`** on `127.0.0.1:7350` *(for everyday terminal/SSH operation, prefer the native Rust **`ohf-tui`** bundled in every release)*:

```bash
python -m venv ohf-venv
source ohf-venv/bin/activate   # Windows PowerShell: .\ohf-venv\Scripts\Activate.ps1
pip install -e .               # or: pip install git+https://github.com/NT7S/open-hf-2800.git
```

---

## 3. Transceiver Settings Checklist (Do This First!)

Getting clean **64-APSK / 128-APSK** (`9,000 – 10,500 bps`) over HF depends heavily on clean linear audio and passband flatness:

1. **Mode:** **`USB-DATA`** (`DATA-U` / `DIGU`) on **all HF bands** (including 80m and 40m).
2. **RX & TX Filter Width:** **`2.8 – 3.0 kHz`** (e.g., Icom `FIL1` 3.0 kHz, TX `TBW WIDE` `100–2900 Hz` or `200–2800 Hz`). Narrower 2.4 kHz filters still work great up to `G4`/`G5`, while `G6`/`G7` benefit from a full 2.8–3.0 kHz passband.
3. **DSP & Speech Processing — TURN ALL OFF:**
   - **Noise Blanker (NB):** **OFF** (rig NB can distort clean APSK peaks; `open-hf-2800` has its own kurtosis-gated QRN blanker)
   - **Noise Reduction (NR / DNR):** **OFF**
   - **Speech Processor / Compressor (COMP):** **OFF**
   - **Auto-Notch (ANF):** **OFF**
   - **TX Equalizer:** **Flat (0 dB)**
4. **RX AGC:** **`AGC-SLOW`** (or `AGC-MID`). Avoid `AGC-FAST` — fast pumping between symbol peaks degrades 64/128-APSK EVM.
5. **RF Power & Drive (Crucial!):**
   - **Set power at the radio, not the PC.** Keep the PC's playback level for the radio's USB audio near 100% and set
     power with the radio's **RF POWER** or **USB MOD level**. Many radios' USB codecs (PCM2901) turn the PC volume into
     digital attenuation inside the chip, down to −64 dB and then mute, so a low PC level buries the signal in the
     codec's own noise.
   - **Drive:** keep ALC at zero or barely moving. On the IC-7300 bench tests, running into ALC didn't increase
     splatter, but it gains nothing either.
   - **Measured splatter** (power in the neighbouring 2.8 kHz channel, G4, see `docs/13-spectrum-results.md`):
     IC-7300 −29.7 to −32.2 dBc, cleanest at full power (100 W peak, about 24 W average); IC-705 −33 to −38 dBc.
     Both keep G4–G7 inside the 2,800 Hz limit, the IC-7300 with only about 100 Hz to spare. Other radios have not
     been measured, so confirm yours with the transmitter check in item 7.
   - **Power Supply Note:** High-order `G7` (128-APSK) is sensitive to 120 Hz/100 Hz ripple on older linear 13.8 V supplies. `open-hf-2800` includes an automatic **blind UW-only 50/60 Hz mains-hum canceller**, so it handles moderate linear-PSU hum automatically, but a clean switching supply or LiFePO4 battery gives maximum headroom.
6. **TX Time-Out Timer (TOT — Belt-and-Suspenders Safety):**
   - `ohf-modemd` runs an independent software **PTT Watchdog (`--tx-timeout 25` s default)** that forces `PTT OFF` + stops audio if a driver ever hangs mid-TX, plus a dead-peer watchdog (`--max-link-timeouts 3`) that stops retrying and drops cleanly to `IDLE` if the far station disappears.
   - As an independent hardware backstop against any OS/USB freeze, also enable your transceiver's built-in **Time-Out Timer (TOT = 3 min)** (e.g., IC-7300 / IC-705: `SET → Function → Time-Out Timer`).

7. **Transmitter check (any radio):** the 2.8 kHz limit counts your radio's distortion as part of the signal, so a
   radio that splatters too much can put G1–G7 over the limit. Every station you work measures your signal's EVM and
   sends it back, and `ohf-gui`'s **`TX CHECK`** badge (or `/status` over the L2 API) shows the best report as `tx_check`:
   - **`confirmed`:** a peer measured −26 dB EVM or better on a G1–G7 burst. That proves splatter of about −31.5 dBc
     or better on any radio, inside the limit with margin.
   - **`not_confirmed`:** no report that good yet. That's normal on weak links, because noise also worsens EVM. To
     confirm, work a strong local station, or transmit into a dummy load and receive yourself on a second receiver
     running `ohf-modemd` (a few metres of coax or a pad, filter at least 3.0 kHz).
   - If many reports have all been worse than −20 dB, `tx_check` adds a hint: if stations hear you strongly, lower
     the drive and look for RF feedback.
   - The IC-7300 reaches about −23 dB at best, so it shows `not_confirmed` even though its bandwidth measured inside
     the limit. The −26 dB level assumes the least favourable kind of distortion.

---

## 4. Selecting Audio & PTT (Headless `ohf-modemd` CLI)

*(Desktop GUI users configure all of these point-and-click in `ohf-gui`'s **Setup & Calibration** tab.)*

First list your available audio devices:
```bash
ohf-modemd --list-audio
```
Note the quoted device name (or unique substring like `"USB Audio CODEC"` or an ALSA `hw:`/`plughw:` entry for headless Linux) for your rig's input and output.

### Step A — Calibrate TX Audio Drive on a Dummy Load (Zero ALC)
Use `--calibrate-tx` to transmit a single ~2-second `G4` test burst (carrying your § 97.119 callsign) while watching your rig's ALC meter:

```bash
# Example using FLRIG (Windows / Linux / macOS — easiest if you already run flrig!):
ohf-modemd --callsign NT7S --backend sounddevice \
  --audio-in "USB Audio" --audio-out "USB Audio" \
  --ptt flrig --tx-gain 0.50 --calibrate-tx
```
Keep the **OS playback volume for the radio's USB codec near 100%** (see Section 3 item 5) and adjust the radio's **USB MOD level** (and **RF POWER**) until ALC sits at **0 to barely tickling the first bar**. Only trim `--tx-gain` (typically `0.50`–`0.80`) if your radio's USB MOD range doesn't go low enough.

### Step B — Start the Live Modem Daemon (`ohf-modemd`)

Pick whichever PTT method matches your station (the legacy Python `ohf-daemon` accepts the same flags):

- **Option 1 — FLRIG (`--ptt flrig`, recommended for Windows & Linux):**
  Start `flrig` as usual (XML-RPC port `12345`), then run:
  ```bash
  ohf-modemd --callsign NT7S --backend sounddevice \
    --audio-in "USB Audio" --audio-out "USB Audio" \
    --ptt flrig --tx-gain 0.45
  ```
- **Option 2 — Hamlib `rigctld` (`--ptt rigctld`, 250+ rigs):**
  ```bash
  ohf-modemd --callsign NT7S --backend sounddevice \
    --audio-in "USB Audio" --audio-out "USB Audio" \
    --ptt rigctld --rigctld-host 127.0.0.1 --rigctld-port 4532 --tx-gain 0.45
  ```
- **Option 3 — Direct Icom CI-V (`--ptt civ`, IC-7300=`0x94`, IC-705=`0xA4`, IC-7610=`0x98`):**
  Set the radio's **USB SEND** and **USB Keying** to **OFF** (IC-705: `MENU → SET → Connectors → USB SEND/Keying`). If USB SEND is set to DTR or RTS, opening the CI-V port keys the transmitter.
  ```bash
  # Windows: --civ-port COM3  |  Linux: --civ-port /dev/ttyUSB0
  ohf-modemd --callsign NT7S --backend sounddevice \
    --audio-in "USB Audio" --audio-out "USB Audio" \
    --ptt civ --civ-port COM3 --civ-baud 19200 --civ-addr 0x94 --tx-gain 0.45
  ```
- **Option 4 — Direct Kenwood / Flex / Elecraft CAT (`--ptt kenwood`):**
  ```bash
  ohf-modemd --callsign NT7S --backend sounddevice \
    --audio-in "USB Audio" --audio-out "USB Audio" \
    --ptt kenwood --kenwood-port COM5 --kenwood-baud 38400 --tx-gain 0.45
  ```
- **Option 5 — Serial `RTS` or `DTR` pin (`--ptt rts` / `--ptt dtr`, Digirig / SCU-17 / Yaesu / Kenwood):**
  ```bash
  # Windows: --serial-port COM4  |  Linux: --serial-port /dev/ttyUSB0
  ohf-modemd --callsign NT7S --backend sounddevice \
    --audio-in "USB Audio" --audio-out "USB Audio" \
    --ptt rts --serial-port COM4 --tx-gain 0.45
  ```
- **Option 6 — SignaLink USB / DATA-VOX / External App (`--ptt vox`):**
  ```bash
  ohf-modemd --callsign NT7S --backend sounddevice \
    --audio-in "USB Audio" --audio-out "USB Audio" \
    --ptt vox --tx-gain 0.45
  ```
- **Headless Linux / Raspberry Pi `systemd` Service:**
  The `.deb` and Arch packages install `/usr/lib/systemd/system/ohf-modemd.service`. Edit `/etc/open-hf-2800/modemd.env` to set `CALLSIGN`, hardware ALSA `hw:`/`plughw:` audio device names (not desktop `pipewire`/`default`), and `PTT`, then run:
  ```bash
  sudo systemctl enable --now ohf-modemd
  journalctl -u ohf-modemd -f
  ```

---

## 5. Operating `open-hf-2800` (Multi-Client Architecture, Native `ohf-tui`, Pat P2P & Headless Workflows)

`ohf-modemd` is a **multi-client local TCP server** (`:7350` JSON-lines L2 API, `:7351` `OHFT` telemetry, `:8300/:8301` Winlink TNC shim, optional `:8100` KISS). You can connect `ohf-gui` (local or remote over LAN/Tailscale), the bundled native terminal UI **`ohf-tui`** (over SSH or locally), Pat/Winlink, and legacy Python CLI scripts (`ohf-chat`, `ohf-file`, `ohf-qso`) **all at the same time**. Because Layer 2 multiplexes independent streams over one RF link, interactive chat (`Stream #1`, `URGENT`) automatically preempts background file transfers (`Stream #2`).

### A0. Native Terminal UI (`ohf-tui` — Recommended for SSH, Raspberry Pi & Headless Rigs)
Every native package installs **`ohf-tui`** alongside `ohf-modemd` and `ohf-gui` — zero Python or GUI display required:
```bash
# Attach over SSH to a running ohf-modemd (leaves daemon running when you quit!)
ohf-tui
ohf-tui --host 100.64.0.12            # Remote LAN / Tailscale daemon

# Or run standalone, spawning & supervising ohf-modemd from your saved profile:
ohf-tui --local
```
Use `1`–`6` to switch tabs (`1` Chat & Files, `2` Rapid QSO, `3` Roundtable, `4` Queue & Logs, `5` Setup, `6` Help), `F2` to toggle the live RF spectrum/meter deck, `F10`/`Ctrl+A` for instant Abort, `F8`/`Ctrl+T` for TX Hold, `F9` for CW ID, and slash commands (`/connect`, `/cq`, `/qsy`, `/qsy-peer`, `/profile`, `/join`, `/say`, `/relay`, `/bulletin`, `/file`, `/log`, `/diag`, `/update`). See **[docs/16-gui-operator-guide.md](16-gui-operator-guide.md#5a-native-terminal-ui-ohf-tui-for-ssh-headless--modest-pcs)** for the full `ohf-tui` reference.

### A. Always-On Auto-Receive Inbox (Zero Receiver Coordination Required!)
By default, `ohf-modemd` runs an **always-on file inbox** (`--rx-dir ./ohf_inbox`, pass `--rx-dir ""` to disable):
- **The receiving station does NOT need to know a file is coming or arm a receiver beforehand.**
- The instant a peer sends a file on Stream `#2`, `ohf-modemd` parses the filename & size from the first chunk, pushes live progress to `ohf-gui` and API clients, verifies **SHA-256**, and saves the completed file straight into the inbox folder.
- If propagation drops mid-transfer, partial bytes stay safely in `.ohf_incoming.part` and `ohf-modemd` automatically sends `STREAM_RESUME` on reconnect to pick up at the exact byte offset!

### B. Interactive Keyboard-to-Keyboard Chat + `/sendfile` (`ohf-chat`, optional CLI)
*(In `ohf-gui`, use the **Chat & Files** tab. The legacy Python `ohf-chat` CLI also works over `:7350`:)*
```bash
ohf-chat --port 7350
```
Commands inside `ohf-chat`:
- `/cq CQ CQ DE NT7S CN85 OPEN-HF-2800` — sends a single-shot FEC-only CQ datagram (zero ARQ turnaround)
- `/connect W7AW` — establishes a 1-RTT L2 link with automatic closed-loop ACM & Type-II IR-HARQ
- Type any line + Enter — sends on **URGENT Stream `#1`** (immediately preempts any background file transfer!)
- `/sendfile path/to/weather.txt` — queues a file on background Stream `#2` right from the chat prompt while you keep chatting; displays live `[FILE TX]` progress as chunks ACK, and the far station sees `[FILE RX]` progress + `Saved ./ohf_inbox/weather.txt (SHA-256 PASS)` right in their chat window!
- `/status` — shows live gear (`G0`–`G7`), estimated bps, measured SNR/EVM, HARQ repair count, and § 97.119 ID timer
- `/id` — sends an explicit § 97.119 station ID frame on demand
- `/disconnect` — graceful close + automatic § 97.119 end-of-transmission ID

### C. Standalone Resumable File Transfer (`ohf-file`, optional CLI)
```bash
# Sending station (prints live bytes, %, Gear, SNR, HARQ count & effective kbps on every ACKed chunk):
ohf-file send --port 7350 --peer W7AW --file weather_brief.txt

# Optional dedicated receiver terminal (e.g., to save into a custom directory or watch multiple files):
ohf-file recv --port 7350 --out-dir ./received_files --watch
```

### D. Pat / Winlink Peer-to-Peer (P2P) Email via the VARA-Compatible TNC Shim (Ports `8300` / `8301`)

`ohf-modemd` automatically exposes a **VARA-HF-compatible dual-port TCP TNC shim** (`127.0.0.1:8300` control / `127.0.0.1:8301` raw B2F data, riding on `StreamID.WINLINK = 5`). It supports `MYCALL`, `VERSION`, `PUBLIC`, `COMPRESSION`, `CHAT`, `WINLINK`/`P2P SESSION`, `LISTEN ON|OFF|CQ`, `BW500` (uses the 500 Hz `G0`–`N3` 80–720 bps ladder), `BW2300`/`BW2750`, `CONNECT`, `DISCONNECT`, `ABORT`, `PING`/`PONG`, `PENDING`/`CANCELPENDING`, `IAMALIVE`, `SN`, `BITRATE`, `ID`, `STATUS`, accurate in-flight `BUFFER` accounting, caller-first `CONNECTED`, `PTT ON|OFF`, and `BUSY ON|OFF`.

> **Scope note (P2P vs. Official Winlink CMS Gateways):**
> - **1-to-1 Peer-to-Peer (P2P) Winlink email** works directly between any two stations running **Pat** (or Winlink Express P2P) pointed at `ohf-modemd`'s `8300`/`8301` ports — full B2F email, attachments, and EmComm/ICS forms with zero changes to Pat.
> - **Private / Club BBS Gateways (`linbpq`):** Talk over the exact same `8300`/`8301` TNC interface (use `BW500` / `--narrow-only` for unattended § 97.221(c)(2) ACDS compliance).
> - **Public Winlink CMS (`winlink.org`):** Listing `open-hf-2800` as an official named mode on the global Winlink CMS network is governed by ARSFI / the Winlink Development Team and is not part of this shim today.

#### Step-by-Step: Setting Up **Pat** for 1-to-1 P2P HF Email

1. **Install Pat** (free, open-source, Linux/macOS/Windows): <https://getpat.io/>
2. **Start `ohf-gui`** (with the TNC Shim enabled in the **Winlink / Pat** tab) — or run headless **`ohf-modemd`** on both stations (default TNC ports `8300`/`8301` are enabled automatically):
   ```bash
   ohf-modemd --callsign NT7S --backend sounddevice \
     --audio-in "USB Audio" --audio-out "USB Audio" --ptt flrig --tx-gain 0.45
   ```
3. **Configure Pat (`pat configure`)** — set your callsign/locator and point the `varahf` section at `ohf-modemd`:
   ```json
   {
     "mycall": "NT7S",
     "locator": "CN85kc",
     "listen": ["varahf"],
     "varahf": {
       "addr": "127.0.0.1:8300",
       "bandwidth": 2750,
       "ptt_ctrl": false
     }
   }
   ```
   - Use `"bandwidth": 2750` for Wide mode (`G0`–`G7`, up to 10.5 kbps) or `"bandwidth": 500` for 500 Hz narrowband (`G0` + `N1`–`N3`, 80–720 bps — ideal for 30m or crowded bands).
   - Keep `"ptt_ctrl": false` so `ohf-modemd` owns radio PTT cleanly (avoiding double-PTT conflicts).
4. **Station B (Receiving / Listening Station):**
   Start Pat's web UI & P2P listener:
   ```bash
   pat http
   ```
   Open `http://127.0.0.1:8080` in a browser — Pat automatically sends `MYCALL`, `BW2750`/`BW500`, and `LISTEN ON` to `ohf-modemd` and waits for incoming P2P mail.
5. **Station A (Sending Station):**
   Compose a **Peer-to-Peer** message in Pat's Web UI (Action → Compose → check **P2P Only** → To: `W7AW`), then connect either from the Web UI (**Action → Connect → Transport: `VARA HF` → Target: `W7AW` → check `P2P`**) or from the CLI:
   ```bash
   pat connect "varahf:///W7AW?p2p=true"
   ```
   Pat negotiates B2F over `ohf-modemd`, transfers all queued P2P messages/attachments in both directions, waits for `BUFFER 0` (final chunk ACKed over HF), and sends `DISCONNECT` (which triggers `ohf-modemd`'s automatic § 97.119 EOT ID).
6. **Optional Local Dry-Run (No RF Needed):**
   You can test two Pat instances on one machine before going on air by running two UDP-loopback daemons (`--tnc-ctrl-port 8300 --tnc-data-port 8301` and `--tnc-ctrl-port 8302 --tnc-data-port 8303`) with two Pat config directories (`pat --config pat_a.json ...` and `pat --config pat_b.json ...`).

### E. Rapid POTA / SOTA / Contest QSOs & Multi-Slot 500 Hz Sharing
In `ohf-gui`, use the **Rapid QSO (4-Slot)** tab (see [docs/16-gui-operator-guide.md](16-gui-operator-guide.md)). For headless CLI use with the optional `ohf-qso` client, start `ohf-modemd` with **`--monitor`** and **`--narrow-slots default`** to decode 4 simultaneous 500 Hz callers at `600 / 1150 / 1700 / 2250 Hz` inside your 2.8 kHz SSB passband:

```bash
# Terminal 1 — Native daemon with 4-slot 500 Hz RX + promiscuous monitor + micro-beacon grid
ohf-modemd --callsign NT7S --backend sounddevice \
  --audio-in "USB Audio" --audio-out "USB Audio" --ptt flrig \
  --monitor --narrow-slots default --grid CN85kc --pwr-dbm 37

# Terminal 2 — Optional CLI POTA / SOTA / Contest client (Stream 0 UTF-8/emoji or Stream 10 structured CBOR)
ohf-qso --port 7350 --profile pota --my-ref US-1234 --my-exch "599 OR" --my-grid CN85kc --gear N1
```

Inside `ohf-qso` (prompt shows your live gear & TX slot, e.g. `qso [N1 @1700Hz]> `, auto-selecting an active slot when `--narrow-slots` is enabled on `ohf-modemd`):
- **`c`** — transmit CQ (`CQ POTA US-1234`) immediately on your current slot (LBT-safe, zero time slots)
- **`w <CALL> [exch]`** — answer a heard CQ (automatically replies on the exact 500 Hz slot and stream mode you just heard `<CALL>` transmit on!)
- **`1`–`9`** — pick caller #N from the live **"Calling You"** queue and send your canned report on their 500 Hz slot
- **`t [73 🌲]`** — send `TU` and auto-log the QSO to **ADIF 3.1.4** (`MY_SIG=POTA`, `MY_SIG_INFO=US-1234`, `SUBMODE=OHF500`/`OHF2800`, CAT dial frequency & band)
- **`n`** — single-burst **`TU <prev> / NOW <next>`** pipelining (logs previous QSO and answers the next caller in one burst)
- **`r`** — repeat your last transmission with **Connectionless Chase HARQ (`rv=3`)** for an automatic **+3 dB** soft-combine boost
- **`x`** — instant `DGRAM_CANCEL` abort if the Run station picks someone else
- **`b`** — transmit a 3.14 s L1 Header-Only Micro-Beacon (`CN85kc`, dBm, role caps) on your current slot
- **`s 1`–`s 4` (or `s <HZ>`)** — switch TX audio slot by slot number (`1=600`, `2=1150`, `3=1700`, `4=2250 Hz` under `--narrow-slots default`) or explicit frequency (`450–2550 Hz`)
- **`g <GEAR>` / `m`** — switch gears (`N1`–`N3` / `G2`–`G4`, showing exact 1-codeword UTF-8 byte budget) or toggle **Stream 0 (raw UTF-8/emoji)** vs. **Stream 10 (structured CBOR QSO)**; **`>text`** sends custom UTF-8/emoji text.
- **`o`** — override the busy detector, for when local noise keeps the channel reading busy. **Listen first.** It turns off when you quit `ohf-qso`; start `ohf-modemd` with `--ignore-busy` to keep it on. It is refused with `--unattended`, and scheduled beacons still wait for a clear channel.

### F. Propagation Micro-Beacons, Unattended ACDS (`--unattended`) & HF APRS iGates
- **Propagation Beacons (`--beacon-interval`):** Set `--grid CN85kc --pwr-dbm 37 --beacon-interval 300 --beacon-caps QRP,POTA,SPOTTER` on `ohf-modemd` to transmit LBT-gated 3.14 s 500 Hz micro-beacons (with ±10% jitter). Every received burst emits a UTC `SPOT_RX` event over the L2 API containing RF frequency (from CAT or `--freq-hz`), SNR, EVM, UW multipath delay spread (ms), and Doppler coherence.
  - **FCC Part 97 Enforcement (`--unattended`):** Under **47 CFR § 97.203(d)**, *unattended* automatically controlled HF beacons are restricted to **28.200–28.300 MHz**. Always pass **`--unattended`** whenever running an unattended gateway, RMS, iGate, or beacon: it requires a live CAT dial frequency (refusing all TX if CAT frequency is unknown or stale), restricts periodic beacons to `28.200–28.300 MHz`, enforces **§ 97.221(b)** vs. 500 Hz interrogation-only **§ 97.221(c)(2)** subbands, gates TX on a mode-independent channel-busy detector (§ 97.101(d)), and blocks phone (`StreamID.VOICE`) transmissions. Passing **`--narrow-only`** also sets a hard 500 Hz ceiling that Winlink TNC (`BW2300`/`BW2750`) and L2 API clients cannot override.
- **HF APRS / Telemetry iGate Mode:** Start `ohf-modemd` with `--unattended --narrow-only --narrow-slots default --monitor --auto-ack-anycast --beacon-caps IGATE,SPOTTER` (using a live CAT PTT driver such as `--ptt flrig`, `rigctld`, or `civ`). Field stations can send verbatim APRS payloads on **`StreamID.APRS (11)`** to anycast `dst="IGATE"` with `ack_req=True` and receive a stateless 32-byte 1-codeword `SACK` confirmation in 2 overs—100% within the 500 Hz **§ 97.221(c)(2)** ACDS bandwidth limit. Under `--narrow-slots default`, `ohf-modemd` also keeps a 500 Hz narrow detector active at `1500 Hz` (for default narrow connections and wide-mode `G0` fade fallback) and binds any slot-originated narrow `CONNECT` (e.g., on `600 / 1150 / 1700 / 2250 Hz`) to that exact slot for the duration of the session.

- **v0.5.2 Headless `ohf-modemd` CLI Flags (Rust Core):**
  - `--profile <id>` (default `us-fcc`; e.g., `uk-rsgb`, `iaru-r1`, `iaru-r2`, `iaru-r3`, `unrestricted`) and `--enforce-bandplan` (hard-block voluntary bandplan advisories instead of warning).
  - `--talkgroup <#GROUP>` (repeatable, up to 8 auto-joined `#TALKGROUP` channels) and `--relay` (enable attended-only 1-hop skip-zone relay; **refused with exit 2** if combined with `--unattended`).
  - `--auto-bands <40m,20m,...>` (antenna/ATU whitelist for unattended or prompt-free cross-band coordinated CAT QSY) and `--no-qsy-auto-same-band` (require explicit approval even for same-band ≤ 25 kHz QSY proposals).

### G. Optional PSKReporter Spotting (Headless & systemd Monitors)
- **Opt-In & Receiver-Only:** Pass `--pskreporter` along with `--callsign` and a valid 4-, 6-, 8- or 10-character (sent as 6) `--grid` (plus live CAT or `--freq-hz`) to report fully decoded stations to PSKReporter over UDP (PSKReporter lists the station as an active monitor once at least one spot is reported; startup/flush/error events are written to both stderr and the JSONL session log). Reporting is off by default and never transmits on RF.
- **Headless CLI Flags:**
  - `--pskreporter` (or `--no-pskreporter`) — enable/disable spotting.
  - `--pskreporter-host <HOST>` / `--pskreporter-port <PORT>` — collector address (defaults to `report.pskreporter.info:4739`).
  - `--pskreporter-mode <MODE>` — optional mode override (by default, spots report their own mode: `OHF2800` wide or `OHF500` narrow).
  - `--pskreporter-antenna <TEXT>` / `--pskreporter-rig <TEXT>` — optional station antenna and rig descriptions.
- **systemd & `ohf-tui`:** On Linux systemd monitors, add the flags to `EXTRA_ARGS` in `/etc/open-hf-2800/modemd.env` (see `packaging/linux/modemd.env.example`; status lines appear in `journalctl -u ohf-modemd -f`). In `ohf-tui`, the **Setup** tab exposes the same **PSKReporter Spotting** toggle and **Antenna** / **Rig** rows.
- For full details on SNR normalization, deduplication, `BACKEND=udp` behavior, and log verification, see the **PSKReporter Spotting (Opt-In)** section in `docs/16-gui-operator-guide.md`.

### H. Optional Deep-SNR iGate Fan-Out (APRS-IS, SondeHub Amateur, PSKReporter OHFD)
- **Opt-in and receive-only.** Each sink is off by default and never transmits on RF:
  - `--aprs-igate` (or `--no-aprs-igate`) uploads decoded `OHFD` schemas 0–6 and `StreamID.APRS` datagrams to APRS-IS (`--aprs-host` / `--aprs-port`, default `rotate.aprs2.net:14580`). Sources APRS-IS rejects (portable `/P` calls, more than 9 characters) and Mic-E frames are skipped.
  - `--sondehub` (or `--no-sondehub`) uploads `OHFD` schema 1 balloon telemetry to SondeHub Amateur through the system `curl`.
  - `--pskreporter-ohfd` (or `--no-pskreporter-ohfd`) also spots `OHFD30/60/120` decodes to PSKReporter; it requires `--pskreporter`.
- **APRS-IS passcode.** Set `OHF_APRS_PASSCODE` in the environment of `ohf-modemd` itself; `--aprs-passcode` also works but is visible in `ps`. For systemd, add `OHF_APRS_PASSCODE=<code>` to `/etc/open-hf-2800/modemd.env` (keep it `chmod 600`). When the GUI or TUI starts the daemon, set the variable in the environment that launches the GUI/TUI. The passcode is never written to `config.toml` or the logs.
- **Status.** The daemon reports whether it has a passcode and why a requested sink is paused in `LINK_STATUS`; `ohf-gui` shows it under **Setup → iGate / Fan-Out** and `ohf-tui` with `/igate status`.

---

## 6. Recommended Operating Frequencies & Regional Bandplan Profiles

> **International operators (UK / EU / IARU Region 1, 2, 3):** Select your country/regional profile in **Setup → Bandplan Profile** (`ohf-gui`), `/profile <id>` (`ohf-tui`), or `--profile <id>` (`ohf-modemd`). The `ohf-gui` band dropdown tags presets with **`[Wide 2.8k]` / `[Wide 2.7k]`** (cyan) vs **`[Narrow+OHFD]`** (amber) and automatically switches between Wide and 500 Hz Narrow+OHFD when selected (unless locked permanently via Setup / `--narrow-only`). You can also import/customize `.toml` profiles or refresh verified country profiles from GitHub ([`profiles/README.md`](../profiles/README.md)).

All frequencies below are **suppressed-carrier `USB-DATA` dial frequencies** (profile revision `2026-12-19`).

- **Wide (`2.8 kHz` US / `2.7 kHz` R1/R2/R3/UK):** audio center **1,500 Hz** → ideal RF footprint `f_dial + 0.2 kHz` to `f_dial + 2.8 kHz` (2,585–2,603 Hz 26 dB bandwidth; confirm your own rig with `tx_check` in section 3, item 7).
- **Narrow+OHFD (`500 Hz` slots + `OHFD`):** four 500 Hz slots (`S1`–`S4` at `600 / 1150 / 1700 / 2250 Hz`) plus `OHFD30/60/120` telemetry at `2500–2700 Hz` → RF footprint **`f_dial + 0.35 kHz` to `f_dial + 2.70 kHz`**.

Global **Narrow+OHFD** calling presets are kept clear of every Wide default so wide traffic never wipes out the `2500–2700 Hz` `OHFD` sub-band. Always listen for ~30 seconds before transmitting and QSY ±3 kHz if the slot is occupied.

| Band | Global Narrow+OHFD | `us-fcc` Wide | `iaru-r2` Wide | `iaru-r1` / `iaru-r3` / `uk-rsgb` Wide | Neighbor Notes & US License Scope |
| :---: | :---: | :---: | :---: | :---: | :--- |
| **160m** | **`1.8500`** | **`1.8450`** | `1.8450` | `1.8450` | Above `1.840–1.843` FT8; nighttime NVIS/top-band. US: General/Extra. |
| **80m** | **`3.5850`** | **`3.5810`** | `3.5810` | **`3.6350`** | Narrow clear of `3.581` wide & `3.590` R1 ACDS. US wide above JS8 (`3.578`) & below § 97.221 ACDS (`3.585–3.600`); R1/R3/UK wide above `3.600–3.620` ACDS & `3.630` DV. US: General/Extra. |
| **60m** | **`5.3540`** *(non-US)* | **Ch 1–5** *(below)* | `5.3570` *(WRC-15)* | `5.3570` *(R1/R3)*<br>`5.3670` & `5.4035` *(UK)* | US § 97.303(h) 5 discrete USB-D channels: **`5.3305 / 5.3465 / 5.3570 / 5.3715 / 5.4035`** (Ch 2 `5.3465` & Ch 4 `5.3715` are quiet shared Narrow/OHFD; General/Extra, 100 W ERP max, secondary). Non-US Narrow `5.3540` sits below `5.357` wide/FT8. |
| **40m** | **`7.0440`** | **`7.0880`** | `7.0880` | **`7.0580`** | **Primary regional / NVIS test band.** Narrow clear of `7.0475` FT4 & both Wide defaults. US wide clear of FT8/JS8 (`7.074`/`7.078`) & ACDS (`7.100`); R1/R3/UK wide clears `7.058` LSB activity. US: General/Extra. |
| **30m** | **`10.1450`** | *(Narrow-only)* | *(Narrow-only)* | *(Narrow-only)* | 500 Hz etiquette globally; clear of JS8 (`10.130`), FT8 (`10.136`), WSPR/FT4 (`10.140`), PSK31 (`10.142`), and VARA (`10.144`). US: General/Extra (200 W max). |
| **20m** | **`14.0850`** | **`14.1450`** | `14.1450` | `14.1450` | **Unified global 20m wide calling channel** (fits US `≤14.150`, UK/IARU `14.125–14.350`; clear of `14.100` IBP & `14.101–14.112` ACDS; QSY off-channel for long sessions). Narrow sits below `14.089` ACDS. US: General/Extra. |
| **17m** | **`18.1062`** | **`18.0950`** | `18.0950` | **`18.1220`** | Global DX Narrow clears WSPR & `18.109` IBP guard. US/R2 wide below `18.100` FT8 & `18.105–18.110` ACDS (§ 97.305(c) prohibits data above `18.1105` in US). R1/R3/UK wide above `18.111–18.120` ACDS. US: General/Extra. |
| **15m** | **`21.0850`** | **`21.1650`** | `21.1650` | `21.1650` | **Unified global 15m wide calling channel** (US `≤21.200` data + IARU `21.151–21.450` all-modes; clear of `21.110–21.120` ACDS, `21.150` IBP, `21.180` DV CoA). Narrow sits below `21.090` ACDS. US: General/Extra. |
| **12m** | **`24.9260`** | **`24.9080`** | **`24.9420`** | **`24.9420`** | Narrow above WSPR/JS8 & below `24.929` IBP. US wide below `24.915` FT8 & `24.925–24.930` ACDS. R1/R2/R3/UK wide above `24.931–24.940` ACDS. US: General/Extra. |
| **10m** | **`28.1050`** | **`28.1100`** | `28.1100` | **`28.3220`** | Narrow clear of `28.110` wide & `28.120` PSK31/ACDS. US/R2 wide between RTTY & ACDS (`28.120–28.189`). R1/R3/UK wide above `28.300–28.320` ACDS. US: **Tech** (200 W PEP) / General / Extra. |
| **6m** | **`50.3350`** | **`50.3300`** | `50.3300` | `50.3300` | Clear of `50.313` FT8, `50.318` FT4/JS8, & `50.323` FT8 DX. US `50.0–50.1` is CW-only (§ 97.305(c)); **Tech** / General / Extra. |
| **4m** | **`70.2750`** *(UK)* | — | — | `70.2700` *(uk-rsgb)* | UK 4m MGM CoA (clear of `70.154` FT8); `uk-rsgb` profile only. |

*Note:* The **`unrestricted`** profile (`wide_max_bw_hz = 2800`) includes all global Narrow+OHFD presets above plus `1.8450`, both `3.5810` & `3.6350` (80m), `5.3570` (60m), both `7.0580` & `7.0880` (40m), `14.1450`, `18.0950`, `21.1650`, `24.9080`, `28.1100`, and `50.3300` MHz.

---

## 7. Quick Troubleshooting

| Symptom | Likely Cause | Fix |
| :--- | :--- | :--- |
| **Header decodes (`NT7S`) but `G6`/`G7` drops back to `G4`** | TX drive hitting ALC or PA compression, or narrow RX filter | Lower `--tx-gain` until ALC = 0–1 bar; verify RX/TX filter is `2.8–3.0 kHz` and NB/NR/COMP are OFF. |
| **No RX decode on loud signal** | Wrong sideband (`LSB`), wrong audio input device, or AGC-Fast | Confirm **`USB-DATA`** (even on 40m/80m!), verify audio input name with `--list-audio`, switch to `AGC-SLOW`. |
| **PTT keys but no RF power out** | Rig TX audio source set to Mic instead of USB/DATA | In rig menu, set `DATA MOD` / `USB-D` input source to **USB** (not MIC or ACC). |
| **EVM stalls near −20 dB on a clean local bench** | 120 Hz / 100 Hz linear PSU ripple or audio ground loop | `open-hf-2800` auto-cancels moderate mains hum (`HumCancel=60.0 Hz` in status); for heavy hum, check 13.8 V supply ripple or add USB audio isolation. |
| **Windows `Access Denied` on `COMx`** | Another app (WSJT-X, logger) holds the serial port | Use `--ptt flrig` or `--ptt rigctld` so multiple apps can share CAT/PTT cleanly. |
| **Windows: Waterfall runs hot or RX level jumps back up after transmitting** | Windows Audio Enhancements / mic AGC on `USB Audio CODEC` re-normalizes capture gain when TX playback opens, or Recording level is at 100% (~+30 dB boost on PCM2901 rigs like the IC-7300) | Press `Win+R` → `mmsys.cpl` → **Recording** → `USB Audio CODEC` → turn **Audio Enhancements OFF**, switch **Levels** to Decibels and set near `0.0 dB` (~40–55%), set **Communications** to **Do nothing**, and fine-tune RX level at the radio's USB AF Output Level. |
| **Linux: Rig audio input missing in sound panel / `--list-audio`** | PipeWire / WirePlumber defaulted the Icom USB Audio CODEC to Output-Only | Run `pactl list cards` to find the card name, then switch to duplex: `pactl set-card-profile <CARD> output:analog-stereo+input:analog-stereo`. |
| **Linux: `Permission denied` on `/dev/ttyACM0` or `/dev/ttyUSB0`** | User not in serial port group (`dialout` on Ubuntu/Debian, `uucp` on Arch) | Permanent: `sudo usermod -aG dialout $USER` (or `uucp`) and re-login / `newgrp`. Temporary for one session: `sudo chmod 666 /dev/ttyACM0`. |

---

## 8. Field-Trial Logging & Troubleshooting Diagnostics (Recommended for Beta Testers)

Every `ohf-modemd` startup automatically runs a **0.5-second live RX audio check** and prints:
- `RX Audio Check: peak=0.042 rms=0.009 (OK — live audio detected)` — good to go!
- `WARNING: RX audio appears SILENT` — check rig USB AF Output, Linux PipeWire duplex profile, or `--audio-in` device name.
- `WARNING: RX audio CLIPPING` — lower rig USB AF output or OS capture volume until `peak` sits around `0.05 – 0.40`.
- `WARNING: RX audio appears HARD-CLIPPED upstream` (`rx_audio_check` status `clipping_upstream`) — the audio was clipped flat at a digital rail *before* a later volume control turned it down, so `peak` looks low but decoding is limited by distortion (typically a virtual audio cable or rig USB codec driven past 0 dBFS, with the OS Recording level then lowered). Lower the rig's USB AF Output (or the virtual-cable input level) first, then raise the OS Recording level back towards 0 dB until `peak` sits around `0.05 – 0.40`. The check needs noise-like receiver audio: a window dominated by one or two steady tones is not judged (`rail_check: skipped_tonal` in the session log).

### Exporting Diagnostics & Grading On-Air QSOs
- **Desktop GUI (`ohf-gui`, easiest):** Session logging is enabled automatically. Click **`Report`** in the top-right corner → **`Export Diagnostics .zip`** to bundle `report.json`, recent UTC `.jsonl` session logs, daemon output, and optional `failed_bursts/*.wav` into one privacy-safe `ohf-report-*.zip`. You can also grade that bundle directly against Shannon/Genie capacity with `ohf-scorecard` (see **[docs/18-channel-benchmark-and-scorecard-guide.md](18-channel-benchmark-and-scorecard-guide.md)**).
- **Headless CLI (`ohf-modemd`):** Add **`--log-dir ./ohf_logs --save-failed-wavs`**:

```bash
ohf-modemd --callsign NT7S --backend sounddevice \
  --audio-in "USB Audio" --audio-out "USB Audio" \
  --ptt flrig --tx-gain 0.45 \
  --log-dir ./ohf_logs --save-failed-wavs
```

What gets saved inside `./ohf_logs/` (contains **no passwords or secrets**):
1. **`ohf_session_<CALL>_<YYYYMMDD_HHMMSSZ>.jsonl`** — One compact UTC-timestamped JSON line per TX/RX burst recording daemon version/core, live CAT transceiver identity (`cat_rig_model` / `cat_rig_name` from `rigctld`, FLRIG, CI-V, or Kenwood/Flex CAT), startup/shutdown summaries, startup RX audio levels, `Z`, `SNR`, `EVM`, `CFO`, `SRO`, detected mains hum, `h_profile_db`, `doppler_hz`, `delay_spread_ms`, `rx_peak`/`rx_rms`, ACM gear, HARQ RV count, per-burst `tx_check_report` / `tx_check_confirmed` EVM calibration records, audio driver xruns/drops, watchdog events, and file SHA-256 outcomes.
2. **`failed_bursts/*.wav`** *(when `--save-failed-wavs` is set, capped at 20 WAVs per session so disk usage stays tiny)* — Whenever a real preamble triggers (`Z ≥ 28`) and either the header or payload CRC fails, saves that ~1–2 s 48 kHz mono WAV snippet so we can run offline RF forensics on the exact waveform!

**Reporting an issue or sharing an on-air field trial:** Please attach your `ohf-report-*.zip` (or the `.jsonl` log + 1–2 `.wav` files from `failed_bursts/` if packets failed unexpectedly) and include:
- **Transceiver model, OS, and PTT method** (auto-populated from live CAT in `report.json` and `tx_check_*` logs when CAT is connected; mention manually if using VOX/RTS)
- **Band, dial frequency, RF power setting, and ALC reading**
- **`TX CHECK` badge / `/status` `tx_check` result** (especially your best peer-reported EVM on a strong path — `tx_check_report` and `shutdown` logs automatically tag your CAT rig model so multi-radio beta reports calibrate the EVM pass threshold across Yaesu, Kenwood, Elecraft, FlexRadio, and Icom rigs; see [docs/14](14-part97-spectrum-compliance.md))
