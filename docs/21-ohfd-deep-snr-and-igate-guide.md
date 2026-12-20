# OHFD Deep-SNR Asynchronous Mode & `ohf-igate` Guide (`v0.6.0+`)

**OHFD** (*Open-HF Deep-SNR*) is `open-hf-2800`'s ultra-weak-signal, **asynchronous** narrowband FSK beacon and telemetry mode (`OHFD30`, `OHFD60`, `OHFD120`). It runs **in parallel** alongside the normal 500 Hz Narrow QSO slots inside a standard 2.8–3.0 kHz `USB-DATA` transceiver passband—requiring **zero NTP/UTC clock synchronization**, **zero callsign hash tables**, and **zero heap allocation** in its MIT-licensed C99 transmit encoder for QRP microcontrollers.

---

## 1. Why OHFD?

Existing HF weak-signal telemetry modes (such as WSPR + U4B two-frame telemetry) rely on strict UTC minute alignment and 22-bit callsign hashes, or split position/sensor telemetry across multiple scheduled transmissions. OHFD takes a different design point suited to `open-hf-2800`:

- **Fully asynchronous:** Transmit at any second. The receiver searches time, frequency, and crystal drift (`±4 Hz/min`) continuously across a rolling 130 s baseband buffer—no GPS PPS or NTP clock required on either end.
- **Full 8-char Base-38 callsigns (zero hashes):** Every 15-byte frame carries an unambiguous 8-character callsign (extendable to 11 characters via Schema 5), native 4-bit SSID (`0`–`15`), 6-character Maidenhead grid, 5-bit TX power (`-30` to `+60 dBm`), 3-bit sequence number, and a self-describing 38-bit typed payload.
- **Coexists with 500 Hz Narrow QSOs:** By default OHFD occupies a **200 Hz sub-band at `2500–2700 Hz`** (`ohfd_center_hz = 2600.0`), completely clear of the four 500 Hz Narrow QSO slots (`S1` 600 Hz, `S2` 1150 Hz, `S3` 1700 Hz, `S4` 2250 Hz).
  - **Narrow-mode BUSY guard:** When operating in **500 Hz Narrow mode**, `ohf-modemd` automatically excludes `ohfd_center_hz ± 120 Hz` (`2480–2720 Hz`) from `ChannelBusyDetector` (unless a configured narrow QSO slot overlaps that guard band) so incoming OHFD beacons never block QSO slots. In **Wide mode**, the full `300–2700 Hz` passband remains monitored so wide transmissions do not stomp on OHFD beacons.
