//! Template-based ASCII QSL card engine for `open-hf-2800`.
//!
//! End users (and AI agents) can drop custom `.txt` or `.qsl` templates into
//! `config.qsl_templates_dir` using `{{TAG}}` or fixed-width box-safe tags such
//! as `{{PEER_CALL:14}}`, `{{SNR_DB:>8}}`, or `{{MY_CALL:^20}}`.
//!
//! On first launch, `ensure_qsl_templates_seeded` writes:
//! - `default_open_hf_2800.txt` (built-in 78-column 16-APSK constellation card)
//! - `AGENT_INSTRUCTIONS.md` (tag reference & design guide for humans and AI agents)

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;

use crate::adif::freq_to_band;
use crate::state::AppState;

pub const DEFAULT_TEMPLATE_FILENAME: &str = "default_open_hf_2800.txt";
pub const AGENT_INSTRUCTIONS_FILENAME: &str = "AGENT_INSTRUCTIONS.md";

/// Built-in 78-column pure 7-bit ASCII QSL card template with 16-APSK emblem.
pub const DEFAULT_QSL_TEMPLATE: &str = "\
+============================================================================+
|      * * *   CONFIRMING TWO-WAY OPEN-HF-2800 BETA-TEST HF QSO   * * *      |
+===========================================+================================+
| {{MY_HEADER_0:41}} |         *          16-APSK     |
| {{MY_HEADER_1:41}} |     *   |   *      UW-SC-FDE   |
| {{MY_HEADER_2:41}} |   *  o  |  o  *    QC-LDPC     |
| {{MY_HEADER_3:41}} |  *------+------*   IR-HARQ     |
| {{MY_HEADER_4:41}} |   *  o  |  o  *    < 2.8 kHz   |
| {{MY_HEADER_5:41}} |     *   |   *      OPEN SOURCE |
| {{MY_HEADER_6:41}} |         *          MIT LICENSE |
+===========================================+================================+
|  TO RADIO : {{PEER_CALL:14}}  PEER GRID : {{PEER_GRID:10}}  CARD : {{CARD_ID:12}}    |
|  DATE UTC : {{DATE_UTC:14}}  TIME UTC  : {{TIME_UTC:10}}  BAND : {{BAND:12}}    |
|  RF FREQ  : {{RF_FREQ_LINE:61}}  |
|  MODE     : {{MODE:22}}  GEAR : {{GEAR_FULL:30}}  |
+----------------------------------------------------------------------------+
|  MODEM LINK TELEMETRY ({{SOURCE_NOTE:49}})  |
|  RX SNR   : {{SNR_FULL:32}}  RX EVM    : {{EVM_DB:15}}  |
|  RX CFO   : {{CFO_HZ:10}}  MULTIPATH : {{MULTIPATH_MS:9}}  COHERENCE : {{COHERENCE:14}}  |
|  TX CHECK : {{TX_CHECK:61}}  |
|  SESSION  : {{SESSION_LINE:61}}  |
+----------------------------------------------------------------------------+
|  MY STN   : {{MY_STN:61}}  |
|  REMARKS  : {{REMARKS:61}}  |
+----------------------------------------------------------------------------+
|  PSE QSL {{PSE_QSL:3}}   TNX QSL {{TNX_QSL:3}}   |   https://github.com/NT7S/open-hf-2800      |
|  Delivered over HF via open-hf-2800 Stream #2 (SHA-256)  *  73 & DX!       |
+============================================================================+
";

/// Instructions auto-seeded inside the QSL templates directory for humans and AI agents.
pub const AGENT_INSTRUCTIONS_MD: &str = r#"# open-hf-2800 Custom QSL Card Template Guide (For Humans & AI Agents)

Drop any `.txt` or `.qsl` file into this folder and it will appear immediately in the
**Send QSL** template picker inside `ohf-gui` (click **Refresh** if the app is already open).

---

## Quick Design Rules (Important for AI Agents)

1. **Use pure 7-bit printable ASCII (`0x20`–`0x7E`)** (`+ - | = / \ * o . : # _ ~ ^`) for box
   borders and artwork. Unicode box-drawing characters and emojis can vary in width across
   Windows Notepad, macOS TextEdit, Linux terminals, and email clients.
2. **Target 76–78 columns maximum line width** (never exceed 80 columns) so cards never wrap in
   terminals, Notepad, or plain-text mailers.
3. **ALWAYS use width specifiers inside boxed layouts** (`{{TAG:width}}`) so right-hand box
   borders (`|`) stay pixel-aligned regardless of whether a callsign is 4 chars (`NT7S`) or
   10 chars (`W7/KD7XYZ`).
4. **Keep raw file size compact (~1.5–4 KB).** `open-hf-2800` automatically compresses Stream #2
   with `zstd`/`zlib`, so a 2.2 KB ASCII card shrinks to ~850 bytes on the air (~1–2 s at `G4`,
   ~4 s at `G2`, ~14 s on 500 Hz `N2`).
5. **Verify every line has the exact same width after rendering** with realistic long and short
   values before handing the template to the user.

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
- Unknown tags (e.g. `{{TYPO}}`) are left verbatim so typos are easy to spot in the live preview.

---

## Available Template Tags

