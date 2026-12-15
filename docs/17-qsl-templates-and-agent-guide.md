# Custom ASCII QSL Card Templates & AI Agent Design Guide

`ohf-gui` includes a built-in **QSL Card Studio** (**`🪪 Send QSL...`** in the **Chat & Files** tab) that populates ASCII QSL card templates live from the running modem (`STATUS` + `GET_HEARD` + station config) and transmits them straight over HF on **Stream #2** (resumable SHA-256 file transfer).

On first launch, `ohf-gui` automatically seeds your local templates folder with:
- `default_open_hf_2800.txt` — the built-in 78-column 16-APSK constellation QSL card
- `AGENT_INSTRUCTIONS.md` — a copy of this guide right inside the templates folder

### Where Templates Live

Click **`📂 Templates Folder`** inside **`Send QSL...`** (or **`📥 Import Template...`** to copy any `.txt` / `.qsl` file into it). Default OS paths:
- **Linux:** `~/.local/share/open-hf-2800/qsl_templates/`
- **macOS:** `~/Library/Application Support/org.open-hf-2800.open-hf-2800/qsl_templates/`
- **Windows:** `%LOCALAPPDATA%\open-hf-2800\open-hf-2800\data\qsl_templates\`

Any `.txt` or `.qsl` file placed in this folder appears immediately in the **Template** dropdown (click **`↻ Refresh`** if the dialog is already open). You can also render any template from the CLI using `python3 modem/ohf_qsl.py --template <path>`.

---

## Design Rules for Humans & AI Agents

If you are an AI agent (or human designer) creating a custom QSL card template for an `open-hf-2800` operator, follow these five rules:

1. **Pure 7-bit printable ASCII (`0x20`–`0x7E`) only** (`+ - | = / \ * o . : # _ ~ ^`). Avoid Unicode box-drawing characters and emojis in bordered art — glyph widths differ across Windows Notepad, macOS TextEdit, Linux terminals, and mailers.
2. **Keep every line 76–78 columns wide** (never exceed 80 columns) so the card never wraps on standard terminals or plain-text viewers.
3. **Always use fixed-width tag specifiers inside boxed layouts** (`{{TAG:width}}`). Without fixed widths, a 4-character callsign (`NT7S`) vs. a 9-character callsign (`W7/KD7XYZ`) will shift the right-hand border `|` out of alignment.
4. **Stay compact (~1.5–4 KB raw).** `open-hf-2800` compresses Stream #2 with `zstd`/`zlib`, so a ~2.2 KB ASCII card transmits as ~850 bytes over the air (~1–2 s at `G4`, ~4 s at `G2`, ~14 s on 500 Hz `N2`).
5. **Verify every rendered line has identical character width** with both short (`NT7S`, `20m`, `G4`) and long (`W7/KD7XYZ-1`, `160m`, `G7`) values. In `ohf-gui`, the live preview status line flags `> 80 cols` or non-ASCII characters automatically.

---

## Tag Syntax

| Syntax | Behavior | Example (`PEER_CALL = "W7AW"`) |
| :--- | :--- | :--- |
| `{{TAG}}` | Raw substitution (no padding) | `W7AW` |
| `{{TAG:12}}` | Left-aligned, exact width 12 (pads with spaces, truncates with `..`) | `W7AW        ` |
| `{{TAG:<12}}` | Explicit left-aligned, exact width 12 | `W7AW        ` |
| `{{TAG:>12}}` | Right-aligned, exact width 12 | `        W7AW` |
| `{{TAG:^12}}` | Centered, exact width 12 | `    W7AW    ` |

- Tag names are **case-insensitive** (uppercase recommended).
- Unknown tags (e.g. `{{TYPO}}`) are preserved verbatim so mistakes are immediately visible in the live preview.

---

## Complete Tag Reference

### Your Station
| Tag | Description | Example Value |
| :--- | :--- | :--- |
| `{{MY_CALL}}` | Station callsign (from daemon or config) | `NT7S` |
| `{{MY_OP}}` | Operator name | `JASON` |
| `{{MY_QTH}}` | Station QTH (city, state/country) | `AMITY, OR` |
| `{{MY_GRID}}` | 4- or 6-char Maidenhead grid square | `CN85kc` |
| `{{MY_URL}}` | Website, blog, or QRZ URL | `nt7s.com` |
| `{{RIG}}` | Transceiver model | `IC-7300` |
| `{{PWR}}` | Transmit power (falls back to `pwr_dbm` converted to W) | `45 W` |
| `{{ANT}}` | Antenna description | `40/20m Dipole` |
| `{{MY_STN}}` | Combined `RIG \| PWR \| ANT` summary | `IC-7300  \|  45 W  \|  Dipole` |
| `{{MY_CALL_ART_1}}` .. `{{MY_CALL_ART_5}}` | 5-line ASCII block letters for `MY_CALL` (pure art) | ` _   _ _____ _____ ____ ` |
| `{{MY_HEADER_0}}` .. `{{MY_HEADER_6}}` | 7-line smart 41-col header panel (side-by-side for 4-char calls, stacked for longer calls) | *(used in default template)* |

