//! Dual-station `ohf_session_*.jsonl` parser, UTC burst aligner, and on-air QSO grader.
//!
//! Compatible with logs produced by both Rust `ohf-modemd` / `ohf-l2` and Python `ohf-daemon`
//! (both v0.4.x legacy logs and v0.5.0 P0 logs with `h_profile_db`/`doppler_hz`/`blanked_frac`).

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use chrono::{DateTime, Datelike, Utc};
use ohf_phy::doppler_hz_from_coherence;
use ohf_proto::GearId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::capacity::{
    build_scorecard, evaluate_genie_ceilings, gear_phy_bps, ohf_ppv_ceiling_bps,
    shannon_from_h_profile_db, QsoScorecard, ScorecardInputs, REF_NOISE_BW_HZ,
};
use crate::prop::{
    predict_propagation_envelope, run_optional_voacapl, NoiseEnvironment, PropagationEnvelope,
    PropagationQuery, SpaceWeatherSnapshot, VoacapClimatology,
};

/// Operator-supplied (optional) QSO metadata TOML for propagation climatology comparison.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QsoMetadata {
    pub grid_a: String,
    pub grid_b: String,
    pub freq_mhz: f64,
    pub tx_power_a_w: f64,
    pub tx_power_b_w: f64,
    #[serde(default)]
    pub ant_gain_a_dbi: f64,
    #[serde(default)]
    pub ant_gain_b_dbi: f64,
    #[serde(default = "default_env")]
    pub rx_noise_env: String,
    #[serde(default)]
    pub utc_hour: Option<f64>,
    #[serde(default)]
    pub ptt_turnaround_sec: Option<f64>,
    #[serde(default)]
    pub payload_bytes: Option<usize>,
}

fn default_env() -> String {
    "residential".to_owned()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedTxEvent {
    pub ts_sec: f64,
    pub ftype: String,
    pub seq: u16,
    pub gear: String,
    pub rv: u8,
    pub wire_bytes: usize,
    pub dur_sec: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedRxEvent {
    pub ts_sec: f64,
    pub hdr_ok: bool,
    pub pay_ok: bool,
    pub ftype: String,
    pub src: String,
    pub dst: String,
    pub gear: String,
    pub seq: u16,
    pub rv: u8,
    pub harq_rvs: usize,
    pub payload_bytes: usize,
    pub snr_db: f64,
    pub evm_db: Option<f64>,
    pub delay_spread_ms: f64,
    pub coherence: f64,
    pub doppler_hz: f64,
    pub blanked_frac: f64,
    pub h_profile_db: Vec<f32>,
}

#[derive(Debug, Clone)]
pub struct ParsedSessionLog {
    pub callsign: String,
    pub dial_freq_hz: Option<f64>,
    pub narrow_only: bool,
    pub tx_events: Vec<ParsedTxEvent>,
    pub rx_events: Vec<ParsedRxEvent>,
    pub cw_id_sec: f64,
    pub start_utc_hour: Option<f64>,
    /// UTC `(year, month)` of the first timestamped event (selects the VOACAP month).
    pub start_utc_year_month: Option<(i32, u32)>,
}

/// Optional station/rig hints automatically extracted from `report.json` inside an `ohf-report-*.zip` bundle.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BundleReportHints {
    pub source_entry: String,
    pub callsign: Option<String>,
    pub grid: Option<String>,
    pub rig_model: Option<String>,
    pub band_power: Option<String>,
    pub narrow_only: Option<bool>,
}

/// Combined on-air QSO grade + optional propagation & VOACAP cross-check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OnAirGradeReport {
    pub scorecard: QsoScorecard,
    pub propagation: Option<PropagationEnvelope>,
    pub voacap: Option<VoacapClimatology>,
    pub snr_vs_prop_median_db: Option<f64>,
}