### Your Station
| Tag | Description | Example Value |
| :--- | :--- | :--- |
| `{{MY_CALL}}` | Station callsign (from modem or config) | `NT7S` |
| `{{MY_OP}}` | Operator name | `JASON` |
| `{{MY_QTH}}` | Station QTH (city, state/country) | `AMITY, OR` |
| `{{MY_GRID}}` | 4- or 6-char Maidenhead grid square | `CN85kc` |
| `{{MY_URL}}` | Website, blog, or QRZ URL | `nt7s.com` |
| `{{RIG}}` | Transceiver model | `IC-7300` |
| `{{PWR}}` | Transmit power (falls back to `pwr_dbm` in W) | `45 W` |
| `{{ANT}}` | Antenna description | `40/20m Dipole` |
| `{{MY_STN}}` | Combined `RIG \| PWR \| ANT` summary | `IC-7300  \|  45 W  \|  Dipole` |
| `{{MY_CALL_ART_1}}` .. `{{MY_CALL_ART_5}}` | 5-line ASCII block letters for `MY_CALL` (pure art) | ` _   _ _____ _____ ____ ` |
| `{{MY_HEADER_0}}` .. `{{MY_HEADER_6}}` | 7-line smart 41-col header panel (auto side-by-side or stacked with QTH/Grid/Op/URL) | *(used in default template)* |

### Peer & QSO Details
| Tag | Description | Example Value |
| :--- | :--- | :--- |
| `{{PEER_CALL}}` | Connected peer callsign (or most recently heard) | `W7AW` |
| `{{PEER_GRID}}` | Peer Maidenhead grid (auto-filled if peer beaconed) | `CN87uq` |
| `{{CARD_ID}}` | Auto-incrementing QSL serial (`prefix-NNN`) | `BETA-001` |
| `{{DATE_UTC}}` | Current UTC date (`YYYY-MM-DD`) | `2026-12-08` |
| `{{TIME_UTC}}` | Current UTC time (`HH:MM UTC`) | `18:42 UTC` |
| `{{DATETIME_UTC}}` | Compact UTC timestamp (`YYYY-MM-DD HH:MMZ`) | `2026-12-08 18:42Z` |
| `{{BAND}}` | Amateur band derived from CAT/manual RF frequency | `20m` |
| `{{FREQ_MHZ}}` | True RF center frequency (`dial + carrier`) in MHz | `14.146500` |
| `{{DIAL_MHZ}}` | Transceiver USB-D dial frequency in MHz | `14.145000` |
| `{{CARRIER_HZ}}` | Audio carrier offset in Hz | `1500` |
| `{{RF_FREQ_LINE}}` | Human-readable RF + dial/offset summary | `14.146500 MHz USB-D (Dial 14.145000 + 1500 Hz)` |
| `{{MODE}}` | Mode with bandwidth (`OHF2800 (2.8 kHz Wide)` or `OHF500 (500 Hz Narrow)`) | `OHF2800 (2.8 kHz Wide)` |
| `{{SUBMODE}}` | ADIF submode string (`OHF2800` or `OHF500`) | `OHF2800` |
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
| `{{TX_CHECK}}` | Peer's SACK EVM cleanliness report on our TX | `W7AW measured -29.1 dB EVM on G4 (Clean <2.8 kHz!)` |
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

## Minimal Example Template (66 cols wide)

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

Save your custom design as e.g. `my_custom_qsl.txt` in this folder, then open **Send QSL...**
in `ohf-gui` to preview it live and verify all borders align cleanly!
"#;