### Peer & QSO Details
| Tag | Description | Example Value |
| :--- | :--- | :--- |
| `{{PEER_CALL}}` | Connected peer callsign (or most recently heard / override) | `W7AW` |
| `{{PEER_GRID}}` | Peer Maidenhead grid (auto-populated if peer beaconed) | `CN87uq` |
| `{{CARD_ID}}` | Auto-incrementing card serial (`prefix-NNN`, bumps on HF send) | `BETA-001` |
| `{{DATE_UTC}}` | Current UTC date (`YYYY-MM-DD`) | `2026-12-08` |
| `{{TIME_UTC}}` | Current UTC time (`HH:MM UTC`) | `18:42 UTC` |
| `{{DATETIME_UTC}}` | Compact UTC timestamp (`YYYY-MM-DD HH:MMZ`) | `2026-12-08 18:42Z` |
| `{{BAND}}` | Amateur band derived from live CAT or manual RF frequency | `20m` |
| `{{FREQ_MHZ}}` | True RF center frequency (`dial + carrier`) in MHz | `14.146500` |
| `{{DIAL_MHZ}}` | Transceiver USB-D dial frequency in MHz | `14.145000` |
| `{{CARRIER_HZ}}` | Audio carrier offset in Hz | `1500` |
| `{{RF_FREQ_LINE}}` | Human-readable RF + dial/offset summary | `14.146500 MHz USB-D (Dial 14.145000 + 1500 Hz)` |
| `{{MODE}}` | Mode with bandwidth (`OHF2800 (2.8 kHz Wide)` or `OHF500 (500 Hz Narrow)`) | `OHF2800 (2.8 kHz Wide)` |
| `{{SUBMODE}}` | ADIF submode (`OHF2800` or `OHF500`) | `OHF2800` |
| `{{GEAR}}` | Active ACM gear (`G0`–`G7` or `N1`–`N3`) | `G4` |
| `{{GEAR_BPS}}` | PHY burst bitrate in bps | `5400` |
| `{{GEAR_MOD}}` | Modulation & LDPC code rate | `16-APSK R3/4` |
| `{{GEAR_FULL}}` | Combined gear, bps, and modulation | `G4 (5400 bps, 16-APSK R3/4)` |

### Live Modem Link Telemetry
| Tag | Description | Example Value |
| :--- | :--- | :--- |
| `{{SNR_DB}}` | Measured RX SNR in dB | `+18.4 dB` |
| `{{SNR_BAR}}` | 20-segment ASCII signal meter (`-10` to `+30 dB`) | `[##############......]` |
| `{{SNR_FULL}}` | `SNR_DB` + `SNR_BAR` combined (32 chars) | `+18.4 dB  [##############......]` |
| `{{EVM_DB}}` | Post-equalizer RX EVM in dB | `-28.6 dB` |
| `{{CFO_HZ}}` | Carrier frequency offset in Hz | `+1.2 Hz` |
| `{{MULTIPATH_MS}}` | UW-estimated HF multipath delay spread | `0.42 ms` |
| `{{COHERENCE}}` | Doppler channel coherence (`0.00`–`1.00`) | `0.97` |
| `{{TX_CHECK}}` | Peer's SACK EVM report on our TX | `W7AW measured -29.1 dB EVM on G4 (Clean <2.8 kHz!)` |
| `{{FRAMES_TX}}` / `{{FRAMES_RX}}` | Session L2 frame counts | `14` / `12` |
| `{{HARQ_TX}}` / `{{HARQ_RX}}` | IR-HARQ incremental redundancy repair counts | `1` / `0` |
| `{{SESSION_ID}}` | L2 session ID number | `42` |
| `{{SESSION_LINE}}` | Combined frames, HARQ repairs, and session ID | `TX 14 / RX 12 frames \| HARQ repairs: TX 1 / RX 0 \| SID #42` |
| `{{SOURCE_NOTE}}` | Telemetry source note | `live connected session via ohf-daemon` |

### Remarks & QSL Status
| Tag | Description | Example Value |
| :--- | :--- | :--- |
| `{{REMARKS}}` | Operator remarks text | `Thanks for beta testing open-hf-2800! 73!` |
| `{{PSE_QSL}}` | `[X]` when requesting QSL, else `[ ]` | `[X]` |
| `{{TNX_QSL}}` | `[X]` when thanking for QSL, else `[ ]` | `[ ]` |

---

## Starter Minimal Template (66 columns wide)

```text
+================================================================+
|  QSL CARD DE {{MY_CALL:10}}  ({{MY_QTH:16}}  {{MY_GRID:8}})         |
+----------------------------------------------------------------+
|  To: {{PEER_CALL:12}}  Date: {{DATE_UTC:10}}  Time: {{TIME_UTC:10}}        |
|  Band: {{BAND:4}}  Freq: {{FREQ_MHZ:9}} MHz  Gear: {{GEAR:3}} ({{GEAR_BPS:>5}} bps)     |
|  RX SNR: {{SNR_FULL:32}}   EVM: {{EVM_DB:>8}}      |
|  Stn:  {{MY_STN:54}}  |
|  Note: {{REMARKS:54}}  |
+================================================================+
```