/// Parse an RFC 3339 timestamp into `(unix_sec, utc_hour, (utc_year, utc_month))`.
fn parse_ts_unix_sec(ts_str: &str) -> Option<(f64, f64, (i32, u32))> {
    let dt = DateTime::parse_from_rfc3339(ts_str).ok()?;
    let sec = dt.timestamp() as f64 + (dt.timestamp_subsec_nanos() as f64) * 1e-9;
    let utc_hour = ((dt.timestamp().rem_euclid(86_400)) as f64) / 3600.0;
    let utc = dt.with_timezone(&Utc);
    Some((sec, utc_hour, (utc.year(), utc.month())))
}

fn parse_gear_str(s: &str) -> Option<GearId> {
    match s.trim().to_ascii_uppercase().as_str() {
        "G0" => Some(GearId::G0),
        "G1" => Some(GearId::G1),
        "G2" => Some(GearId::G2),
        "G3" => Some(GearId::G3),
        "G4" => Some(GearId::G4),
        "G5" => Some(GearId::G5),
        "G6" => Some(GearId::G6),
        "G7" => Some(GearId::G7),
        "N1" => Some(GearId::N1),
        "N2" => Some(GearId::N2),
        "N3" => Some(GearId::N3),
        _ => None,
    }
}

/// Largest decompressed session log read from an `ohf-report-*.zip` bundle.
pub const MAX_BUNDLE_JSONL_BYTES: u64 = 256 * 1024 * 1024;
/// Largest decompressed `report.json` read from an `ohf-report-*.zip` bundle.
const MAX_BUNDLE_REPORT_JSON_BYTES: u64 = 4 * 1024 * 1024;

/// Read at most `cap` decompressed bytes of UTF-8 text, failing (instead of allocating without
/// bound) when the entry is larger. Bundles are operator-supplied files, so a zip entry's
/// declared size cannot be trusted.
fn read_text_capped<R: Read>(r: R, cap: u64, what: &str) -> Result<String, String> {
    let mut buf = Vec::new();
    r.take(cap + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {what}: {e}"))?;
    if buf.len() as u64 > cap {
        return Err(format!("{what} exceeds the {cap}-byte limit for bundle entries"));
    }
    String::from_utf8(buf).map_err(|e| format!("read {what}: {e}"))
}

/// Load either a raw `ohf_session_*.jsonl` file or an `ohf-report-*.zip` diagnostics bundle.
///
/// When given a `.zip` bundle exported by `ohf-app`, extracts the newest `logs/*.jsonl` (or any
/// `*.jsonl`) session log and parses `report.json` for station/grid hints. Decompressed entries
/// are capped ([`MAX_BUNDLE_JSONL_BYTES`]) so a malformed or hostile bundle cannot exhaust memory.
pub fn load_session_input(
    path: &Path,
) -> Result<(ParsedSessionLog, Option<BundleReportHints>), String> {
    load_session_input_capped(path, MAX_BUNDLE_JSONL_BYTES)
}

fn load_session_input_capped(
    path: &Path,
    max_jsonl_bytes: u64,
) -> Result<(ParsedSessionLog, Option<BundleReportHints>), String> {
    let is_zip = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    if !is_zip {
        let txt = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        return Ok((parse_session_jsonl_str(&txt)?, None));
    }

    let file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("read zip {}: {e}", path.display()))?;

    let mut jsonl_names: Vec<String> = Vec::new();
    let mut has_report_json = false;
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| format!("zip entry #{i} in {}: {e}", path.display()))?;
        let name = entry.name().to_owned();
        if name == "report.json" {
            has_report_json = true;
        } else if name.to_ascii_lowercase().ends_with(".jsonl") && entry.size() > 0 {
            jsonl_names.push(name);
        }
    }
    if jsonl_names.is_empty() {
        return Err(format!(
            "no non-empty .jsonl session log found inside {}",
            path.display()
        ));
    }
    // Prefer `logs/*.jsonl`, and sort descending so newest UTC filename (`YYYYMMDD_HHMMSSZ`) wins.
    jsonl_names.sort_by(|a, b| {
        let a_logs = a.starts_with("logs/");
        let b_logs = b.starts_with("logs/");
        b_logs.cmp(&a_logs).then_with(|| b.cmp(a))
    });
    let chosen_name = jsonl_names[0].clone();

    let jsonl_txt = {
        let entry = archive
            .by_name(&chosen_name)
            .map_err(|e| format!("extract {chosen_name} from {}: {e}", path.display()))?;
        read_text_capped(
            entry,
            max_jsonl_bytes,
            &format!("{chosen_name} from {}", path.display()),
        )?
    };

    let mut hints = BundleReportHints {
        source_entry: chosen_name,
        ..Default::default()
    };
    if has_report_json {
        if let Ok(rentry) = archive.by_name("report.json") {
            if let Ok(rtxt) = read_text_capped(rentry, MAX_BUNDLE_REPORT_JSON_BYTES, "report.json") {
                if let Ok(v) = serde_json::from_str::<Value>(&rtxt) {
                    hints.rig_model = v
                        .get("rig_model")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| {
                            v.get("cat_rig_name")
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                        })
                        .or_else(|| {
                            v.get("link_status")
                                .and_then(|ls| ls.get("cat_rig_name"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                        })
                        .map(|s| s.trim().to_owned());
                    hints.band_power = v
                        .get("band_power")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(ToOwned::to_owned);
                    if let Some(st) = v.get("station") {
                        hints.callsign = st
                            .get("callsign")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .map(ToOwned::to_owned);
                        hints.grid = st
                            .get("grid")
                            .and_then(Value::as_str)
                            .filter(|s| s.trim().len() >= 4)
                            .map(|s| s.trim().to_owned());
                        hints.narrow_only = st.get("narrow_only").and_then(Value::as_bool);
                    }
                }
            }
        }
    }

    let mut parsed = parse_session_jsonl_str(&jsonl_txt)?;
    if parsed.callsign.is_empty() {
        if let Some(cs) = &hints.callsign {
            parsed.callsign = cs.clone();
        }
    }
    if let Some(n) = hints.narrow_only {
        parsed.narrow_only = parsed.narrow_only || n;
    }
    Ok((parsed, Some(hints)))
}

