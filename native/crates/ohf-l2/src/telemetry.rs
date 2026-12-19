//! Structured UTC JSONL field-trial telemetry logger & capped failed-burst WAV recorder.
//!
//! Direct port of `modem/open_hf_l2/telemetry.py`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use chrono::Utc;
use serde_json::{Map, Value};

/// Default maximum number of failed-burst WAV snippets saved per session (`0` = unlimited).
pub const DEFAULT_MAX_FAILED_WAVS: usize = 100;

static SESSION_LOG_COUNTER: AtomicU64 = AtomicU64::new(1);

fn utc_now_iso() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn utc_stamp_compact() -> String {
    Utc::now().format("%Y%m%d_%H%M%SZ").to_string()
}

/// Write normalized mono float64 samples `[-1, 1]` to a 16-bit PCM RIFF/WAVE file.
pub fn write_wav_mono_16bit(path: &Path, samples: &[f64], fs_hz: u32) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let num_samples = samples.len() as u32;
    let data_bytes = num_samples.saturating_mul(2);
    let riff_size = 36u32.saturating_add(data_bytes);
    let byte_rate = fs_hz.saturating_mul(2);

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&fs_hz.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        let pcm = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        out.extend_from_slice(&pcm.to_le_bytes());
    }
    fs::write(path, out)
}

struct LoggerState {
    file: Option<File>,
    failed_wavs_saved: usize,
}

/// Thread-safe JSONL session telemetry logger with optional failed-burst WAV capture.
pub struct FieldTrialLogger {
    pub log_dir: PathBuf,
    pub callsign: String,
    pub save_failed_wavs: bool,
    /// Maximum number of failed-burst WAV snippets saved per session (`0` = unlimited).
    pub max_failed_wavs: usize,
    pub log_path: PathBuf,
    pub wav_dir: PathBuf,
    state: Mutex<LoggerState>,
}

impl FieldTrialLogger {
    pub fn new(
        log_dir: impl AsRef<Path>,
        callsign: &str,
        save_failed_wavs: bool,
        max_failed_wavs: usize,
    ) -> io::Result<Self> {
        let log_dir = log_dir.as_ref().to_path_buf();
        fs::create_dir_all(&log_dir)?;
        let callsign = callsign.trim().to_ascii_uppercase();
        let stamp = utc_stamp_compact();
        let safe_cs: String = callsign
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        let pid = std::process::id();
        let seq = SESSION_LOG_COUNTER.fetch_add(1, Ordering::Relaxed);
        let log_path = log_dir.join(format!("ohf_session_{safe_cs}_{stamp}_p{pid}_{seq}.jsonl"));
        let wav_dir = log_dir.join("failed_bursts");
        if save_failed_wavs {
            fs::create_dir_all(&wav_dir)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&log_path)?;
        Ok(Self {
            log_dir,
            callsign,
            save_failed_wavs,
            max_failed_wavs,
            log_path,
            wav_dir,
            state: Mutex::new(LoggerState {
                file: Some(file),
                failed_wavs_saved: 0,
            }),
        })
    }

    pub fn log_event(&self, kind: &str, mut fields: Map<String, Value>) {
        let mut obj = Map::new();
        obj.insert("ts_utc".to_owned(), Value::String(utc_now_iso()));
        obj.insert("kind".to_owned(), Value::String(kind.to_owned()));
        obj.append(&mut fields);
        if let Ok(mut line) = serde_json::to_string(&Value::Object(obj)) {
            line.push('\n');
            if let Ok(mut st) = self.state.lock() {
                if let Some(fp) = st.file.as_mut() {
                    let _ = fp.write_all(line.as_bytes());
                    let _ = fp.flush();
                }
            }
        }
    }

