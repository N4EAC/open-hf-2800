# open-hf-2800 for Windows (x64)

This guide covers installing and running the standalone Windows 10/11 (64-bit) build of **`open-hf-2800`** — no Python, Rust, or Visual C++ toolchain required.

`open-hf-2800` is created by **Jason Milldrum (NT7S)** under the MIT License ([NT7S/open-hf-2800](https://github.com/NT7S/open-hf-2800)). This Windows package bundles:

- **`ohf-gui.exe`** — the native desktop operator interface (live GPU waterfall, constellation, live coaching HUD, Chat & Files, Auto-CQ timer, Template-Based ASCII QSL Studio, 4-Slot Rapid QSO, Winlink/Pat bridge, Setup Wizard, and one-click in-app updates)
- **`ohf-tui.exe`** — the native keyboard-first terminal UI (launched via **Start Menu → open-hf-2800 → open-hf-2800 Terminal UI (TUI)** or from PowerShell/Command Prompt with `ohf-tui` / `ohf-tui --local`)
- **`ohf-modemd.exe`** — the native Rust Layer 1/Layer 2 modem daemon (launched and supervised automatically by `ohf-gui.exe` or `ohf-tui.exe --local` — no Python, NumPy, or PortAudio DLL required)
- **`hamlib\rigctld.exe` & `hamlib\rigctl.exe`** — official [Hamlib](https://hamlib.github.io/) 4.7.2 CAT/PTT utilities so you can key 250+ transceivers without a separate Hamlib install (see [Licenses & Credits](#9-licenses--credits) below)

### PC Requirements (`v0.5.x` Native Rust Core)

- **OS:** Windows 10 or Windows 11 (64-bit x64).
- **CPU & RAM:** Any modern 64-bit dual-core or quad-core PC with 2+ GB RAM (older 2015–2017 shack laptops and VMs run comfortably with the native Rust `ohf-modemd` engine and default **30 Hz** waterfall). Keep Windows on **Balanced** or **Best performance** (avoid **Battery Saver / Best power efficiency**), and lower Waterfall FPS to **30 Hz** / **15 Hz** if needed.
- **GPU:** DirectX 12 or hardware OpenGL GPU recommended (excludes legacy Vulkan drivers that crash on older Intel integrated graphics, and falls back to Windows WARP software rendering automatically if no hardware GPU is available; use 30 Hz or 15 Hz waterfall on software rendering).

---

## 1. Download & Install

Download the latest release from the **[Releases page](https://github.com/NT7S/open-hf-2800/releases)**. Two Windows x64 packages are provided:

| Package | File Name | Best For |
| :--- | :--- | :--- |
| **Per-User Installer** *(Recommended)* | `open-hf-2800-<version>-windows-x64-setup.exe` | Most operators. Installs into `%LOCALAPPDATA%\Programs\open-hf-2800` with **no Administrator rights required**, adds Start Menu shortcuts, and registers a standard Windows uninstaller. |
| **Portable ZIP** | `open-hf-2800-<version>-windows-x64-portable.zip` | Field laptops, USB sticks, or operators who prefer no installer. Extract anywhere and run `ohf-gui.exe`. |

*(Developers embedding the modem core in third-party C/C++ apps can also download `open-hf-2800-<version>-sdk-windows-x64.zip` — see [docs/20-c-abi-embedding.md](docs/20-c-abi-embedding.md).)*

### Windows SmartScreen Warning (Unsigned Open-Source Build)

These open-source releases are **not Authenticode code-signed**, so Windows Defender SmartScreen will usually display **"Windows protected your PC"** the first time you run the installer or `ohf-gui.exe`:

1. Click **More info** in the SmartScreen dialog.
2. Verify the filename matches the release you downloaded (and optionally verify its SHA-256 hash against `SHA256SUMS-windows-x64.txt` in PowerShell: `Get-FileHash .\open-hf-2800-*.exe -Algorithm SHA256`).
3. Click **Run anyway**.

### One-Click In-App Updates

When a new stable release is published on GitHub, `ohf-gui` displays a non-intrusive update banner in the Top HUD (and `ohf-tui` exposes `/update` to check and `/update-install` to install). Clicking **Update Now** downloads the matching Windows package, verifies its SHA-256 checksum against the release's `SHA256SUMS.txt` (rejecting mismatched hashes or non-release URLs), cleanly stops `ohf-modemd.exe` so your rig unkeys safely, and launches the silent per-user installer upgrade (or swaps the portable ZIP binaries) automatically while keeping your config, inbox, logs, and ADIF intact.

---

## 2. Prepare Your Transceiver

Before launching the modem, configure your transceiver for clean linear SSB data audio:

1. **Mode:** `USB-DATA` (`DATA-U` / `DIGU`) on **all HF bands** (including 80 m and 40 m).
2. **Filter width:** `2.8 – 3.0 kHz` (e.g., Icom `FIL1` 3.0 kHz, TX bandwidth `100–2900 Hz` or `200–2800 Hz`). Narrower `2.4 kHz` filters work up to `G4`/`G5`, while `G6`/`G7` use the full 2.8 kHz passband.
3. **Turn OFF all rig DSP/processing:** Noise Blanker (**NB**), Noise Reduction (**NR / DNR**), Speech Processor / Compressor (**COMP**), Auto-Notch (**ANF**), and set **TX EQ** flat.
4. **RX AGC:** `AGC-SLOW` (or `AGC-MID`). Avoid `AGC-FAST`.
5. **Rig Time-Out Timer (TOT):** Enable your transceiver's built-in TOT (e.g., 3 minutes) as an independent hardware backstop in addition to the modem's built-in 25-second software PTT watchdog.

---

## 3. First-Run Setup in `ohf-gui`

Launch **open-hf-2800** from the Start Menu (or double-click `ohf-gui.exe` in the portable folder). On first launch, the **Setup** tab opens automatically.

### Step 1 — Station Identity & Daemon Mode
- Enter your **Callsign** (with optional `-SSID`) and optional 4- or 6-character **Maidenhead Grid**.
- Leave **Daemon Connection Mode** on **Managed Local (Auto-Start)** and leave **Daemon Binary Override** blank — `ohf-gui.exe` automatically finds and runs the bundled `ohf-modemd.exe` right next to it.

### Step 2 — Selecting RX & TX Audio Devices (Sound Card / USB Codec)

Click **Refresh Devices**, then pick your radio's audio input and output in the **RX Audio Input** and **TX Audio Output** drop-downs. Each entry shows the device name and Windows audio API (e.g. `DAX Audio RX 1 (FlexRadio DAX Audio) — MME`), and the setting is saved as that name, not a number, so USB re-indexing won't shift your selection. A setting saved as a number by an older build is matched to its device and saved as the name next time.

You can also type into the **or type a name** field under each drop-down: any part of the device name works (case doesn't matter; every word must match), for example `USB Audio CODEC` or `DAX Audio RX 1`. If the text matches more than one device, Setup says so; make it more specific.

- **Built-in transceiver USB codecs** *(Icom IC-7300 / IC-705 / IC-7610, Yaesu FT-710 / FT-DX10 / FT-991A, Kenwood TS-590SG, etc.)*
  - Look for entries such as `Microphone (USB Audio CODEC)` for **RX Audio Input** and `Speakers (USB Audio CODEC)` for **TX Audio Output** (or type `USB Audio CODEC`).
- **External USB sound-card interfaces** *(SignaLink USB, Digirig Mobile, Yaesu SCU-17, RigBlaster)*
  - Pick the interface's USB audio device (e.g., `USB Audio CODEC` for SignaLink, `USB PnP Sound Device` for Digirig) — not your PC's built-in speakers or webcam microphone.
- **Software-defined radio virtual audio** *(FlexRadio SmartSDR DAX, Thetis / VAC, SparkSDR)*
  - For FlexRadio SmartSDR, enable **DAX** on your slice (for example, DAX Channel 1), then pick `DAX Audio RX 1` as **RX Audio Input** and `DAX Audio TX` as **TX Audio Output**.

> **Windows Sound Settings Tip:** Open **Settings → System → Sound → All sound devices**, select your radio's input and output devices, and turn **Audio enhancements** **Off** so Windows does not apply noise suppression or AGC to HF signals.

### Step 3 — Setting Up CAT & PTT

`open-hf-2800` supports six CAT/PTT methods. Pick the one that fits your station in the **PTT Driver** dropdown:

#### Option A — Hamlib `rigctld` (Bundled — 250+ Transceivers)

`rigctld.exe` is bundled in the `hamlib\` folder inside your install directory. It provides both PTT keying and live dial-frequency readout, and allows multiple ham apps to share CAT cleanly. `rigctld` needs your radio's model number and CAT port on its command line; started with no arguments it runs Hamlib's **Dummy** test rig, so don't double-click `rigctld.exe`.

**Easiest: let `ohf-gui` start it.** Select **PTT Driver → Hamlib rigctld**, tick **Start rigctld for me**, then pick a **Radio preset** or enter your rig's Hamlib **Model**, **Rig Path** (`COM3` or `host:port`), and **Baud** (`0` = Hamlib default). The modem starts `rigctld` on `127.0.0.1` at the **Listen Port** (default `4532`), restarts it if it exits, and stops it when the modem stops. If something is already listening on that port (for example a `rigctld` you started), the modem uses it instead of starting a second copy.

**Or run it yourself** (leave **Start rigctld for me** unticked):

1. Open **Start Menu → open-hf-2800 → open-hf-2800 Command Prompt (CLI & Hamlib)** (or open PowerShell in your portable folder and prefix commands with `.\hamlib\`).
2. Find your rig's Hamlib model number:
   ```cmd
   rigctld -l | findstr /i "7300"
   ```
   *(Replace `7300` with your radio model, such as `FT-710`, `TS-590`, `Flex`, or `K3`.)*
3. Start `rigctld` for your radio and leave that window open while operating (replace `<MODEL>`, `COM3`, and `19200` with your rig's values):
   ```cmd
   rigctld -m <MODEL> -r COM3 -s 19200 -t 4532
   ```
   *(Example for an Icom IC-7300 on COM3 at 19200 baud: `rigctld -m 3073 -r COM3 -s 19200 -t 4532`.)*
4. In `ohf-gui`, choose **Hamlib rigctld** and enter the matching host (`127.0.0.1`) and port (default `4532`).

*(Already running `rigctld` via WSJT-X, JTDX, or another logger? Just point `ohf-gui` to its host and port — no need to start a second copy.)*

After the modem connects it asks `rigctld` which rig it is driving. The top bar shows **CAT disconnected** instead of a stale frequency when the dial can't be read, and warns if `rigctld` is running the Dummy rig (model 1 or 6).

#### FlexRadio SmartSDR quick start (DAX + CAT)

1. In **SmartSDR CAT**, make sure a **TCP** port exists for your slice (commonly `60000`). In **SmartSDR DAX**, enable **DAX RX 1** on the slice and **DAX TX**.
2. In `ohf-gui` **Setup → Step 2**, click **Refresh Devices**, then pick `DAX Audio RX 1` for **RX Audio Input** and `DAX Audio TX` for **TX Audio Output**. The pickers show the Windows audio API next to each name and save the name, not a number, so the choice survives USB devices coming and going.
3. In **Step 3**, select **PTT Driver → Hamlib rigctld**, tick **Start rigctld for me**, and pick the **FlexRadio SmartSDR CAT (TCP)** preset (model `2036`, rig path `127.0.0.1:60000`; change the port if your SmartSDR CAT port differs). Leave **Listen Port** at `4532`.
4. **Save & Start / Restart Modem**. The top bar should show your slice frequency within a second or two of a QSY.
5. WSJT-X or another program on the same SmartSDR CAT port can collide with `rigctld`. Close it, give it its own SmartSDR CAT port, or point it at `rigctld` on `127.0.0.1:4532` as **Hamlib NET rigctl**.

*Fallback:* the `hamlib\` folder also has `start-rigctld-flex.bat`, which runs `rigctld.exe -m 2036 -r 127.0.0.1:60000 -t 4532 -T 127.0.0.1` in a window. Use it with **Start rigctld for me** unticked and port `4532`.

*Alternative without rigctld:* SmartSDR CAT can also create a virtual **serial** CAT port (Kenwood protocol) for the slice; use it with **Option D** below.

#### Option B — FLRIG (XML-RPC)
- Start **flrig** as usual (default XML-RPC port `12345`).
- In `ohf-gui`, select **FLRIG (XML-RPC)** with host `127.0.0.1` and port `12345`. Gives both PTT and live dial frequency while sharing CAT cleanly with other digital apps.

#### Option C — Direct Icom CI-V Serial
- Select **Icom CI-V Serial**, pick the radio's COM port from **Detected...**, set baud rate (commonly `19200`), and enter the hex CI-V address (e.g., `0x94` for IC-7300, `0xA4` for IC-705, `0x98` for IC-7610).
- **Important:** Turn **USB SEND** and **USB Keying** **OFF** in your Icom's connector settings so opening the COM port never keys TX unintentionally.

#### Option D — Direct Kenwood / Flex / Elecraft CAT (with optional split RTS/DTR PTT)
- Select **Kenwood / Flex / Elecraft CAT**, pick the CAT COM port from **Detected...** and the baud rate (commonly `38400` on Flex SmartSDR CAT / Kenwood / Elecraft), and pick **CAT (`TX;`/`RX;`)** or **Serial RTS / DTR**, with an optional separate COM port for RTS/DTR PTT (no `rigctld` or FLRIG required). The modem reads the dial with `FA;` and, with **PTT Method → CAT**, keys with `TX;` / `RX;`.
- **FlexRadio SmartSDR:** in **SmartSDR CAT** add a serial (virtual COM) port for your slice and choose it here. If you prefer hardware-style PTT, create a separate SmartSDR CAT PTT port and pick **PTT Method → Serial RTS** (or DTR) with that port as the separate PTT port.
- The top bar shows **CAT disconnected** if the radio stops answering `FA;`.
- Use either this or **Option A** for a given radio and COM port, not both: only one program can open a serial port at a time.

#### Option E — Serial RTS or DTR
- For Digirig, SCU-17, or dedicated serial PTT interfaces, select **Serial RTS** or **Serial DTR** and pick the interface COM port from **Detected...**.

#### Option F — VOX / SignaLink / External App (TCP 8300 PTT)
- Select **VOX / SignaLink / External App (TCP 8300 PTT)** for audio-triggered VOX interfaces (SignaLink USB) **or** when a third-party client (Winlink Express, Pat, BPQ32, VarAC) controls CAT/PTT directly via `PTT ON`/`PTT OFF` over TCP `8300`. Because this mode has no internal CAT connection, enter or select your dial frequency in the Top HUD for spot/ADIF logging.

---

## 4. Audio Levels & Zero-ALC Calibration

Clean linear audio is essential for high-order APSK gears (`G5`–`G7`) and keeping your transmitted signal inside the 2.8 kHz passband:

1. Click **Save & Start / Restart Modem** in the Setup tab. The top status pill should turn green (`LOCAL`) and the waterfall should start scrolling.
2. **RX level & Windows Audio Enhancements (important):** `open-hf-2800` applies no software RX gain, AGC, or waterfall auto-scaling — RX level is set upstream at your radio and Windows sound settings (while **Ref** / **Span** below the waterfall adjust display contrast only):
   - Press **Win+R**, run `mmsys.cpl`, open the **Recording** tab, and double-click your radio's input (`Microphone (USB Audio CODEC)`):
     - **Advanced / Enhancements:** turn **Audio Enhancements OFF**. Leaving Windows audio enhancements / microphone AGC enabled can cause Windows to boost or re-normalize capture gain back up as soon as `open-hf-2800` transmits on the paired USB playback endpoint.
     - **Levels:** right-click the percentage slider to switch to **Decibels** and set it near **`0.0 dB`** (roughly 40–55% on radios using the PCM2901 USB CODEC such as the Icom IC-7300; 100% adds ~+30 dB of gain and makes band noise look very hot).
   - In the **Communications** tab of `mmsys.cpl`, choose **Do nothing**.
   - Fine-tune your radio's USB AF / DAX RX level (e.g., IC-7300 `SET → Connectors → ACC/USB AF Output Level`) until idle band noise reads around **`-45` to `-30 dB`** on the `RX` meter next to the constellation and strong signals stay well below `-3 dB` (no clipping). Check the bottom **Logs** drawer (`RX Audio Check`) to confirm clean startup audio.
3. **Windows TX playback volume:** Keep Windows' playback volume slider for your radio's USB audio device near **100%**. Many USB audio codecs (such as the PCM2901 in common transceivers) implement low OS volume as digital attenuation inside the chip, raising the noise floor.
4. **Calibrate TX drive into a dummy load:**
   - Start with **Digital TX Gain** at **`0.50`** in `ohf-gui`.
   - Click **Test PTT (0.5 s)** to confirm clean key-up and release.
   - Press and hold **Hold to Calibrate TX** (momentary), or click **Start Calibration TX (15s)** (hands-free toggle with automatic 15 s watchdog limit; click **STOP** or press **Esc** anytime) while watching your transceiver's power and ALC meters settle. You can choose **G4 Burst** (realistic single-carrier APSK PAPR) or **1500 Hz Tone**.
   - Adjust your **radio's USB MOD / DAX TX / RF POWER** control — or drag the **Live Digital TX Gain** slider right in Step 4 in real time (then click **Save Gain**) — so ALC stays at **zero or barely tickling the first bar**. Only trim **Digital TX Gain** in `ohf-gui` if the radio's own input gain cannot be lowered enough.

See **[docs/16-gui-operator-guide.md](docs/16-gui-operator-guide.md)** for the full GUI & TUI tour (Bandplan Profiles, Chat & Resumable Files, Coordinated CAT QSY, Auto-CQ timer, QSL Studio, 4-Slot Rapid QSO, `#TALKGROUP` Roundtable & FLAMP Bulletins, Winlink/Pat & KISS bridges, and `tx_check` EVM verification) and **[docs/17-qsl-templates-and-agent-guide.md](docs/17-qsl-templates-and-agent-guide.md)** for custom ASCII QSL card templates.

### Using `open-hf-2800` as a Standalone / Headless TNC (Pat, Winlink Express, BPQ32, VarAC, KISS)

`ohf-modemd.exe` is the independent native modem daemon bundled alongside `ohf-gui.exe`. You can run it **headless** from **Start Menu → open-hf-2800 → open-hf-2800 Command Prompt (CLI & Hamlib)** without opening the GUI, or leave the bridges running alongside `ohf-gui`:

- **VARA-HF-compatible TCP TNC (`127.0.0.1:8300` control / `:8301` data):** Enabled by default (`--tnc-ctrl-port 8300 --tnc-data-port 8301`). Supports `MYCALL`, `LISTEN ON|OFF|CQ`, `CONNECT`, `DISCONNECT`, `ABORT`, `BW500`/`BW2300`/`BW2750`, `PING`/`PONG`, `PENDING`/`CANCELPENDING`, `IAMALIVE`, `SN`, `BITRATE`, `BUFFER`, `BUSY`, and `PTT ON`/`PTT OFF`. Pass `--ptt vox` when your client app owns CAT/PTT.
- **Optional KISS-over-TCP (`127.0.0.1:8100`):** Enable in the GUI's **Winlink / Pat** tab or pass `--kiss-port 8100` for APRS / AX.25 UI / BPQ32 KISS clients (mapped 1:1 onto FEC-only `DGRAM`s with automatic § 97.119 ID and LBT; prefer `:8300/:8301` for connected bulk sessions to avoid AX.25 double-ARQ).

```cmd
ohf-modemd --callsign N0CALL --audio-in "DAX Audio RX 1" --audio-out "DAX Audio TX" --ptt vox --tnc-ctrl-port 8300 --tnc-data-port 8301 --kiss-port 8100
```

---

## 5. On-Air Licensing & Regulatory Note

As the control operator, you are responsible for ensuring your transmissions comply with the amateur radio regulations of your licensing administration — including permitted frequency subbands, station identification, power limits, and bandwidth / data-emission rules (for example, in the United States, FCC Part 97 rules such as 47 CFR § 97.307(f)(3) for 2.8 kHz data bandwidth, § 97.221 for 500 Hz automatic control subbands, and § 97.119 for station identification).

This guide is operational documentation, not legal advice. Always listen before transmitting, verify clean transmitter linearity into a dummy load before going on the air, and review [docs/01-regulatory-envelope.md](docs/01-regulatory-envelope.md) and [docs/14-part97-spectrum-compliance.md](docs/14-part97-spectrum-compliance.md) for the modem's measured RF characteristics.

---

## 6. Where Config, Data, Logs, and ADIF Live

`open-hf-2800` stores user files in standard per-user Windows AppData folders (separate from the program directory, so upgrades preserve your settings and logs):

| What | Default Windows Path |
| :--- | :--- |
| **Configuration (`client.toml`)** | `%APPDATA%\open-hf-2800\open-hf-2800\config\` |
| **Received files (Inbox)** | `%LOCALAPPDATA%\open-hf-2800\open-hf-2800\data\inbox\` |
| **Received FLAMP bulletins** | `%LOCALAPPDATA%\open-hf-2800\open-hf-2800\data\inbox\bulletins\` |
| **Custom / synced bandplan profiles** | `%LOCALAPPDATA%\open-hf-2800\open-hf-2800\data\profiles\` |
| **Session JSONL logs & failed WAVs** | `%LOCALAPPDATA%\open-hf-2800\open-hf-2800\data\logs\` |
| **ADIF QSO log** | `%LOCALAPPDATA%\open-hf-2800\open-hf-2800\data\ohf_qso_log.adi` |
| **Custom QSL templates & AI guide** | `%LOCALAPPDATA%\open-hf-2800\open-hf-2800\data\qsl_templates\` |
| **Archived sent QSL cards** | `%LOCALAPPDATA%\open-hf-2800\open-hf-2800\data\qsl_sent\` |
| **Exported diagnostics bundles** | `%LOCALAPPDATA%\open-hf-2800\open-hf-2800\data\reports\` |

*Tip:* Press **Win+R**, paste `%LOCALAPPDATA%\open-hf-2800\open-hf-2800\data` (or `%APPDATA%\open-hf-2800\open-hf-2800\config`), and press Enter to open the folder directly in File Explorer.

If you launch with a named rig profile (`ohf-gui.exe --profile rig2`), it uses `client_rig2.toml`, `inbox_rig2\`, and `logs_rig2\`.

---

## 6a. Pending TX, TX Hold, and BUSY Sensitivity

**Pending TX / Sent TX.** Chat & Files and Rapid QSO both show a *Pending TX* queue and a *Sent TX* log under the
conversation. Every outgoing datagram or beacon carries its own status, with the time of each change:

| Status | Meaning |
|---|---|
| ⏳ Queued | Accepted by the modem, waiting for its turn (channel clear). |
| ⏸ Waiting | Held by channel BUSY or by TX Hold. With an auto-expire set it shows a countdown; otherwise it reads "Waiting for clear channel (no expiry)" with the time waited so far. |
| 📡 Sending | The radio is keyed and this item is on the air. |
| ✔ Sent | Transmission finished. Nothing is shown as sent before it went out. |
| ⌛ Expired | Dropped because it stayed held longer than your Auto-expire setting. Only happens if you set one. |
| ✖ Canceled | You canceled it (row **Cancel** or **Cancel All**), stopped the modem, or changed frequency, mode or the BUSY override while it was held. |
| ⚠ Failed | The modem tried to send it and the transmit path returned an error. |

Sent chat messages carry the same flag inline, e.g. `[⏸ Waiting (channel busy)]`.

- **Auto-expire pending TX (seconds)** (Setup, default blank = never expire; `tx_expire_sec` in `client.toml`).
  By default a waiting message keeps waiting while the channel is BUSY (or TX Hold is on) and goes out once the
  channel clears, even minutes later. That suits long transmissions. If you would rather have stale messages
  dropped, type a number of seconds (for example `120`). A message held that long is dropped with the notice
  "TX canceled: channel stayed busy 120 s", and the Pending TX list shows a countdown. Blank or `0` means never
  expire; text and negative numbers are rejected. The setting applies live to a running modem (and persists on Save), and the
  session log (`tx_item`, `tx_busy_hold` and `startup` events) records the value in use (`expire_sec` is `null` for
  never). Because nothing times out by default, use **Cancel**, **Cancel All** or **TX Hold** to get rid of a message
  you no longer want sent.
- With or without an auto-expire, a held item is also canceled if the dial moves 100 Hz or more, the wide/narrow mode changes, or you turn the
  BUSY override from ON to OFF while it waits.
- **Stop Modem** clears the queue. A restart starts with an empty queue.

**TX Hold (top bar).** "TX Hold" is the operator pause for all transmissions.
- While it is ON, the top bar shows the **TX HOLD** pill, nothing keys, and queued items stay pending. Any auto-expire
  countdown keeps running.
- Switching it ON during a transmission stops the burst and drops PTT right away.
- Switching it OFF lets pending items transmit, as long as they have not expired (if you set an auto-expire) and the channel is clear.
- Every TX Hold change is written to the session log (`tx_hold`), along with per-item status changes (`tx_item`).
- When BUSY holds a transmission, the session log (`tx_busy_hold`, `busy_snapshot`) records which detector branch tripped (wideband, tonal or peak) and by how much.

**BUSY Sensitivity** (Setup).
- **Normal** (default) uses the upstream thresholds.
- **Low** raises the BUSY wideband/tonal/peak thresholds by 3 dB and requires 7 of 9 hops. In synthetic tests this
  stopped slow band-noise swells of about ±4 to ±6 dB from holding TX, and a CW tone 6 dB over the floor still read
  busy. Slow swells of about ±8 dB can still trip it.
- **Extra offset (dB)** is an advanced setting added on top of the preset.
- `busy_snapshot` and `tx_busy_hold` also carry the learned baselines (`adapt_ready`, `learned_hops`,
  `learned_slots`, `signal_evidence`), so you can see what the detector has learned.

**Adaptive thresholds.** On a lumpy noise floor (for example a Flex DAX feed) the detector learns how far the
tonal and peak statistics wander on noise alone and raises its thresholds to match, so noise doesn't hold TX forever.
It is built to err on the side of reading BUSY:
- It never learns from hops where a signal sits in one place (CW, FT8, PSK, RTTY), so tuning onto an occupied
  channel can't teach it to ignore that signal.
- It needs at least 30 s of quiet hops spread over 60 s before it adapts. Until then, and for about a minute after
  every start or QSY of 100 Hz or more (or a wide/narrow change), the fixed thresholds apply.
- A learned threshold is never more than 3 dB above the fixed one.
- A steady narrow spur or carrier in the passband that never goes away looks like a signal at first, so learning
  is held off and the fixed thresholds stay in force. After it has been there for about 4 minutes it is treated as
  part of the background and learning continues.

## 7. Uninstall

- **Installed via Setup `.exe`:** Open **Windows Settings → Apps → Installed apps**, search for **open-hf-2800**, and click **Uninstall** (or use **Start Menu → open-hf-2800 → Uninstall open-hf-2800**).
  - Uninstalling removes the application files and Start Menu shortcuts, and **leaves your personal config, inbox, logs, and ADIF log intact** in `%APPDATA%\open-hf-2800` and `%LOCALAPPDATA%\open-hf-2800`. Delete those folders manually if you want a complete wipe.
- **Portable `.zip`:** Simply delete the extracted `open-hf-2800-*` folder (and optionally the AppData folders above).

---

## 8. Troubleshooting

- **Top HUD shows amber `RX CPU LOAD` / `RX CPU LAG` or red `RX DROPS` (or bursts visible on the waterfall fail to decode):**
  - Your CPU or audio driver fell behind real-time 48 kHz RX scanning. Hover the badge for exact queue depth, shed-block counts (last 30 s / session), and drop counts. Amber `RX CPU LOAD` clears automatically after 30 s of healthy RX; red `RX DROPS` stays visible for the session so lost audio blocks are never missed.
  - **Fix:** Switch Windows off **Battery Saver / Best power efficiency** (use **Balanced** or **Best performance**, ideally plugged in on older dual-core laptops), uncheck **`4-Slot 500 Hz RX`** in **Setup** (cuts RX CPU by keeping single-carrier 1500 Hz Wide + Narrow RX), lower the Waterfall rate selector below the waterfall to **30 Hz** (or **15 Hz**), and close heavy background apps (such as 3D panadapters) if running on a modest dual-core CPU.
- **Waterfall looks very hot, `BUSY` stays on, or RX level jumps back up right after transmitting:**
  - `open-hf-2800` has no software RX gain or waterfall auto-scaling; a sudden jump in the `RX -XX dB` meter or waterfall brightness after a transmission is Windows re-normalizing the `USB Audio CODEC` input when TX playback opens.
  - Press **Win+R** → `mmsys.cpl` → **Recording** → **`Microphone (USB Audio CODEC)` → Properties**, turn **Audio Enhancements OFF**, set **Levels** near **`0.0 dB`** (~40–55% on PCM2901 rigs like the IC-7300), and set the **Communications** tab to **Do nothing**. Then adjust your radio's USB AF Output Level so idle noise sits around `-45` to `-30 dB` on the app's `RX` meter.
- **RX audio is silent even though the right device is selected:**
  - Open **Windows Settings → Privacy & security → Microphone** and verify both **Microphone access** and **Let desktop apps access your microphone** are turned **On**. Windows treats radio USB audio inputs as microphones and silently mutes them if this is off.
- **Audio stops working after plugging/unplugging USB devices:**
  - Numeric device indices can shift when USB hardware changes. The Setup tab pickers show and save the device name and Windows audio API instead; an older numeric setting is converted to the name automatically. If a saved device is missing, the picker shows it marked `(not found)`.
- **`Access Denied` on `COMx`:**
  - Only one Windows application can open a serial COM port at a time. Close any other program using that port, or use **FLRIG** or **Hamlib `rigctld`** so multiple programs can share CAT/PTT.
- **SmartScreen or antivirus blocks `ohf-modemd.exe` or `ohf-gui.exe`:**
  - Unsigned executables can occasionally trigger heuristic warnings. Confirm the file's SHA-256 matches `SHA256SUMS-windows-x64.txt` from the GitHub Release; if needed, add an exclusion for `%LOCALAPPDATA%\Programs\open-hf-2800` in Windows Security.
- **`ohf-modemd.exe` is still in Task Manager after the window closes:**
  - Closing `ohf-gui` closes the modem's control pipe. The bundled daemon treats that as "unkey and exit." If a copy is still listed, end that task. A transmission already in progress is also forced off by the PTT watchdog (25 s by default, `--tx-timeout`) while the daemon process is still alive. If you upgraded from v0.4.x, an old `ohf-daemon.exe` may still be running from before the upgrade; end that task too. A `rigctld` started by **Start rigctld for me** stops with the modem; a Hamlib window you opened yourself (or `hamlib\start-rigctld-flex.bat`) keeps running until you close it.
- **Testing audio devices or Hamlib from the command line:**
  - Open **Start Menu → open-hf-2800 → open-hf-2800 Command Prompt (CLI & Hamlib)** and run:
    ```cmd
    ohf-modemd --list-audio
    rigctld --version
    ```
- **Running over Remote Desktop, in a VM, or on older GPUs:**
  - `ohf-gui` uses DirectX 12 with hardware OpenGL fallback via `wgpu` (deliberately excluding older Vulkan drivers that can crash on some Intel integrated GPUs) and automatically falls back to Windows' built-in DirectX 12 software renderer (Microsoft Basic Render Driver / WARP) if no hardware GPU is available. If graphics initialization ever fails, `ohf-gui` displays an error dialog with the exact adapter details; check that Windows Update / GPU drivers are current. For ultra-low-overhead operation without a GPU, run **`ohf-tui.exe --local`** from the Start Menu (**open-hf-2800 Terminal UI (TUI)**) or PowerShell.
- **Reporting issues:**
  - Click **Report** in the top-right corner of `ohf-gui` to export a privacy-safe diagnostics `.zip` bundle.

---

## 9. Licenses & Credits

- **`open-hf-2800`:** Copyright (c) 2026 Jason Milldrum (NT7S), licensed under the **MIT License** (`LICENSE`). Upstream project: <https://github.com/NT7S/open-hf-2800>.
- **Hamlib 4.7.2 (`hamlib\rigctld.exe`, `hamlib\rigctl.exe`, `hamlib\libhamlib-4.dll`):** Bundled as standalone external executables (not linked into `ohf-gui` or `ohf-modemd`). `libhamlib-4.dll` is licensed under **LGPL-2.1-or-later** (`licenses\hamlib\COPYING.LIB.txt`); `rigctld.exe` and `rigctl.exe` are licensed under **GPL-2.0-or-later** (`licenses\hamlib\COPYING.txt`). Official source code: <https://github.com/Hamlib/Hamlib/releases/tag/4.7.2>.
- **Other bundled components** (the MinGW runtime and libusb DLLs shipped with Hamlib, and the Rust crates and fonts inside `ohf-gui.exe` and `ohf-modemd.exe`) have their license texts under `licenses\` and are summarized in **`THIRD_PARTY_NOTICES.txt`**.