/// Synthesize default `QsoMetadata` when operator `--meta` is omitted but paired `ohf-report-*.zip`
/// bundles supply both stations' Maidenhead grids and a dial frequency.
pub fn synthesize_metadata_from_hints(
    log_a: &ParsedSessionLog,
    hints_a: Option<&BundleReportHints>,
    log_b: Option<&ParsedSessionLog>,
    hints_b: Option<&BundleReportHints>,
) -> Option<QsoMetadata> {
    let grid_a = hints_a?.grid.clone()?;
    let grid_b = hints_b?.grid.clone()?;
    let freq_hz = log_a
        .dial_freq_hz
        .or_else(|| log_b.and_then(|b| b.dial_freq_hz))?;
    if freq_hz <= 0.0 {
        return None;
    }
    Some(QsoMetadata {
        grid_a,
        grid_b,
        freq_mhz: freq_hz / 1e6,
        tx_power_a_w: 100.0,
        tx_power_b_w: 100.0,
        ant_gain_a_dbi: 0.0,
        ant_gain_b_dbi: 0.0,
        rx_noise_env: "rural".to_owned(),
        utc_hour: log_a
            .start_utc_hour
            .or_else(|| log_b.and_then(|b| b.start_utc_hour)),
        ptt_turnaround_sec: Some(0.30),
        payload_bytes: None,
    })
}

pub fn load_session_jsonl(path: &Path) -> Result<ParsedSessionLog, String> {
    Ok(load_session_input(path)?.0)
}