#[derive(Debug, Clone)]
pub struct QslTemplateEntry {
    pub filename: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct QslRenderResult {
    pub text: String,
    pub filename: String,
    pub bytes_raw: usize,
    pub lines: usize,
    pub max_cols: usize,
    pub non_ascii_chars: usize,
}

fn gear_meta(gear: &str) -> Option<(u32, &'static str, bool)> {
    match gear.trim().to_ascii_uppercase().as_str() {
        "G0" => Some((80, "pi/2-BPSK R1/3", true)),
        "G1" => Some((600, "pi/2-BPSK R1/3", false)),
        "G2" => Some((1800, "QPSK R1/2", false)),
        "G3" => Some((3600, "8-PSK R2/3", false)),
        "G4" => Some((5400, "16-APSK R3/4", false)),
        "G5" => Some((7500, "32-APSK R3/4", false)),
        "G6" => Some((9000, "64-APSK R5/6", false)),
        "G7" => Some((10500, "128-APSK R5/6", false)),
        "N1" => Some((240, "QPSK R1/2", true)),
        "N2" => Some((480, "8-PSK R2/3", true)),
        "N3" => Some((720, "16-APSK R3/4", true)),
        _ => None,
    }
}

fn dbm_to_watts_str(pwr_dbm: u8) -> String {
    if pwr_dbm == 0 {
        return String::new();
    }
    let watts = 10.0_f64.powf((pwr_dbm as f64 - 30.0) / 10.0);
    if watts >= 9.5 {
        format!("{:.0} W", watts)
    } else if watts >= 0.95 {
        format!("{:.1} W", watts)
    } else {
        format!("{:.0} mW", watts * 1000.0)
    }
}

fn snr_bar(snr_db: Option<f32>) -> String {
    const WIDTH: usize = 20;
    let Some(v) = snr_db else {
        return format!("[{}]", ".".repeat(WIDTH));
    };
    let frac = ((v + 10.0) / 40.0).clamp(0.0, 1.0);
    let filled = (frac * WIDTH as f32).round() as usize;
    let filled = filled.min(WIDTH);
    format!("[{}{}]", "#".repeat(filled), ".".repeat(WIDTH - filled))
}

fn block_glyph(ch: char) -> Option<[&'static str; 5]> {
    Some(match ch {
        'A' => [" ### ", "#   #", "#####", "#   #", "#   #"],
        'B' => ["#### ", "#   #", "#### ", "#   #", "#### "],
        'C' => [" ####", "#    ", "#    ", "#    ", " ####"],
        'D' => ["#### ", "#   #", "#   #", "#   #", "#### "],
        'E' => ["#####", "#    ", "#### ", "#    ", "#####"],
        'F' => ["#####", "#    ", "#### ", "#    ", "#    "],
        'G' => [" ####", "#    ", "#  ##", "#   #", " ####"],
        'H' => ["#   #", "#   #", "#####", "#   #", "#   #"],
        'I' => [" ### ", "  #  ", "  #  ", "  #  ", " ### "],
        'J' => ["  ###", "   # ", "   # ", "#  # ", " ##  "],
        'K' => ["#   #", "#  # ", "###  ", "#  # ", "#   #"],
        'L' => ["#    ", "#    ", "#    ", "#    ", "#####"],
        'M' => ["#   #", "## ##", "# # #", "#   #", "#   #"],
        'N' => ["#   #", "##  #", "# # #", "#  ##", "#   #"],
        'O' => [" ### ", "#   #", "#   #", "#   #", " ### "],
        'P' => ["#### ", "#   #", "#### ", "#    ", "#    "],
        'Q' => [" ### ", "#   #", "# # #", "#  # ", " ## #"],
        'R' => ["#### ", "#   #", "#### ", "#  # ", "#   #"],
        'S' => [" ####", "#    ", " ### ", "    #", "#### "],
        'T' => ["#####", "  #  ", "  #  ", "  #  ", "  #  "],
        'U' => ["#   #", "#   #", "#   #", "#   #", " ### "],
        'V' => ["#   #", "#   #", "#   #", " # # ", "  #  "],
        'W' => ["#   #", "#   #", "# # #", "## ##", "#   #"],
        'X' => ["#   #", " # # ", "  #  ", " # # ", "#   #"],
        'Y' => ["#   #", " # # ", "  #  ", "  #  ", "  #  "],
        'Z' => ["#####", "   # ", "  #  ", " #   ", "#####"],
        '0' => [" ### ", "#  ##", "# # #", "##  #", " ### "],
        '1' => ["  #  ", " ##  ", "  #  ", "  #  ", " ### "],
        '2' => ["#### ", "    #", " ### ", "#    ", "#####"],
        '3' => ["#### ", "    #", " ### ", "    #", "#### "],
        '4' => ["#   #", "#   #", "#####", "    #", "    #"],
        '5' => ["#####", "#    ", "#### ", "    #", "#### "],
        '6' => [" ### ", "#    ", "#### ", "#   #", " ### "],
        '7' => ["#####", "   # ", "  #  ", " #   ", " #   "],
        '8' => [" ### ", "#   #", " ### ", "#   #", " ### "],
        '9' => [" ### ", "#   #", " ####", "    #", " ### "],
        '-' => ["     ", "     ", " ### ", "     ", "     "],
        '/' => ["    #", "   # ", "  #  ", " #   ", "#    "],
        _ => return None,
    })
}

/// Render 5-line pure ASCII block art for a callsign (custom crisp art for NT7S).
pub fn render_callsign_art(callsign: &str) -> [String; 5] {
    let cs = callsign.trim().to_ascii_uppercase();
    if cs == "NT7S" {
        return [
            r" _   _ _____ _____ ____  ".into(),
            r"| \ | |_   _|___  / ___| ".into(),
            r"|  \| | | |    / /\___ \ ".into(),
            r"| |\  | | |   / /  ___) |".into(),
            r"|_| \_| |_|  /_/  |____/ ".into(),
        ];
    }
    if !cs.is_empty() && cs.chars().all(|c| block_glyph(c).is_some()) && cs.len() <= 6 {
        let mut rows: [String; 5] = Default::default();
        for (i, ch) in cs.chars().enumerate() {
            let g = block_glyph(ch).unwrap();
            for r in 0..5 {
                if i > 0 {
                    rows[r].push(' ');
                }
                rows[r].push_str(g[r]);
            }
        }
        return rows;
    }
    let banner = format!("=== {} ===", if cs.is_empty() { "N0CALL" } else { &cs });
    let border = format!("+{}+", "-".repeat(banner.len()));
    let mid = format!("|{banner}|");
    [String::new(), border.clone(), mid, border, String::new()]
}

fn build_header_panel(call: &str, qth: &str, grid: &str, op: &str, url: &str) -> [String; 7] {
    let art = render_callsign_art(call);
    let art_w = art.iter().map(|r| r.chars().count()).max().unwrap_or(0);
    // 41 chars available inside `| {{MY_HEADER_N:41}} |`
    if art_w + 14 <= 41 {
        let meta = [
            qth.to_owned(),
            if grid.is_empty() {
                String::new()
            } else {
                format!("GRID: {grid}")
            },
            if op.is_empty() {
                String::new()
            } else {
                format!("OP:   {op}")
            },
            url.to_owned(),
        ];
        let mut out: [String; 7] = Default::default();
        out[0] = String::new();
        for idx in 0..5 {
            let right = if (1..=4).contains(&idx) {
                meta[idx - 1].as_str()
            } else {
                ""
            };
            let padded_art = format!("{:<width$}", art[idx], width = art_w);
            out[idx + 1] = format!(" {padded_art}  {right}");
        }
        out[6] = String::new();
        out
    } else {
        let mut sub_parts = Vec::new();
        if !qth.is_empty() {
            sub_parts.push(qth);
        }
        if !grid.is_empty() {
            sub_parts.push(grid);
        }
        if !op.is_empty() {
            sub_parts.push(op);
        }
        let sub = sub_parts.join(" * ");
        [
            String::new(),
            format!(" {}", art[0]),
            format!(" {}", art[1]),
            format!(" {}", art[2]),
            format!(" {}", art[3]),
            format!(" {}", art[4]),
            format!(" {sub}"),
        ]
    }
}

/// Ensure the user's QSL templates folder exists and contains the default template + AI agent instructions.
pub fn ensure_qsl_templates_seeded(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let def_path = dir.join(DEFAULT_TEMPLATE_FILENAME);
    if !def_path.exists() {
        fs::write(&def_path, DEFAULT_QSL_TEMPLATE)?;
    }
    let guide_path = dir.join(AGENT_INSTRUCTIONS_FILENAME);
    if !guide_path.exists() {
        fs::write(&guide_path, AGENT_INSTRUCTIONS_MD)?;
    }
    Ok(())
}

/// List all `.txt` and `.qsl` templates in `dir`, placing the default template first.
pub fn list_qsl_templates(dir: &Path) -> Vec<QslTemplateEntry> {
    let mut entries = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for ent in rd.flatten() {
            let path = ent.path();
            if !path.is_file() {
                continue;
            }
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if ext != "txt" && ext != "qsl" {
                continue;
            }
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                entries.push(QslTemplateEntry {
                    filename: name.to_owned(),
                    path,
                });
            }
        }
    }
    entries.sort_by(|a, b| {
        let a_def = a.filename == DEFAULT_TEMPLATE_FILENAME;
        let b_def = b.filename == DEFAULT_TEMPLATE_FILENAME;
        b_def.cmp(&a_def).then_with(|| a.filename.cmp(&b.filename))
    });
    entries
}