- **Dedicated Narrow+OHFD calling frequencies:** All 6 regional bandplan profiles (`us-fcc`, `uk-rsgb`, `iaru-r1`, `iaru-r2`, `iaru-r3`, `unrestricted`) define unified Narrow+OHFD calling presets separate from Wide calling frequencies (`1.850`, `3.585`, `5.354` non-US, `7.044`, `10.145`, `14.085`, `18.1062`, `21.085`, `24.926`, `28.105`, `50.335`, UK `70.275 MHz`). See **[docs/08-operator-setup-guide.md §6](08-operator-setup-guide.md#6-recommended-operating-frequencies--regional-bandplan-profiles)**.
- **Receive-only opt-in `ohf-igate` fan-out:** Decoded frames are always logged locally to UTC date-rolled JSONL (`ohfd_decodes_YYYY-MM-DD.jsonl`) and can optionally be forwarded to **APRS-IS**, **SondeHub Amateur**, and **PSKReporter**.

---

## 2. Physical Layer & Waveform Specification

Implemented in [`native/crates/ohf-phy/src/deep_snr.rs`](../native/crates/ohf-phy/src/deep_snr.rs) and the standalone C99 TX encoder [`native/crates/ohf-phy/c_ref/ohf_deep_encode.h`](../native/crates/ohf-phy/c_ref/ohf_deep_encode.h).

### 2.1 Modulation & Tier Parameters

- **Modulation:** Gray-coded continuous-phase **8-FSK** (`GRAY8_ENC = [0, 1, 3, 2, 6, 7, 5, 4]`), rectangular CP-8FSK by default (compatible with direct Si5351 RF synthesis and soundcard TX; optional GFSK `BT = 2.0`), with a 10 ms raised-cosine start/end edge ramp.
- **Total symbols per burst:** **172 symbols** = **144 data symbols** (3 × 48) + **28 sync symbols** (four unique order-7 Costas arrays at symbol indices `[0, 55, 110, 165]`: `[7 sync, 48 data, 7 sync, 48 data, 7 sync, 48 data, 7 sync]`).
- **Baseband sample rate:** `800.0 Hz` (`48,000 / 60`, produced by a 2-stage Blackman-Harris decimator `15 × 4` with a 513-tap brickwall LPF at `fc = 116 Hz`, `-0.1 dB @ ±100 Hz`, `-124 dB @ ±150 Hz`).
- **Design sensitivity target:** **−20 to −28 dB SNR** (2,500 Hz noise reference bandwidth), spanning `~−21.8 dB` (`OHFD30`), `~−24.6 dB` (`OHFD60`), and `~−28.2 dB` (`OHFD120`) in asynchronous AWGN.

| Tier | Symbol Period `T_sym` | Tone Spacing `df = 1/T_sym` | Occupied BW (`8 × df`) | Samples/Sym (`@ 800 Hz`) | Burst Duration (`172 × T_sym`) | Order-7 Costas Sync Array |
| :--- | :---: | :---: | :---: | :---: | :---: | :--- |
| **`OHFD30`** (`0`) | `160 ms` | `6.2500 Hz` | **`50.0 Hz`** | `128` | **`27.52 s`** | `[0, 1, 5, 3, 6, 2, 4]` |
| **`OHFD60`** (`1`) | `320 ms` | `3.1250 Hz` | **`25.0 Hz`** | `256` | **`55.04 s`** | `[0, 1, 6, 4, 3, 5, 2]` |
| **`OHFD120`** (`2`) | `640 ms` | `1.5625 Hz` | **`12.5 Hz`** | `512` | **`110.08 s`** | `[1, 3, 2, 5, 6, 0, 4]` |

### 2.2 Error Correction, Integrity & Interleaving

1. **Information frame:** `120 bits` (**15 bytes**).
2. **Integrity:** **CRC-24Q** (`poly = 0x1864CFB`, `init = 0xB704CE`, 24 bits appended MSB-first → `144 bits` / 18 bytes).
3. **FEC:** Systematic `Z = 8` **QC-LDPC(432, 144)** (exact rate `1/3`, 288 parity bits, zero 4-cycles; generator circulant table is `18 × 36 = 648` bytes).
4. **Whitening:** XOR with a 432-bit sequence from the 16-bit maximal-length LFSR `x¹⁶ + x¹⁴ + x¹³ + x¹¹ + 1` seeded with `0xACE1`.
5. **Interleaving:** Coprime bit permutation `idx(i) = (i * 137 + 19) mod 432`, grouped 3 bits MSB-first per 8-FSK symbol through `GRAY8_ENC`.

### 2.3 Receiver Pipeline & False-Decode Protection

`decode_ohfd_baseband()` processes the rolling 130 s (`104,000`-sample) 800 Hz complex baseband window through:

1. **QRM & QRN mitigation:** Kurtosis-gated impulsive QRN zero-blanking (`≥ 3.5σ` pre / `≥ 3.2σ` post) plus up to 12 iterations of time-domain persistent & drifting CW excision (subtracting stationary or drifting carriers `≥ +10.5` / `+15 dB` down to `0.0008 Hz` resolution).
2. **3D spectrogram search + 2-stage refinement:** 4× time / 2× frequency oversampled search across `(t0, f0, drift)` over the 200 Hz sub-band and `±4.0 Hz/min` drift, keeping up to 32 NMS peaks per tier and refining each with a 61-point fine search. A post-refinement pure-noise gate (`best_nc < 1.50 && best_coh < 7.0`) rejects obvious noise before BP/OSD (~4.2× faster idle scans on modest PCs).
3. **4-pass soft demodulation + BP + OSD-3:**
   - Pass 1: Non-coherent exact `ln(I₀)` LLRs → 60-iteration Sum-Product BP.
   - Pass 2: 2-symbol coherent pair marginalization (`NS=2`, `+1.0–1.5 dB` gain) → BP + BP-assisted OSD-3.
   - Pass 3: Costas-interpolated coherent phase-tracked demodulation (when `best_coh > 7.5 && best_coh > best_nc * 1.5`, up to `+2.0 dB` gain) → BP + OSD-3.
   - Pass 4: High-Doppler fallback reusing Pass 1's BP posterior directly into OSD-3 (Order 0..3 over 144 MRIPs, gated by normalized discrepancy `≤ 0.30`).
4. **Matched-filter `z_144` verification:** Every CRC-valid candidate is re-encoded and scored across its 144 data tones against 1,008 off-tone bins, requiring `z_144 ≥ 6.0` (BP), `≥ 6.5` (OSD-0/1), or `≥ 8.5` (OSD-2/3) (`P_fa < 10⁻¹⁵`).
5. **Cross-tier SIC & hum-sideband deduplication:** Up to 3 Successive Interference Cancellation passes reconstruct and subtract decoded bursts so weak stations buried under strong ones still decode. Simultaneous exact-payload copies matching either `|Δf| < 2·df` or `|Δt| < 2.0 s` (e.g., `±60/120 Hz` mains-hum sidebands) are collapsed, keeping the highest-SNR decode.

---

## 3. 15-Byte Wire Format & All 8 Payload Schemas

### 3.1 Common 120-Bit Frame Header (MSB-first)

| Bits | Width | Field | Encoding & Notes |
| :---: | :---: | :--- | :--- |
| `0..42` | 42 b | `callsign` | 8-char Base-38 (`" 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/"`, `38⁸ < 2⁴²`), right-padded with spaces. Extend to 9–11 chars via Schema 5 (`ExtendedCall`). |
| `42..46` | 4 b | `ssid` | Unsigned SSID `0..=15`. |
| `46..71` | 25 b | `grid` | 6-char (or centered 4-char) Maidenhead grid index (`0..18,662,400`), or `0x1FF_FFFF` for no fix (`None`). |
| `71..76` | 5 b | `power_dbm` | Index `0..=27` into `[-30, -27, -23, -20, -17, -13, -10, -7, -3, 0, 3, 7, 10, 13, 17, 20, 23, 27, 30, 33, 37, 40, 43, 47, 50, 53, 57, 60]` dBm; `31` = N/A. |
| `76..79` | 3 b | `seq` | Rolling sequence counter `0..=7` for multi-iGate and rescan deduplication. |
| `79..82` | 3 b | `schema` | Self-describing payload schema ID (`0..=7`). |
| `82..120` | 38 b | `payload` | Schema-specific 38-bit payload (`p38`). |

### 3.2 Payload Schemas (`0`–`7`)

Schemas 0 and 4 use the 64-character 6-bit text alphabet (`TEXT6_ALPHABET`: space, `0–9`, `A–Z`, `/-+.?!:#@*=_()[]<>,;^$%&'"~`). Schemas 0 and 5 carry the standard `beacon_caps` bitmask (`0x01 QRP`, `0x02 POTA`, `0x04 SOTA`, `0x08 IGATE`, `0x10 BBS`, `0x20 WINLINK`, `0x40 WIDE`, `0x80 SPOTTER`).

| ID | Variant (`kind`) | 38-Bit Layout (MSB → LSB) | Fields, Units & Ranges | Typical Use |
| :---: | :--- | :--- | :--- | :--- |
| **0** | `Beacon` (`"beacon"`) | `caps` (8b) \| `tag` (30b = 5×6b) | `caps: u8`; `tag`: 0–5 chars (`TEXT6_ALPHABET`) | Propagation beacon + capabilities + short tag (e.g. `"POTA"`, `"QRP"`) |
| **1** | `Balloon` (`"balloon"`) | `grid8_suffix` (7b) \| `altitude_m` (10b) \| `temp_c` (7b) \| `voltage_mv` (6b) \| `speed_kt` (5b) \| `gps_live` (1b) \| `status_bits` (2b) | `grid8_suffix` `0..=99` (`127`=N/A); `altitude_m` `0..=30,660 m` (`30 m` step, `1023`=N/A); `temp_c` `-64..=+62 °C` (`127`=N/A); `voltage_mv` `1800..=5520 mV` (`60 mV` step, `63`=N/A); `speed_kt` `0..=150 kt` (`5 kt` step, `31`=N/A); `gps_live: bool`; `status_bits` `0`=level / `1`=climbing / `2`=descending / `3`=float/alarm | Single-frame pico-balloon / high-altitude tracker (APRS-IS + SondeHub) |
| **2** | `Weather` (`"weather"`) | `voltage_dv` (7b) \| `temp_c` (7b) \| `pressure_hpa` (7b) \| `humidity_pct` (6b) \| `wind_kt` (5b) \| `alarm_flags` (6b) | `voltage_v` `0.0..=25.2 V` (`0.2 V` step); `temp_c` `-45..=+81 °C`; `pressure_hpa` `920..=1046 hPa`; `humidity_pct` `0..=100%` (`2%` step); `wind_kt` `0..=60 kt` (`2 kt` step); `alarm_flags` (6-bit health mask) | Remote solar / repeater / weather site telemetry |
| **3** | `AprsTelemetry` (`"aprs_telemetry"`) | `ch[0..4]` (4×8b) \| `digital_bits` (6b) | Four 8-bit analog channels (`0..=255`) + 6 digital bits (`0..=63`) | Generic APRS `T#` telemetry |
| **4** | `ShortText` (`"short_text"`) | `category` (2b) \| `text` (36b = 6×6b) | `category` `0..=3`; `text`: 0–6 chars (`TEXT6_ALPHABET`) | Short cleartext / POTA / SOTA / EmComm tag (e.g. `"US3186"`) |
| **5** | `ExtendedCall` (`"extended_call"`) | `call_suffix` (16b = 3×Base-38) \| `caps` (8b) \| `aux14` (14b) | Extends callsign to 9–11 chars (e.g. `VP2E/W1AB/P`) + `caps` + 14-bit aux | Compound / portable / DXpedition callsigns |
| **6** | `PrecisionPos` (`"precision_pos"`) | `lat_sub7` (7b) \| `lon_sub7` (7b) \| `course_deg6` (6b) \| `speed_kt` (6b) \| `voltage_mv` (6b) \| `temp_c` (6b) | Sub-subsquare lat/lon (`1/128` of 6-char square), `course` (`×6°`), `speed_kt` (`0..=63 kt`), `voltage_mv` (`1800..=5580 mV`, `60 mV` step), `temp_c` (`-64..=+62 °C`, `2 °C` step) | Mobile / maritime / expedition precision position |
| **7** | `Raw` (`"raw"`) | `bits38` (38b) | Raw 38-bit unsigned integer (`bits38_hex`) | Experimental / custom user payloads (not forwarded to APRS-IS or SondeHub) |

---

## 4. Operating OHFD in `ohf-gui`, `ohf-tui` & Headless `ohf-modemd`

### 4.1 Desktop GUI (`ohf-gui`)

1. **Pick a Narrow+OHFD calling preset** from the top-bar band dropdown (amber **`[Narrow+OHFD]`** entries, e.g., `20m N` `14.0850 MHz`, `40m N` `7.0440 MHz`, `30m N` `10.1450 MHz`). The main RF Deck shades the active 200 Hz OHFD sub-band with a `D` marker at `ohfd_center_hz ± 100 Hz`.
2. **Open the `Deep-SNR (OHFD)` tab:**
   - Toggle **`RX Listening`** live (`SET_OHFD_CONFIG`), tune **`Center (Hz)`** (`400–3200 Hz`, default `2600 Hz`), switch the zoomed 200 Hz slow waterfall between **`1s/row (4m)`** and **`2s/row (8m)`**, or click **`Dump IQ`** to save the current rolling 800 Hz baseband window for offline analysis.
   - **Transmit a beacon:** Choose **`OHFD30`** (27.5 s), **`OHFD60`** (55 s), or **`OHFD120`** (110 s), pick **Beacon** (Schema 0, optional 5-char tag) or **Short Text** (Schema 4, up to 6 chars), leave **Offset Hz** blank for automatic random spread inside `±80 Hz` (or enter a specific offset), and click **`Transmit`**. While keying, the red **`Stop TX`** button (`OHFD_ABORT`) immediately unkeys PTT without latching global TX Hold.
   - **OHFD-only TX Drive & Payload Power:** Because OHFD is a constant-envelope (0 dB PAPR) 100%-duty-cycle signal lasting 27.5–110 s, keying at your normal OFDM `tx_gain` can drive a rig much hotter than high-PAPR OFDM bursts. Use **`OHFD Drive`** (`0` down to `-30 dB`, default **`-10 dB`** = 1/10 power) to attenuate OHFD audio independently without altering your OFDM `tx_gain`. The live **`Est. out`** readout estimates RF output watts from your Station Setup **Rig Max / Nominal Power** (`pwr_dbm`) scaled by the dB attenuation. Use **`Payload Pwr`** to choose **`Auto`** (tracks `Est. out` quantized to the 5-bit power table), **`N/A (omit)`**, or any explicit dBm/watt step from `-30 dBm (1 µW)` to `60 dBm (1 kW)`.
     - *Safety & TOT:* `OHFD_TX` requires an **idle** link, clear channel (`BUSY` off), attended operation, bandplan clearance, and your own base callsign (§ 97.119). `ohf-modemd` temporarily extends its PTT watchdog timeout for long `OHFD60`/`OHFD120` bursts (capped at 125 s) and restores it automatically on unkey.
   - **Heard / Decodes table:** Displays newest-first decodes (`UTC`, `Tier`, `Callsign`, `Grid`, `Pwr`, `SNR`, `Drift`, `Stage`, `Audio Hz`, `Payload`) plus the active `ohfd_decodes_YYYY-MM-DD.jsonl` path.
3. **Setup & Calibration tab:** Configure startup defaults under **`Deep-SNR (OHFD)`** and **`iGate / Fan-Out (opt-in)`** (APRS-IS host/port, SondeHub, PSKReporter OHFD).

### 4.2 Terminal UI (`ohf-tui`)

- **Tab `7:OHFD`** (press **`7`** in `[NORMAL]` mode): Displays live OHFD status, a Unicode zoomed slow waterfall (`1s`/`2s` scroll), and the 10-column decodes table.
  - Keys on Tab 7: `j`/`k` (or `Up`/`Down`) navigate decodes, **`t`** cycle TX tier (`OHFD30` → `OHFD60` → `OHFD120`), **`b`** (press twice within 3 s) transmit beacon, **`x`** abort active OHFD TX, **`-`/`+`** adjust OHFD TX drive backoff in 1 dB steps, **`e`** toggle live RX, **`v`** toggle `1s`/`2s` waterfall scroll, **`d`** dump 800 Hz IQ capture, **`c`** clear list.
- **Slash commands (from any tab):**
  - `/ohfd [status|log]` — live status, drive/power settings + recent decodes
  - `/ohfd on|off` — toggle background OHFD RX live
  - `/ohfd freq <400..3200>` — change sub-band center live
  - `/ohfd backoff <0..30>` (or `/ohfd drive <-30..0>`) — set OHFD-only TX audio attenuation in dB and show estimated output watts
  - `/ohfd pwr <auto|na|-30..60>` — set OHFD payload power mode (`auto` tracks estimated output, `na` omits, or explicit dBm)
  - `/ohfd tx [OHFD30|OHFD60|OHFD120] [text]` — transmit Beacon (empty text) or ShortText (up to 6 chars)
  - `/ohfd abort` (or `stop`) — immediately abort an active OHFD transmission
  - `/ohfd dump` — write rolling 800 Hz IQ capture to `<log_dir>/ohfd_debug/`
  - `/igate [status]` and `/igate aprs|sondehub|psk [on|off]` — inspect or toggle iGate config (apply via Setup Tab `5` → Save & reconnect)

### 4.3 Headless `ohf-modemd`, CPU Throttling & `client.toml`

`ohf-modemd` runs the OHFD receiver **on by default** (`--ohfd`, `--ohfd-center-hz 2600.0`). On modest PCs, the scanner automatically protects real-time RX:
- Base scan cadence is **15 s** (cooldown stamped *after* each scan finishes), scaling adaptively to `max(15 s, 2.5 × last_scan_ms)` capped at **60 s**.
- Heavy OHFD scans pause automatically while the L2 engine is not `IDLE` or if `rx_scans_shed_recent > 0` (`ohfd_scans_should_pause`).

**CLI flags (`ohf-modemd`):**

| Flag | Default | Purpose |
| :--- | :--- | :--- |
| `--ohfd` / `--no-ohfd` | `--ohfd` (ON) | Enable or disable the parallel `OHFD30/60/120` background receiver. |
| `--ohfd-center-hz <HZ>` | `2600.0` | Center of the 200 Hz OHFD sub-band (`400.0..=3200.0`). |
| `--ohfd-save-captures` | `false` | Save rolling 800 Hz `.cf32` + `.json` scan windows into `<log_dir>/ohfd_debug/` (keeps newest 3). |
| `--aprs-igate` / `--no-aprs-igate` | OFF | Enable opt-in receive-only APRS-IS iGate forwarding. |
| `--aprs-host <HOST>` / `--aprs-port <PORT>` | `rotate.aprs2.net` / `14580` | APRS-IS server endpoint. |
| `--aprs-passcode <CODE>` | *(empty; prefer env)* | APRS-IS passcode. **Prefer `OHF_APRS_PASSCODE` env var** so the passcode never appears in `ps` or config files. |
| `--sondehub` / `--no-sondehub` | OFF | Enable opt-in SondeHub Amateur balloon telemetry uploads (uses system `curl`). |
| `--sondehub-url <URL>` | `https://api.v2.sondehub.org/amateur/telemetry` | SondeHub Amateur ingest endpoint. |
| `--pskreporter-ohfd` / `--no-pskreporter-ohfd` | OFF | Forward OHFD decodes into the `--pskreporter` IPFIX worker (requires `--pskreporter`). |

**`client.toml` / `config.toml` keys (`ohf-app`):** `ohfd_enabled = true`, `ohfd_center_hz = 2600.0`, `ohfd_tx_backoff_db = 10.0`, `ohfd_tx_power_mode = "auto"` (`"auto" | "fixed" | "omit"`), `ohfd_tx_power_dbm = 37`, `aprs_igate_enabled = false`, `aprs_host = "rotate.aprs2.net"`, `aprs_port = 14580`, `sondehub_enabled = false`, `pskreporter_ohfd_enabled = false`. *(Passcodes are intentionally never stored in `client.toml`.)*

**Durable local decode log:** Every valid OHFD decode appends one JSON line to `<log_dir>/ohfd_decodes_YYYY-MM-DD.jsonl` (preserving `ts_utc`, `reporter_callsign`, `reporter_grid`, `mode`, `rf_freq_hz`, `carrier_hz`, `snr_2500_db`, `drift_hz_per_min`, `start_sec`, `decoder_stage`, `src`, `ssid`, `full_callsign`, `grid`, `power_dbm`, `seq`, `schema`, `payload`, and `raw_hex`). Up to 2 newest decode logs (and optional `ohfd_debug/` captures) are automatically bundled in `ohf-report-*.zip` diagnostic exports.

---

## 5. `ohf-igate` Opt-In Reporting Fan-Out

Implemented in [`native/crates/ohf-igate/`](../native/crates/ohf-igate/). Every external sink is **OFF by default**, **receive-only** (never transmits RF), and uses per-sink deduplication (`120 s` window keyed on `(sink, callsign, schema, seq, band)`) over a bounded 256-item non-blocking queue.

| Sink | Inputs Forwarded | Auth / Config | Key Details |
| :--- | :--- | :--- | :--- |
| **APRS-IS** (`rotate.aprs2.net:14580`) | OHFD schemas **0–6** (Schema 7 `Raw` skipped) + incoming `StreamId::Aprs` TNC2 datagrams | `OHF_APRS_PASSCODE` env var (verified via `# logresp`) | Uses tocall `APOHF1` and receive-only `qAO,{igate}` path. Skips non-APRS portable/long calls (`> 9` chars or `/P`), self-originated TNC2, third-party `}` smuggling, and cached `gps_live == false` balloon fixes. |
| **SondeHub Amateur** (`PUT .../amateur/telemetry`) | OHFD **Schema 1 (`Balloon`)** only | None (uses OS `curl`, HTTPS/HTTP only, 15 s timeout) | Requires `gps_live == true`, grid, and `altitude_m`. Sets `datetime` to the burst's `frame_start_utc` so multiple receiving stations merge cleanly on SondeHub, with `modulation` = `OHFD30`/`OHFD60`/`OHFD120`, `frequency` (MHz), `snr`, `alt`, `temp`, `batt`, `vel_h`, and `uploader_callsign`. |
| **PSKReporter OHFD** (`report.pskreporter.info:4739`) | All OHFD schemas (**0–7**) | Requires `--pskreporter` + valid non-placeholder callsign & grid | Reuses the native IPFIX/UDP worker while preserving the exact `OHFD30` / `OHFD60` / `OHFD120` mode string. |

**Safety & privacy guards:**
- **Simulated `--backend udp` protection:** Public APRS-IS (`*aprs2.net`, `*aprs.net`) and SondeHub (`*sondehub.org*`) endpoints are automatically blocked whenever `ohf-modemd` runs with `--backend udp`, preventing bench tests from polluting live public networks.
- **Passcode hygiene:** Set `OHF_APRS_PASSCODE=<your_code>` in your shell environment (or `/etc/open-hf-2800/modemd.env` with `chmod 600` for headless `systemd` stations). The GUI/TUI Setup tab shows a daemon-reported passcode status indicator without ever storing or printing the passcode.

```bash
# Example headless Narrow+OHFD monitor + opt-in iGate (Linux systemd / CLI):
export OHF_APRS_PASSCODE=12345   # replace with your own callsign passcode
ohf-modemd \
  --callsign NT7S --grid CN85kc --narrow-only \
  --audio-in "hw:CODEC,0" --audio-out "hw:CODEC,0" --ptt civ --civ-port /dev/ttyUSB0 \
  --ohfd --ohfd-center-hz 2600 \
  --pskreporter --pskreporter-ohfd \
  --aprs-igate --sondehub
```

---

## 6. Standalone QRP & Microcontroller Beacons (C99 Encoder + Si5351)

For solar pico-balloons, battery QRP beacons, or standalone RF exciters, `ohf-phy` ships a **zero-allocation, integer-only, MIT-licensed C99 reference TX encoder**:

- **Library:** [`native/crates/ohf-phy/c_ref/ohf_deep_encode.h`](../native/crates/ohf-phy/c_ref/ohf_deep_encode.h) and [`ohf_deep_encode.c`](../native/crates/ohf-phy/c_ref/ohf_deep_encode.c) (~705 bytes ROM tables, PROGMEM-friendly, verified bit-exact against Rust across all 8 schemas and all 3 tiers in `cargo test -p ohf-phy --test ohfd_c_parity`).
- **Arduino + Si5351 example:** [`native/crates/ohf-phy/c_ref/examples/si5351_ohfd_beacon/`](../native/crates/ohf-phy/c_ref/examples/si5351_ohfd_beacon/README.md) pairs Etherkit's `Si5351` library (v2.x) with `ohf_deep_encode.{h,c}` to key `OHFD30`, `OHFD60`, and `OHFD120` directly at RF using the Si5351's `0.01 Hz` resolution (`tone * 625`, `(tone * 625 + 1) / 2`, `(tone * 625 + 2) / 4` hundredths-of-Hz).
- For embedding the full modem + receiver in C/C++ applications, see **[docs/20-c-abi-embedding.md](20-c-abi-embedding.md)**.

---

## 7. Related Documentation

- **[docs/08-operator-setup-guide.md](08-operator-setup-guide.md#6-recommended-operating-frequencies--regional-bandplan-profiles)** — Full 160 m–4 m Wide and Narrow+OHFD calling frequency table across all 6 regional profiles.
- **[docs/15-daemon-ipc-and-telemetry.md](15-daemon-ipc-and-telemetry.md)** — `:7350` JSON-lines IPC (`SET_OHFD_CONFIG`, `OHFD_TX`, `OHFD_ABORT`, `OHFD_DUMP_CAPTURE`, `OHFD_RX`, `OHFD_WATERFALL_ROW`) and `:7351` `OHFT` telemetry.
- **[docs/16-gui-operator-guide.md](16-gui-operator-guide.md)** — `ohf-gui` and `ohf-tui` operator walkthroughs and QSO playbooks.
- **[native/crates/ohf-phy/c_ref/examples/si5351_ohfd_beacon/README.md](../native/crates/ohf-phy/c_ref/examples/si5351_ohfd_beacon/README.md)** — Hardware wiring and Arduino IDE build steps for Si5351 OHFD beacons.