pub fn parse_session_jsonl_str(txt: &str) -> Result<ParsedSessionLog, String> {
    let mut callsign = String::new();
    let mut dial_freq_hz = None;
    let mut narrow_only = false;
    let mut tx_events = Vec::new();
    let mut rx_events = Vec::new();
    let mut cw_id_sec = 0.0f64;
    let mut start_utc_hour = None;
    let mut start_utc_year_month = None;
    let mut t0_unix: Option<f64> = None;

    for line in txt.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(obj) = v.as_object() else {
            continue;
        };
        let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
        let ts_pair = obj
            .get("ts_utc")
            .and_then(Value::as_str)
            .and_then(parse_ts_unix_sec);
        let ts_sec = match ts_pair {
            Some((u, hr, ym)) => {
                if start_utc_hour.is_none() {
                    start_utc_hour = Some(hr);
                    start_utc_year_month = Some(ym);
                }
                let base = *t0_unix.get_or_insert(u);
                (u - base).max(0.0)
            }
            None => 0.0,
        };

        match kind {
            "startup" => {
                if let Some(cs) = obj.get("callsign").and_then(Value::as_str) {
                    callsign = cs.to_owned();
                }
                if let Some(n) = obj.get("narrow_only").and_then(Value::as_bool) {
                    narrow_only = n;
                }
                if let Some(f) = obj.get("dial_freq_hz").and_then(Value::as_f64) {
                    dial_freq_hz = Some(f);
                }
            }
            "qsy" => {
                if let Some(f) = obj.get("freq_hz").and_then(Value::as_f64) {
                    dial_freq_hz = Some(f);
                }
            }
            "cw_id_tx" => {
                cw_id_sec += obj.get("duration_sec").and_then(Value::as_f64).unwrap_or(0.0);
            }
            "tx" => {
                tx_events.push(ParsedTxEvent {
                    ts_sec,
                    ftype: obj
                        .get("ftype")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    seq: obj.get("seq").and_then(Value::as_u64).unwrap_or(0) as u16,
                    gear: obj
                        .get("gear")
                        .and_then(Value::as_str)
                        .unwrap_or("G2")
                        .to_owned(),
                    rv: obj.get("rv").and_then(Value::as_u64).unwrap_or(0) as u8,
                    wire_bytes: obj.get("wire_bytes").and_then(Value::as_u64).unwrap_or(0) as usize,
                    dur_sec: obj.get("dur_sec").and_then(Value::as_f64).unwrap_or(0.0),
                });
            }
            "rx" => {
                let hdr_ok = obj.get("hdr_ok").and_then(Value::as_bool).unwrap_or(false);
                let pay_ok = obj.get("pay_ok").and_then(Value::as_bool).unwrap_or(false);
                let gear = obj
                    .get("gear")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let coh = obj.get("coherence").and_then(Value::as_f64).unwrap_or(1.0);
                let is_narrow = parse_gear_str(&gear).is_some_and(|g| g.is_narrow());
                let blk_dur = if is_narrow { 0.100 } else { 128.0 / 2400.0 };
                let doppler_hz = obj
                    .get("doppler_hz")
                    .and_then(Value::as_f64)
                    .unwrap_or_else(|| doppler_hz_from_coherence(coh, blk_dur));
                let h_profile_db: Vec<f32> = obj
                    .get("h_profile_db")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_f64)
                            .map(|x| x as f32)
                            .collect()
                    })
                    .unwrap_or_default();

                rx_events.push(ParsedRxEvent {
                    ts_sec,
                    hdr_ok,
                    pay_ok,
                    ftype: obj
                        .get("ftype")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    src: obj
                        .get("src")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    dst: obj
                        .get("dst")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    gear,
                    seq: obj.get("seq").and_then(Value::as_u64).unwrap_or(0) as u16,
                    rv: obj.get("rv").and_then(Value::as_u64).unwrap_or(0) as u8,
                    harq_rvs: obj.get("harq_rvs").and_then(Value::as_u64).unwrap_or(1) as usize,
                    payload_bytes: obj
                        .get("payload_bytes")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize,
                    snr_db: obj.get("snr_db").and_then(Value::as_f64).unwrap_or(0.0),
                    evm_db: obj
                        .get("evm_db")
                        .and_then(Value::as_f64)
                        .filter(|&e| e < -0.1),
                    delay_spread_ms: obj
                        .get("delay_spread_ms")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                    coherence: coh,
                    doppler_hz,
                    blanked_frac: obj
                        .get("blanked_frac")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                    h_profile_db,
                });
            }
            _ => {}
        }
    }

    Ok(ParsedSessionLog {
        callsign,
        dial_freq_hz,
        narrow_only,
        tx_events,
        rx_events,
        cw_id_sec,
        start_utc_hour,
        start_utc_year_month,
    })
}