/// Copy a user-selected QSL template file into `templates_dir`.
pub fn import_qsl_template(src: &Path, templates_dir: &Path) -> std::io::Result<QslTemplateEntry> {
    ensure_qsl_templates_seeded(templates_dir)?;
    let raw_name = src
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("custom_qsl.txt");
    let mut safe: String = raw_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if !safe.to_ascii_lowercase().ends_with(".txt") && !safe.to_ascii_lowercase().ends_with(".qsl") {
        safe.push_str(".txt");
    }
    let dst = templates_dir.join(&safe);
    fs::copy(src, &dst)?;
    Ok(QslTemplateEntry {
        filename: safe,
        path: dst,
    })
}

/// Load a template by filename from `templates_dir`, falling back to `DEFAULT_QSL_TEMPLATE`.
pub fn load_qsl_template_text(templates_dir: &Path, filename: &str) -> String {
    let p = templates_dir.join(filename);
    if let Ok(text) = fs::read_to_string(&p) {
        return text;
    }
    DEFAULT_QSL_TEMPLATE.to_owned()
}

/// Build the full live tag dictionary from `AppState` (live `link_status` + `heard` + `config`).
pub fn build_qsl_context(state: &AppState, peer_override: Option<&str>) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    let cfg = &state.config;
    let ls = state.link_status.as_ref();

    let my_call = ls
        .map(|s| s.callsign.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cfg.callsign.trim().to_ascii_uppercase());
    let my_call = if my_call.is_empty() {
        "N0CALL".into()
    } else {
        my_call
    };

    let my_grid = ls
        .map(|s| s.beacon_grid.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cfg.grid.trim().to_owned());

    let my_op = cfg.qsl_operator.trim().to_owned();
    let my_qth = cfg.qsl_qth.trim().to_owned();
    let my_url = cfg.qsl_url.trim().to_owned();

    let connected_peer = ls
        .and_then(|s| s.peer.as_deref())
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty());

    let explicit_peer = peer_override
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty());

    let mut target_peer = explicit_peer.or_else(|| connected_peer.clone());
    let mut heard_match = target_peer
        .as_deref()
        .and_then(|p| state.heard.get(p));

    if target_peer.is_none() {
        if let Some(latest) = state.heard.values().max_by_key(|h| h.last_seen) {
            target_peer = Some(latest.callsign.clone());
            heard_match = Some(latest);
        }
    }

    let using_connected = ls
        .map(|s| {
            s.state == "CONNECTED"
                && connected_peer.is_some()
                && target_peer == connected_peer
        })
        .unwrap_or(false);

    let peer_call = target_peer.clone().unwrap_or_else(|| "(NO PEER)".into());
    let peer_grid = heard_match
        .map(|h| h.grid.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "---".into());

    let now = Utc::now();
    let date_utc = now.format("%Y-%m-%d").to_string();
    let time_utc = now.format("%H:%M UTC").to_string();
    let datetime_utc = now.format("%Y-%m-%d %H:%MZ").to_string();

    let dial_hz = ls
        .and_then(|s| s.dial_freq_hz)
        .or_else(|| (cfg.manual_freq_hz > 0.0).then_some(cfg.manual_freq_hz));
    let carrier_hz = if using_connected {
        ls.map(|s| s.session_carrier_hz)
    } else {
        heard_match
            .map(|h| h.carrier_hz)
            .or(Some(state.active_slot_hz))
    };
    let rf_hz = if using_connected {
        dial_hz.map(|d| d + carrier_hz.unwrap_or(0.0) as f64)
    } else {
        heard_match
            .and_then(|h| h.rf_freq_hz)
            .or_else(|| dial_hz.map(|d| d + carrier_hz.unwrap_or(0.0) as f64))
    };

    let band = rf_hz
        .or(dial_hz)
        .map(freq_to_band)
        .filter(|b| !b.is_empty())
        .unwrap_or("---")
        .to_owned();
    let freq_mhz = rf_hz
        .map(|f| format!("{:.6}", f / 1e6))
        .unwrap_or_else(|| "---".into());
    let dial_mhz = dial_hz
        .map(|f| format!("{:.6}", f / 1e6))
        .unwrap_or_else(|| "---".into());
    let carrier_str = carrier_hz
        .map(|c| format!("{c:.0}"))
        .unwrap_or_else(|| "---".into());
    let rf_freq_line = match (rf_hz, dial_hz, carrier_hz) {
        (Some(rf), Some(dial), Some(c)) if (rf - dial).abs() > 1.0 => {
            format!("{:.6} MHz USB-D (Dial {:.6} + {:.0} Hz)", rf / 1e6, dial / 1e6, c)
        }
        (Some(rf), _, _) => format!("{:.6} MHz USB-D", rf / 1e6),
        _ => "(CAT freq unavailable)".into(),
    };

    let gear = if using_connected {
        ls.map(|s| s.tx_gear.trim().to_ascii_uppercase())
            .unwrap_or_default()
    } else {
        heard_match
            .map(|h| h.gear.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
            .or_else(|| ls.map(|s| s.tx_gear.trim().to_ascii_uppercase()))
            .unwrap_or_else(|| cfg.initial_gear.trim().to_ascii_uppercase())
    };
    let gmeta = gear_meta(&gear);
    let is_narrow = ls.map(|s| s.narrow_only).unwrap_or(cfg.narrow_only)
        || gmeta.map(|m| m.2).unwrap_or(false);
    let submode = if is_narrow { "OHF500" } else { "OHF2800" };
    let mode_lbl = if is_narrow {
        "OHF500 (500 Hz Narrow)"
    } else {
        "OHF2800 (2.8 kHz Wide)"
    };
    let gear_bps = if using_connected {
        ls.map(|s| s.tx_bps).or_else(|| gmeta.map(|m| m.0))
    } else {
        gmeta.map(|m| m.0).or_else(|| ls.map(|s| s.tx_bps))
    };
    let gear_mod = gmeta.map(|m| m.1).unwrap_or("");
    let gear_full = match (gear.is_empty(), gear_bps, gear_mod.is_empty()) {
        (false, Some(bps), false) => format!("{gear} ({bps} bps, {gear_mod})"),
        (false, Some(bps), true) => format!("{gear} ({bps} bps)"),
        (false, None, _) => gear.clone(),
        _ => "---".into(),
    };

    let (rx_snr, rx_evm, rx_cfo, multipath, coherence, source_note) = if using_connected {
        let s = ls.unwrap();
        (
            s.rx_snr_db,
            s.rx_evm_db,
            Some(s.rx_cfo_hz),
            Some(s.delay_spread_ms),
            Some(s.doppler_coherence),
            "live connected session via ohf-daemon",
        )
    } else if let Some(h) = heard_match {
        (
            Some(h.snr_db),
            Some(h.evm_db),
            None,
            None,
            None,
            "heard-list telemetry via ohf-daemon",
        )
    } else if ls.is_some() {
        (
            None,
            None,
            None,
            None,
            None,
            "live daemon status (no peer yet)",
        )
    } else {
        (None, None, None, None, None, "offline preview")
    };

    let snr_db_str = rx_snr
        .map(|v| format!("{v:+5.1} dB"))
        .unwrap_or_else(|| "  --- dB".into());
    let bar = snr_bar(rx_snr);
    let snr_full = format!("{snr_db_str}  {bar}");
    let evm_db_str = rx_evm
        .map(|v| format!("{v:+5.1} dB"))
        .unwrap_or_else(|| "  --- dB".into());
    let cfo_str = rx_cfo
        .map(|v| format!("{v:+5.1} Hz"))
        .unwrap_or_else(|| " --- Hz".into());
    let mp_str = multipath
        .map(|v| format!("{v:4.2} ms"))
        .unwrap_or_else(|| " --- ms".into());
    let coh_str = coherence
        .map(|v| format!("{v:4.2}"))
        .unwrap_or_else(|| " ---".into());

    let tx_check = ls
        .and_then(|s| {
            let tc = &s.tx_check;
            tc.best_evm_db.map(|evm| {
                let who = tc
                    .best_peer
                    .as_deref()
                    .filter(|p| !p.is_empty())
                    .unwrap_or("Peer");
                let g_part = tc
                    .best_gear
                    .as_deref()
                    .filter(|g| !g.is_empty())
                    .map(|g| format!(" on {g}"))
                    .unwrap_or_default();
                let verdict = if tc.state == "confirmed" {
                    "Clean <2.8 kHz!"
                } else {
                    "Checking"
                };
                format!("{who} measured {evm:+.1} dB EVM{g_part} ({verdict})")
            })
        })
        .unwrap_or_else(|| "Pending peer SACK EVM report".into());

    let (frames_tx, frames_rx, harq_tx, harq_rx, session_id, session_line) = if using_connected {
        let s = ls.unwrap();
        let sid_part = if s.session_id > 0 {
            format!(" | SID #{}", s.session_id)
        } else {
            String::new()
        };
        (
            s.frames_tx.to_string(),
            s.frames_rx.to_string(),
            s.harq_repairs_tx.to_string(),
            s.harq_repairs_rx.to_string(),
            s.session_id.to_string(),
            format!(
                "TX {} / RX {} frames | HARQ repairs: TX {} / RX {}{sid_part}",
                s.frames_tx, s.frames_rx, s.harq_repairs_tx, s.harq_repairs_rx
            ),
        )
    } else {
        (
            "0".into(),
            "0".into(),
            "0".into(),
            "0".into(),
            "0".into(),
            "Datagram / preview snapshot (no active ARQ session)".into(),
        )
    };

    let pwr = if !cfg.qsl_pwr.trim().is_empty() {
        cfg.qsl_pwr.trim().to_owned()
    } else {
        dbm_to_watts_str(cfg.pwr_dbm)
    };
    let rig = cfg.qsl_rig.trim().to_owned();
    let ant = cfg.qsl_ant.trim().to_owned();
    let mut stn_parts = Vec::new();
    if !rig.is_empty() {
        stn_parts.push(rig.as_str());
    }
    if !pwr.is_empty() {
        stn_parts.push(pwr.as_str());
    }
    if !ant.is_empty() {
        stn_parts.push(ant.as_str());
    }
    let my_stn = if stn_parts.is_empty() {
        "open-hf-2800 HF Digital Station".into()
    } else {
        stn_parts.join("  |  ")
    };

    let prefix = cfg.qsl_card_prefix.trim();
    let card_id = if prefix.is_empty() {
        format!("{:03}", cfg.qsl_card_counter.max(1))
    } else {
        format!("{prefix}-{:03}", cfg.qsl_card_counter.max(1))
    };

    let art = render_callsign_art(&my_call);
    let header = build_header_panel(&my_call, &my_qth, &my_grid, &my_op, &my_url);

    vars.insert("MY_CALL".into(), my_call);
    vars.insert("MY_OP".into(), my_op);
    vars.insert("MY_QTH".into(), my_qth);
    vars.insert("MY_GRID".into(), my_grid);
    vars.insert("MY_URL".into(), my_url);
    vars.insert("RIG".into(), rig);
    vars.insert("PWR".into(), pwr);
    vars.insert("ANT".into(), ant);
    vars.insert("MY_STN".into(), my_stn);
    for (i, row) in art.iter().enumerate() {
        vars.insert(format!("MY_CALL_ART_{}", i + 1), row.clone());
    }
    for (i, row) in header.iter().enumerate() {
        vars.insert(format!("MY_HEADER_{i}"), row.clone());
    }

    vars.insert("PEER_CALL".into(), peer_call);
    vars.insert("PEER_GRID".into(), peer_grid);
    vars.insert("CARD_ID".into(), card_id);
    vars.insert("DATE_UTC".into(), date_utc);
    vars.insert("TIME_UTC".into(), time_utc);
    vars.insert("DATETIME_UTC".into(), datetime_utc);
    vars.insert("BAND".into(), band);
    vars.insert("FREQ_MHZ".into(), freq_mhz);
    vars.insert("DIAL_MHZ".into(), dial_mhz);
    vars.insert("CARRIER_HZ".into(), carrier_str);
    vars.insert("RF_FREQ_LINE".into(), rf_freq_line);
    vars.insert("MODE".into(), mode_lbl.into());
    vars.insert("SUBMODE".into(), submode.into());
    vars.insert("GEAR".into(), if gear.is_empty() { "---".into() } else { gear });
    vars.insert(
        "GEAR_BPS".into(),
        gear_bps.map(|b| b.to_string()).unwrap_or_else(|| "---".into()),
    );
    vars.insert(
        "GEAR_MOD".into(),
        if gear_mod.is_empty() {
            "---".into()
        } else {
            gear_mod.into()
        },
    );
    vars.insert("GEAR_FULL".into(), gear_full);

    vars.insert("SNR_DB".into(), snr_db_str);
    vars.insert("SNR_BAR".into(), bar);
    vars.insert("SNR_FULL".into(), snr_full);
    vars.insert("EVM_DB".into(), evm_db_str);
    vars.insert("CFO_HZ".into(), cfo_str);
    vars.insert("MULTIPATH_MS".into(), mp_str);
    vars.insert("COHERENCE".into(), coh_str);
    vars.insert("TX_CHECK".into(), tx_check);
    vars.insert("FRAMES_TX".into(), frames_tx);
    vars.insert("FRAMES_RX".into(), frames_rx);
    vars.insert("HARQ_TX".into(), harq_tx);
    vars.insert("HARQ_RX".into(), harq_rx);
    vars.insert("SESSION_ID".into(), session_id);
    vars.insert("SESSION_LINE".into(), session_line);
    vars.insert("SOURCE_NOTE".into(), source_note.into());

    vars.insert("REMARKS".into(), cfg.qsl_remarks.trim().to_owned());
    vars.insert(
        "PSE_QSL".into(),
        if cfg.qsl_tnx { "[ ]".into() } else { "[X]".into() },
    );
    vars.insert(
        "TNX_QSL".into(),
        if cfg.qsl_tnx { "[X]".into() } else { "[ ]".into() },
    );

    vars
}