    pub fn log_startup(&self, mut config: Map<String, Value>) {
        config.insert("callsign".to_owned(), Value::String(self.callsign.clone()));
        config.insert(
            "app_version".to_owned(),
            Value::String(env!("CARGO_PKG_VERSION").to_owned()),
        );
        config.insert(
            "os".to_owned(),
            Value::String(format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)),
        );
        config.insert(
            "core".to_owned(),
            Value::String(format!("rust-ohf-l2-{}", env!("CARGO_PKG_VERSION"))),
        );
        self.log_event("startup", config);
    }

    pub fn maybe_save_failed_wav(
        &self,
        samples: &[f64],
        fs_hz: u32,
        is_baseband: bool,
        reason: &str,
        gear_id: &str,
        seq: u16,
    ) -> Option<String> {
        if !self.save_failed_wavs || is_baseband || samples.is_empty() {
            return None;
        }
        let idx = {
            let mut st = self.state.lock().ok()?;
            if self.max_failed_wavs > 0 && st.failed_wavs_saved >= self.max_failed_wavs {
                return None;
            }
            st.failed_wavs_saved += 1;
            st.failed_wavs_saved
        };
        let fname = format!(
            "{}_{:02}_{}_seq{}_{}.wav",
            utc_stamp_compact(),
            idx,
            gear_id,
            seq,
            reason
        );
        let out_path = self.wav_dir.join(fname);
        write_wav_mono_16bit(&out_path, samples, fs_hz).ok()?;
        Some(out_path.to_string_lossy().into_owned())
    }

    pub fn close(&self) {
        if let Ok(mut st) = self.state.lock() {
            if let Some(mut fp) = st.file.take() {
                let _ = fp.flush();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_log_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ohf_l2_telemetry_{label}_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn default_max_failed_wavs_constant() {
        assert_eq!(DEFAULT_MAX_FAILED_WAVS, 100);
    }

    #[test]
    fn failed_wav_cap_enforces_custom_limit() {
        let dir = temp_log_dir("custom_cap");
        let logger = FieldTrialLogger::new(&dir, "K5PO", true, 2).unwrap();
        let samples = [0.0_f64, 0.25, -0.25, 0.5];

        // Ignored inputs must not consume the cap.
        assert!(logger
            .maybe_save_failed_wav(&samples, 48_000, true, "hdrfail", "G2", 1)
            .is_none());
        assert!(logger
            .maybe_save_failed_wav(&[], 48_000, false, "hdrfail", "G2", 2)
            .is_none());

        let p1 = logger
            .maybe_save_failed_wav(&samples, 48_000, false, "hdrfail", "G2", 3)
            .expect("1st failed WAV should be saved");
        let p2 = logger
            .maybe_save_failed_wav(&samples, 48_000, false, "crcfail", "G2", 4)
            .expect("2nd failed WAV should be saved");
        let p3 = logger.maybe_save_failed_wav(&samples, 48_000, false, "crcfail", "G2", 5);

        assert!(Path::new(&p1).is_file());
        assert!(Path::new(&p2).is_file());
        assert!(p3.is_none(), "cap of 2 must stop saving at 2");

        let wav_count = fs::read_dir(&logger.wav_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("wav"))
            .count();
        assert_eq!(wav_count, 2);

        logger.close();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_wav_cap_zero_means_unlimited() {
        let dir = temp_log_dir("unlimited");
        let logger = FieldTrialLogger::new(&dir, "K5PO", true, 0).unwrap();
        let samples = [0.1_f64, -0.1, 0.2, -0.2];

        let mut saved = Vec::new();
        for seq in 1..=25u16 {
            let p = logger
                .maybe_save_failed_wav(&samples, 48_000, false, "crcfail", "G2", seq)
                .unwrap_or_else(|| panic!("unlimited cap must save burst #{seq}"));
            assert!(Path::new(&p).is_file());
            saved.push(p);
        }
        assert_eq!(saved.len(), 25);

        let wav_count = fs::read_dir(&logger.wav_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("wav"))
            .count();
        assert_eq!(wav_count, 25);

        logger.close();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_failed_wavs_false_saves_nothing_when_cap_is_zero() {
        let dir = temp_log_dir("disabled_zero");
        let logger = FieldTrialLogger::new(&dir, "K5PO", false, 0).unwrap();
        let samples = [0.1_f64, -0.1];

        assert!(logger
            .maybe_save_failed_wav(&samples, 48_000, false, "hdrfail", "G2", 1)
            .is_none());
        assert!(!logger.wav_dir.exists());

        logger.close();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rapid_same_second_loggers_produce_distinct_filenames() {
        let dir = std::env::temp_dir().join(format!(
            "ohf_telemetry_unique_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let l1 = FieldTrialLogger::new(&dir, "K5PO", false, 0).expect("logger 1");
        let l2 = FieldTrialLogger::new(&dir, "K5PO", false, 0).expect("logger 2");
        assert_ne!(
            l1.log_path, l2.log_path,
            "same-second loggers must never share one session file"
        );
        let n1 = l1.log_path.file_name().unwrap().to_string_lossy();
        let n2 = l2.log_path.file_name().unwrap().to_string_lossy();
        let pid_tag = format!("_p{}_", std::process::id());
        assert!(n1.contains(&pid_tag), "filename must include PID: {n1}");
        assert!(n2.contains(&pid_tag), "filename must include PID: {n2}");
        l1.close();
        l2.close();
        let _ = fs::remove_dir_all(&dir);
    }
}