/// Frame types that carry forward (graded) data: file/stream bursts and unaddressed sounding
/// datagrams. Control frames (`SACK`, `CONNECT`, `CONN_ACK`, ...) are never graded as data.
fn is_data_bearing_ftype(ftype: &str) -> bool {
    matches!(ftype, "DATA" | "DATA_BURST" | "DATA_BURST_PARTIAL" | "DGRAM")
}

/// Grade a real on-air QSO from sender log A (`log_a`) and optional receiver log B (`log_b`).
///
/// If only one log is provided (`log_b = None`), it must be the *receiving* station's log: the
/// grade comes strictly from the data bursts it received. A sending station's own log only
/// holds the peer's `SACK`/control frames, so grading it would score the reverse control
/// channel as if it were the forward transfer; that (and a log with no received data bursts at
/// all) is refused with an `Err` explaining which log to pass.
pub fn grade_on_air_qso(
    name: &str,
    log_a: &ParsedSessionLog,
    log_b: Option<&ParsedSessionLog>,
    meta: Option<&QsoMetadata>,
    space_weather: Option<&SpaceWeatherSnapshot>,
    enable_voacap: bool,
) -> Result<OnAirGradeReport, String> {
    let rx_log = log_b.unwrap_or(log_a);
    let tx_log = log_a;

    // Identify data-bearing RX events on the receiver. Header-only bursts (payload CRC failed)
    // have no frame type and count as failed data bursts.
    let rx_cs = if rx_log.callsign.is_empty() { "this station" } else { rx_log.callsign.as_str() };
    let data_decoded = rx_log
        .rx_events
        .iter()
        .any(|r| r.hdr_ok && r.pay_ok && is_data_bearing_ftype(&r.ftype));
    let sacks_decoded = rx_log
        .rx_events
        .iter()
        .any(|r| r.pay_ok && r.ftype == "SACK");
    if !data_decoded && sacks_decoded {
        return Err(format!(
            "the receiving-side log ({rx_cs}) holds only SACK/control frames and no received data \
             bursts: it is the sending station's log. Pass the receiving station's log or \
             ohf-report bundle (as --log-b, or as --log-a when grading one log)"
        ));
    }
    let eval_rx: Vec<&ParsedRxEvent> = rx_log
        .rx_events
        .iter()
        .filter(|r| r.hdr_ok && (is_data_bearing_ftype(&r.ftype) || !r.pay_ok))
        .collect();
    if eval_rx.is_empty() {
        return Err(format!(
            "the receiving-side log ({rx_cs}) has no received data bursts to grade"
        ));
    }

    let narrow_only = rx_log.narrow_only
        || (!eval_rx.is_empty()
            && eval_rx
                .iter()
                .all(|r| parse_gear_str(&r.gear).is_some_and(|g| g.is_narrow())));

    let occ_bw_hz = if narrow_only { 400.0 } else { 2400.0 };
    let snr_ref_bw_hz = if narrow_only { 400.0 } else { REF_NOISE_BW_HZ };
    let turnaround = meta.and_then(|m| m.ptt_turnaround_sec).unwrap_or(0.30);
    let rev_ctrl = if narrow_only { GearId::N1 } else { GearId::G1 };

    let mut sh_sum = 0.0f64;
    let mut ppv_sum = 0.0f64;
    let mut g_phy_sum = 0.0f64;
    let mut g_l2_sum = 0.0f64;
    let mut snr_sum = 0.0f64;
    let mut tau_sum = 0.0f64;
    let mut dop_sum = 0.0f64;
    let mut evms = Vec::new();
    let mut gear_hist: BTreeMap<String, usize> = BTreeMap::new();
    let mut rv_hist: BTreeMap<u8, usize> = BTreeMap::new();
    let mut undergear_n = 0usize;
    let mut rx_ok_n = 0usize;
    let mut bytes_rx_wire = 0usize;

    for r in &eval_rx {
        let sh = shannon_from_h_profile_db(occ_bw_hz, r.snr_db, snr_ref_bw_hz, &r.h_profile_db);
        let h_lin: Vec<f64> = r
            .h_profile_db
            .iter()
            .map(|&d| 10.0_f64.powf((d as f64) / 10.0))
            .collect();
        let bw_shift = 10.0 * (snr_ref_bw_hz / occ_bw_hz).log10();
        let ppv = ohf_ppv_ceiling_bps(narrow_only, r.snr_db + bw_shift, &h_lin);
        let ge = evaluate_genie_ceilings(
            r.snr_db,
            r.evm_db,
            r.delay_spread_ms,
            r.doppler_hz,
            narrow_only,
            turnaround,
            0.015,
            rev_ctrl,
        );

        sh_sum += sh;
        ppv_sum += ppv;
        g_phy_sum += ge.genie_phy_bps;
        g_l2_sum += ge.genie_l2_bps;
        snr_sum += r.snr_db;
        tau_sum += r.delay_spread_ms;
        dop_sum += r.doppler_hz;
        if let Some(e) = r.evm_db {
            evms.push(e);
        }
        *gear_hist.entry(r.gear.clone()).or_insert(0) += 1;
        *rv_hist.entry(r.rv).or_insert(0) += 1;
        if r.pay_ok {
            rx_ok_n += 1;
            bytes_rx_wire += r.payload_bytes;
        }
        if let Some(actual_g) = parse_gear_str(&r.gear) {
            if gear_phy_bps(actual_g) < gear_phy_bps(ge.optimal_gear) * 0.95 {
                undergear_n += 1;
            }
        }
    }

    let n_eval = eval_rx.len().max(1) as f64;
    let mean_snr = snr_sum / n_eval;
    let mean_evm = if evms.is_empty() {
        None
    } else {
        Some(evms.iter().sum::<f64>() / (evms.len() as f64))
    };

    // Compute transfer duration & payload bytes from paired logs (or metadata override)
    let data_tx: Vec<&ParsedTxEvent> = tx_log
        .tx_events
        .iter()
        .filter(|t| matches!(t.ftype.as_str(), "DATA" | "DATA_BURST"))
        .collect();
    let transfer_time_sec = if data_tx.len() >= 2 {
        let first = data_tx.first().unwrap();
        let last = data_tx.last().unwrap();
        ((last.ts_sec + last.dur_sec) - first.ts_sec).max(1.0)
    } else if eval_rx.len() >= 2 {
        (eval_rx.last().unwrap().ts_sec - eval_rx.first().unwrap().ts_sec).max(1.0)
    } else {
        data_tx.iter().map(|t| t.dur_sec).sum::<f64>().max(1.0)
    };

    let est_app_bytes = meta
        .and_then(|m| m.payload_bytes)
        .unwrap_or_else(|| bytes_rx_wire.saturating_sub(rx_ok_n * 24));
    let tx_fwd_count = if !data_tx.is_empty() {
        data_tx.len()
    } else {
        eval_rx.len()
    };
    let harq_retry_air_sec: f64 = data_tx
        .iter()
        .filter(|t| t.rv > 0)
        .map(|t| t.dur_sec)
        .sum::<f64>()
        + (tx_fwd_count.saturating_sub(rx_ok_n) as f64)
            * (data_tx.first().map(|t| t.dur_sec).unwrap_or(2.0));

    let dir_label = format!(
        "{} -> {}",
        if tx_log.callsign.is_empty() { "A" } else { &tx_log.callsign },
        if rx_log.callsign.is_empty() { "B" } else { &rx_log.callsign }
    );

    let scorecard = build_scorecard(ScorecardInputs {
        scenario_name: name.to_owned(),
        narrow_only,
        data_direction: dir_label,
        shannon_rx_bps: sh_sum / n_eval,
        // On-air RX observes received average power; PEP reference is ~+7 dB higher on Class AB
        shannon_pep_bps: (sh_sum / n_eval) * 1.15,
        ppv_finite_block_bps: ppv_sum / n_eval,
        genie_phy_bps: g_phy_sum / n_eval,
        genie_l2_bps: g_l2_sum / n_eval,
        mean_rx_snr_db: mean_snr,
        mean_pep_snr_db: mean_snr + 7.0,
        mean_evm_db: mean_evm,
        mean_delay_spread_ms: tau_sum / n_eval,
        mean_doppler_hz: dop_sum / n_eval,
        connected: !eval_rx.is_empty(),
        completed: rx_ok_n > 0,
        sha256_ok: rx_ok_n > 0,
        bytes_target: est_app_bytes,
        bytes_delivered: est_app_bytes,
        connect_time_sec: None,
        transfer_time_sec,
        total_qso_time_sec: transfer_time_sec,
        tx_bursts_fwd: tx_fwd_count,
        rx_ok_fwd: rx_ok_n,
        tx_bursts_rev: log_b.map_or(0, |b| b.tx_events.len()),
        rx_ok_rev: tx_log.rx_events.iter().filter(|r| r.pay_ok).count(),
        harq_rv_hist: rv_hist,
        gear_hist,
        timeout_count: tx_fwd_count.saturating_sub(rx_ok_n),
        ack_timeout_sec: 5.0,
        busy_hold_sec: 0.0,
        cw_id_sec: tx_log.cw_id_sec + log_b.map_or(0.0, |b| b.cw_id_sec),
        harq_retry_air_sec,
        acm_undergear_frac: (undergear_n as f64) / n_eval,
    });

    // Optional climatological propagation envelope + optional voacapl cross-check
    let (propagation, voacap, snr_vs_prop_median_db) = if let Some(m) = meta {
        let sw = space_weather.cloned().unwrap_or_default();
        let q = PropagationQuery {
            grid_tx: m.grid_a.clone(),
            grid_rx: m.grid_b.clone(),
            freq_mhz: m.freq_mhz,
            tx_power_w: m.tx_power_a_w,
            tx_ant_gain_dbi: m.ant_gain_a_dbi,
            rx_ant_gain_dbi: m.ant_gain_b_dbi,
            rx_noise_env: NoiseEnvironment::from_str_loose(&m.rx_noise_env),
            utc_hour: m.utc_hour.or(rx_log.start_utc_hour).unwrap_or(18.0),
            utc_year_month: rx_log.start_utc_year_month.or(tx_log.start_utc_year_month),
            space_weather: sw,
        };
        let env = predict_propagation_envelope(&q);
        let delta = (mean_snr + 7.0) - env.snr_50_db;
        let v_opt = if enable_voacap {
            run_optional_voacapl(&q).ok()
        } else {
            None
        };
        (Some(env), v_opt, Some(delta))
    } else {
        (None, None, None)
    };

    Ok(OnAirGradeReport {
        scorecard,
        propagation,
        voacap,
        snr_vs_prop_median_db,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    #[test]
    fn oversized_bundle_session_log_is_refused_not_read_whole() {
        let line = r#"{"ts_utc":"2026-12-10T18:00:00.000Z","kind":"startup","callsign":"NT7S"}"#;
        // Highly compressible (zip-bomb-like) entry: ~1.4 MB decompressed, a few KB on disk.
        let body = format!("{line}\n").repeat(20_000);
        let p = std::env::temp_dir().join(format!("ohf_zip_cap_test_{}.zip", std::process::id()));
        {
            let mut zw = ZipWriter::new(File::create(&p).unwrap());
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            zw.start_file("logs/ohf_session_20261210_180000Z.jsonl", opts).unwrap();
            zw.write_all(body.as_bytes()).unwrap();
            zw.finish().unwrap();
        }
        assert!(fs::metadata(&p).unwrap().len() < 64 * 1024);

        let err = load_session_input_capped(&p, 64 * 1024).unwrap_err();
        let ok = load_session_input_capped(&p, body.len() as u64);
        let _ = fs::remove_file(&p);
        assert!(err.contains("exceeds"), "{err}");
        assert_eq!(ok.unwrap().0.callsign, "NT7S");
    }
}