fn format_aligned(val: &str, align: char, width: usize) -> String {
    let chars: Vec<char> = val.chars().collect();
    let fitted: String = if chars.len() > width {
        if width >= 3 {
            let mut s: String = chars[..width - 2].iter().collect();
            s.push_str("..");
            s
        } else {
            chars[..width].iter().collect()
        }
    } else {
        val.to_owned()
    };
    let len = fitted.chars().count();
    let pad = width.saturating_sub(len);
    match align {
        '>' => format!("{}{fitted}", " ".repeat(pad)),
        '^' => {
            let left = pad / 2;
            let right = pad - left;
            format!("{}{fitted}{}", " ".repeat(left), " ".repeat(right))
        }
        _ => format!("{fitted}{}", " ".repeat(pad)),
    }
}

/// Render a template string substituting `{{TAG}}` and `{{TAG:[<|>|^]width}}` placeholders.
pub fn render_qsl_template(template: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(template.len() + 256);
    let mut rest = template;

    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        let Some(end) = after_open.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let token = &after_open[..end];
        rest = &after_open[end + 2..];

        let (raw_key, spec) = match token.split_once(':') {
            Some((k, s)) => (k.trim(), Some(s.trim())),
            None => (token.trim(), None),
        };
        let key = raw_key.to_ascii_uppercase();
        if let Some(val) = vars.get(&key) {
            if let Some(sp) = spec {
                let (align, num_s) = if let Some(r) = sp.strip_prefix('<') {
                    ('<', r)
                } else if let Some(r) = sp.strip_prefix('>') {
                    ('>', r)
                } else if let Some(r) = sp.strip_prefix('^') {
                    ('^', r)
                } else {
                    ('<', sp)
                };
                if let Ok(width) = num_s.parse::<usize>() {
                    out.push_str(&format_aligned(val, align, width));
                } else {
                    out.push_str(val);
                }
            } else {
                out.push_str(val);
            }
        } else {
            // Preserve unknown tag verbatim so typos are visible in preview
            out.push_str("{{");
            out.push_str(token);
            out.push_str("}}");
        }
    }
    out.push_str(rest);
    out
}

fn safe_slug(s: &str) -> String {
    let cleaned: String = s
        .trim()
        .to_ascii_uppercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "QSO".into()
    } else {
        trimmed.to_owned()
    }
}

/// Render the currently selected QSL template against `AppState` and return metrics + suggested filename.
pub fn render_qsl_for_state(
    state: &AppState,
    template_filename: &str,
    peer_override: Option<&str>,
) -> QslRenderResult {
    let dir = Path::new(&state.config.qsl_templates_dir);
    let _ = ensure_qsl_templates_seeded(dir);
    let tmpl = load_qsl_template_text(dir, template_filename);
    let vars = build_qsl_context(state, peer_override);
    let text = render_qsl_template(&tmpl, &vars);

    let my_slug = safe_slug(vars.get("MY_CALL").map(|s| s.as_str()).unwrap_or("OHF"));
    let peer_slug = safe_slug(vars.get("PEER_CALL").map(|s| s.as_str()).unwrap_or("QSO"));
    let ts = Utc::now().format("%Y%m%d_%H%MZ");
    let filename = format!("QSL_{my_slug}_to_{peer_slug}_{ts}.txt");

    let lines = text.lines().count();
    let max_cols = text.lines().map(|l| l.chars().count()).max().unwrap_or(0);
    let non_ascii_chars = text
        .chars()
        .filter(|&c| c != '\n' && c != '\r' && !c.is_ascii())
        .count();

    QslRenderResult {
        bytes_raw: text.len(),
        text,
        filename,
        lines,
        max_cols,
        non_ascii_chars,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ClientConfig;
    use ohf_proto::{LinkStatus, TxCheckStatus};

    fn sample_state(callsign: &str) -> AppState {
        let cfg = ClientConfig {
            callsign: callsign.into(),
            grid: "CN85kc".into(),
            qsl_operator: "JASON".into(),
            qsl_qth: "AMITY, OR".into(),
            qsl_url: "nt7s.com".into(),
            qsl_rig: "IC-7300".into(),
            qsl_pwr: "45 W".into(),
            qsl_ant: "40/20m Dipole".into(),
            qsl_remarks: "Thanks for beta testing open-hf-2800! 73!".into(),
            ..Default::default()
        };
        let mut st = AppState::new(cfg, None);
        st.link_status = Some(LinkStatus {
            callsign: callsign.into(),
            state: "CONNECTED".into(),
            peer: Some("W7AW".into()),
            session_id: 42,
            last_disconnect_reason: None,
            tx_gear: "G4".into(),
            tx_bps: 5400,
            narrow_only: false,
            narrow_locked: false,
            unattended: false,
            regulatory_blocks: 0,
            channel_busy: false,
            ignore_busy: false,
            session_carrier_hz: 1500.0,
            narrow_slots_hz: vec![],
            monitor_dgrams: true,
            dial_freq_hz: Some(14_115_000.0),
            cat_live: None,
            cat_rig_model: None,
            cat_rig_name: None,
        tx_waiting_busy: false,
        tx_waiting_desc: None,
        tx_waiting_sec: None,
        tx_hold: false,
        tx_expire_sec: None,
        busy_sensitivity: None,
        busy_threshold_offset_db: None,
        tx_pending: Vec::new(),
        tx_history: Vec::new(),
            rx_snr_db: Some(18.4),
            rx_evm_db: Some(-28.6),
            tx_check: TxCheckStatus {
                state: "confirmed".into(),
                reports: 3,
                best_evm_db: Some(-29.1),
                best_peer: Some("W7AW".into()),
                best_gear: Some("G4".into()),
                best_utc: None,
                hint: None,
            },
            rx_cfo_hz: 1.2,
            hum_freq_hz: 0.0,
            delay_spread_ms: 0.42,
            doppler_coherence: 0.97,
            tx_queue_bytes: 0,
            pending_dgrams: 0,
            pending_beacons: 0,
            heard_count: 1,
            in_flight_seq: None,
            in_flight_rv: None,
            frames_tx: 14,
            frames_rx: 12,
            harq_repairs_tx: 1,
            harq_repairs_rx: 0,
            bytes_tx_app: 0,
            bytes_rx_app: 0,
            bytes_tx_wire: 0,
            stream_tx_acked: Default::default(),
            stream_tx_queued: Default::default(),
            stream_tx_unacked: Default::default(),
            capabilities: vec![],
            peer_capabilities: vec![],
            beacon_enabled: false,
            beacon_grid: "CN85kc".into(),
            beacon_interval_sec: 0.0,
            id_count: 1,
            id_due_in_sec: 540.0,
            cw_id_enabled: true,
            cw_id_tx_count: 0,
            calibrating_tx: false,
            tx_gain: Some(0.5),
            rx_audio_drops: 0,
            rx_queue_depth: 0,
            rx_scans_shed: 0,
            rx_scans_shed_recent: 0,
            rx_channel_seq: 0,
            rx_doppler_hz: 0.0,
            rx_blanked_frac: 0.0,
            rx_h_profile_db: vec![],
            rx_h_profile_wide: false,
            peer_report_seq: 0,
            peer_rx_snr_db: None,
            peer_rx_evm_db: None,
            peer_tx_gear: None,
            profile_id: "us-fcc".into(),
            profile_name: "United States (FCC Part 97)".into(),
            enforce_bandplan: false,
            bandplan_advisory: None,
            nav_remaining_sec: 0.0,
            nav_source: None,
            csma_backoff_sec: 0.0,
            accept_inbound_connects: true,
            joined_talkgroups: vec![],
            relay_enabled: false,
            relay_tx_count: 0,
            qsy_state: "idle".into(),
            qsy_qid: None,
            qsy_target_hz: None,
            qsy_old_hz: None,
            qsy_remaining_sec: 0.0,
            qsy_cross_band: false,
            qsy_reason: None,
            qsy_advisory: None,
            qsy_auto_same_band: true,
            qsy_auto_bands: vec![],
            pskreporter_active: None,
            ohfd_enabled: None,
            ohfd_center_hz: None,
            ohfd_rx_count: 0,
            ohfd_tx_count: 0,
            ohfd_tx_active: false,
            ohfd_tx_backoff_supported: false,
            ohfd_last_scan_ms: None,
            ohfd_last_error: None,
            ohfd_log_path: None,
            igate_active: None,
            igate_aprs_sent: 0,
            igate_sondehub_sent: 0,
            igate_psk_forwarded: 0,
            igate_last_error: None,
            igate_aprs_passcode_set: None,
        });
        st
    }

    #[test]
    fn default_template_renders_exact_78_cols_for_any_callsign() {
        for cs in ["NT7S", "K7ABC", "W7/NT7S-10"] {
            let st = sample_state(cs);
            let vars = build_qsl_context(&st, None);
            let rendered = render_qsl_template(DEFAULT_QSL_TEMPLATE, &vars);
            for (idx, line) in rendered.lines().enumerate() {
                assert_eq!(
                    line.chars().count(),
                    78,
                    "call={cs} line {} had len {}: {line:?}",
                    idx + 1,
                    line.chars().count()
                );
                assert!(line.is_ascii(), "line {} had non-ASCII: {line:?}", idx + 1);
            }
            assert!(rendered.contains("W7AW"));
            assert!(rendered.contains("14.116500 MHz"));
            assert!(rendered.contains("+18.4 dB"));
            assert!(rendered.contains("-29.1 dB EVM"));
        }
    }

    #[test]
    fn template_alignment_truncation_and_unknown_tags() {
        let mut vars = BTreeMap::new();
        vars.insert("A".into(), "NT7S".into());
        vars.insert("LONG".into(), "ABCDEFGHIJKLMNOP".into());
        let out = render_qsl_template(
            "|{{A:8}}|{{A:>8}}|{{A:^8}}|{{LONG:6}}|{{UNKNOWN}}|",
            &vars,
        );
        assert_eq!(out, "|NT7S    |    NT7S|  NT7S  |ABCD..|{{UNKNOWN}}|");
    }

    #[test]
    fn template_seeding_listing_and_import_work() {
        let tmp = std::env::temp_dir().join("ohf_qsl_tmpl_test");
        let _ = fs::remove_dir_all(&tmp);
        let tdir = tmp.join("qsl_templates");
        ensure_qsl_templates_seeded(&tdir).unwrap();
        assert!(tdir.join(DEFAULT_TEMPLATE_FILENAME).is_file());
        assert!(tdir.join(AGENT_INSTRUCTIONS_FILENAME).is_file());

        let custom_src = tmp.join("my cool card.txt");
        fs::write(&custom_src, "73 DE {{MY_CALL}} TO {{PEER_CALL}}\n").unwrap();
        let imported = import_qsl_template(&custom_src, &tdir).unwrap();
        assert_eq!(imported.filename, "my_cool_card.txt");

        let list = list_qsl_templates(&tdir);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].filename, DEFAULT_TEMPLATE_FILENAME);
        assert_eq!(list[1].filename, "my_cool_card.txt");

        let _ = fs::remove_dir_all(&tmp);
    }
}
