//! Supervised local daemon launcher (`ohf-modemd` or Python `ohf-daemon --supervised`).

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ohf_proto::{AudioDeviceInfo, ProfileRegistry, ReadyHandshake, SerialPortInfo};
use thiserror::Error;

use crate::config::{ClientConfig, DaemonMode, PttKind};
use crate::profiles_sync::default_profiles_dir;

pub const MAX_DAEMON_LOG_LINES: usize = 400;

#[derive(Debug, Error)]
pub enum SupervisorError {
    #[error("could not find ohf-modemd or ohf-daemon executable ({0})")]
    NotFound(String),
    #[error("failed to spawn daemon process: {0}")]
    SpawnFailed(#[from] std::io::Error),
    #[error("daemon exited before emitting OHF_READY (last log: {0})")]
    ExitedEarly(String),
    #[error("timed out waiting for OHF_READY from daemon")]
    ReadyTimeout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DaemonLaunch {
    Direct(PathBuf),
    PythonScript { python: PathBuf, script: PathBuf },
}

#[cfg(windows)]
fn configure_child_command(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn configure_child_command(_cmd: &mut Command) {}

#[cfg(test)]
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` from the Windows SDK.
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

/// Job limit flags for the supervised `ohf-modemd`. Deliberately *not* kill-on-close: if `ohf-gui`
/// crashes or is force-killed, the OS closes the job handle and the daemon's stdin pipe at the same
/// moment, and a kill-on-close job would `TerminateProcess` the daemon before its stdin-EOF
/// dead-man path can drop PTT — leaving a CAT-keyed rig stuck on the air. The daemon exits on its
/// own after unkeying, and its managed `rigctld` lives in the daemon's own kill-on-close job. The
/// job here is only used by [`SupervisedDaemon::stop`] to terminate a hung daemon tree explicitly.
fn daemon_job_limit_flags() -> u32 {
    0
}

/// Windows Job Object grouping the supervised `ohf-modemd` tree so [`SupervisedDaemon::stop`] can
/// terminate a hung daemon together with any children (see [`daemon_job_limit_flags`]).
#[cfg(windows)]
struct WinJobGuard {
    handle: *mut std::ffi::c_void,
}

#[cfg(windows)]
unsafe impl Send for WinJobGuard {}
#[cfg(windows)]
unsafe impl Sync for WinJobGuard {}

#[cfg(windows)]
impl WinJobGuard {
    fn create(limit_flags: u32) -> Option<Self> {
        use std::ffi::c_void;
        use std::mem::{size_of, zeroed};

        const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;

        #[repr(C)]
        struct BasicLimitInfo {
            per_process_user_time_limit: i64,
            per_job_user_time_limit: i64,
            limit_flags: u32,
            minimum_working_set_size: usize,
            maximum_working_set_size: usize,
            active_process_limit: u32,
            affinity: usize,
            priority_class: u32,
            scheduling_class: u32,
        }

        #[repr(C)]
        struct IoCounters {
            read_operation_count: u64,
            write_operation_count: u64,
            other_operation_count: u64,
            read_transfer_count: u64,
            write_transfer_count: u64,
            other_transfer_count: u64,
        }

        #[repr(C)]
        struct ExtendedLimitInfo {
            basic_limit_information: BasicLimitInfo,
            io_info: IoCounters,
            process_memory_limit: usize,
            job_memory_limit: usize,
            peak_process_memory_used: usize,
            peak_job_memory_used: usize,
        }

        extern "system" {
            fn CreateJobObjectW(attrs: *const c_void, name: *const u16) -> *mut c_void;
            fn SetInformationJobObject(
                job: *mut c_void,
                class: i32,
                info: *const c_void,
                len: u32,
            ) -> i32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }

        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: ExtendedLimitInfo = zeroed();
            info.basic_limit_information.limit_flags = limit_flags;
            let ok = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                (&info as *const ExtendedLimitInfo).cast::<c_void>(),
                size_of::<ExtendedLimitInfo>() as u32,
            );
            if ok == 0 {
                CloseHandle(job);
                return None;
            }
            Some(Self { handle: job })
        }
    }

    fn assign_child(&self, child: &Child) {
        use std::ffi::c_void;
        use std::os::windows::io::AsRawHandle;

        extern "system" {
            fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        }
        unsafe {
            let _ = AssignProcessToJobObject(self.handle, child.as_raw_handle().cast::<c_void>());
        }
    }

    /// Terminate every process still in the job (used only after a graceful stop timed out).
    fn terminate(&self) {
        use std::ffi::c_void;
        extern "system" {
            fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
        }
        if !self.handle.is_null() {
            unsafe {
                let _ = TerminateJobObject(self.handle, 1);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for WinJobGuard {
    fn drop(&mut self) {
        use std::ffi::c_void;
        extern "system" {
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(not(windows))]
struct WinJobGuard;

#[cfg(not(windows))]
impl WinJobGuard {
    fn create(_limit_flags: u32) -> Option<Self> {
        None
    }

    fn assign_child(&self, _child: &Child) {}

    fn terminate(&self) {}
}

/// Wait (up to `timeout`) until all non-zero local TCP ports previously owned by a stopped daemon
/// are released and bindable on `127.0.0.1` before respawning a fresh daemon.
pub(crate) fn wait_for_ports_released(ports: &[u16], timeout: Duration) -> bool {
    let active: Vec<u16> = ports.iter().copied().filter(|&p| p != 0).collect();
    if active.is_empty() {
        return true;
    }
    let deadline = Instant::now() + timeout;
    loop {
        let all_free = active
            .iter()
            .all(|&port| TcpListener::bind(("127.0.0.1", port)).is_ok());
        if all_free {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(40));
    }
}

fn find_in_path_var(name: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

fn discover_daemon(cfg: &ClientConfig) -> Result<DaemonLaunch, SupervisorError> {
    let exe = std::env::current_exe().ok();
    let cwd = std::env::current_dir().ok();
    let path_var = std::env::var_os("PATH");
    discover_daemon_with(cfg, exe.as_deref(), cwd.as_deref(), path_var.as_deref())
}

/// Human-readable label for the daemon core that will be (or is being) used, for diagnostics bundles.
pub fn detected_daemon_core(cfg: &ClientConfig) -> &'static str {
    if cfg.daemon_mode == DaemonMode::Remote {
        return "remote";
    }
    match discover_daemon(cfg) {
        Ok(DaemonLaunch::Direct(p)) => {
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if name.starts_with("ohf-modemd") {
                "native-rust (ohf-modemd)"
            } else {
                "python (ohf-daemon)"
            }
        }
        Ok(DaemonLaunch::PythonScript { .. }) => "python (ohf-daemon)",
        Err(_) => "unknown",
    }
}

fn discover_daemon_with(
    cfg: &ClientConfig,
    current_exe: Option<&Path>,
    cwd: Option<&Path>,
    path_var: Option<&OsStr>,
) -> Result<DaemonLaunch, SupervisorError> {
    if !cfg.daemon_cmd.trim().is_empty() {
        let p = PathBuf::from(cfg.daemon_cmd.trim());
        if p.is_file() {
            return Ok(DaemonLaunch::Direct(p));
        }
        if let Some(found) = find_in_path_var(cfg.daemon_cmd.trim(), path_var) {
            return Ok(DaemonLaunch::Direct(found));
        }
        return Err(SupervisorError::NotFound(format!(
            "configured daemon_cmd '{}' not found",
            cfg.daemon_cmd
        )));
    }

    // 1. Sibling `ohf-modemd` (Phase 4 native) or bundled `ohf-daemon` next to the GUI executable
    if let Some(dir) = current_exe.and_then(|exe| exe.parent()) {
        for name in ["ohf-modemd", "ohf-modemd.exe", "ohf-daemon", "ohf-daemon.exe"] {
            let sibling = dir.join(name);
            if sibling.is_file() {
                return Ok(DaemonLaunch::Direct(sibling));
            }
        }
    }

    // 2. Repo-local virtualenv `.venv/bin/ohf-daemon` (relative to cwd or executable)
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(cwd) = cwd {
        roots.push(cwd.to_path_buf());
        if let Some(p) = cwd.parent() {
            roots.push(p.to_path_buf());
        }
    }
    if let Some(exe) = current_exe {
        let mut cur = exe.parent();
        for _ in 0..4 {
            if let Some(d) = cur {
                roots.push(d.to_path_buf());
                cur = d.parent();
            }
        }
    }
    for base in &roots {
        for rel in [
            ".venv/bin/ohf-daemon",
            "ohf-venv/bin/ohf-daemon",
            ".venv/Scripts/ohf-daemon.exe",
            "ohf-venv/Scripts/ohf-daemon.exe",
        ] {
            let cand = base.join(rel);
            if cand.is_file() {
                return Ok(DaemonLaunch::Direct(cand));
            }
        }
    }

    // 3. `ohf-modemd` or `ohf-daemon` on PATH
    if let Some(p) = find_in_path_var("ohf-modemd", path_var) {
        return Ok(DaemonLaunch::Direct(p));
    }
    if let Some(p) = find_in_path_var("ohf-daemon", path_var) {
        return Ok(DaemonLaunch::Direct(p));
    }

    // 4. Repo checkout fallback (`modem/ohf_daemon.py` via venv python or system python3)
    for base in &roots {
        let script = base.join("modem").join("ohf_daemon.py");
        if script.is_file() {
            let venv_py_unix = base.join(".venv/bin/python");
            let venv_py_win = base.join(".venv/Scripts/python.exe");
            let python = if venv_py_unix.is_file() {
                venv_py_unix
            } else if venv_py_win.is_file() {
                venv_py_win
            } else {
                find_in_path_var("python3", path_var)
                    .or_else(|| find_in_path_var("python", path_var))
                    .unwrap_or_else(|| PathBuf::from("python3"))
            };
            return Ok(DaemonLaunch::PythonScript { python, script });
        }
    }

    Err(SupervisorError::NotFound(
        "install open-hf-2800 (ohf-daemon / ohf-modemd) or set Daemon Binary Path in Setup".into(),
    ))
}

fn read_lossy_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> std::io::Result<Option<String>> {
    buf.clear();
    let n = reader.read_until(b'\n', buf)?;
    if n == 0 {
        return Ok(None);
    }
    while matches!(buf.last(), Some(b'\n' | b'\r')) {
        buf.pop();
    }
    Ok(Some(String::from_utf8_lossy(buf).into_owned()))
}

fn run_daemon_probe_flag(launch: &DaemonLaunch, flag: &str) -> Result<std::process::Output, String> {
    let mut cmd = match launch {
        DaemonLaunch::Direct(bin) => {
            let mut c = Command::new(bin);
            c.arg(flag);
            c
        }
        DaemonLaunch::PythonScript { python, script } => {
            let mut c = Command::new(python);
            c.arg(script).arg(flag);
            c
        }
    };
    configure_child_command(&mut cmd);
    cmd.output()
        .map_err(|e| format!("Could not run device probe ({flag}): {e}"))
}

fn format_probe_failure(kind: &str, out: &std::process::Output) -> String {
    let status_s = out.status.to_string();
    let err_s = String::from_utf8_lossy(&out.stderr)
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_owned();
    if status_s.to_ascii_lowercase().contains("0xc0000374") {
        return format!(
            "{kind} probe crashed with 0xc0000374 (heap corruption — often PortAudio WDM-KS on virtual audio like Flex DAX); you can still type device names directly"
        );
    }
    if err_s.is_empty() {
        format!("{kind} probe exited with {status_s}")
    } else {
        format!("{kind} probe failed: {err_s}")
    }
}

fn parse_probe_json(
    stdout: &[u8],
) -> Option<(Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>, Vec<SerialPortInfo>)> {
    let val = serde_json::from_slice::<serde_json::Value>(stdout).ok()?;
    let inputs = val
        .get("inputs")
        .and_then(|v| serde_json::from_value::<Vec<AudioDeviceInfo>>(v.clone()).ok())
        .unwrap_or_default();
    let outputs = val
        .get("outputs")
        .and_then(|v| serde_json::from_value::<Vec<AudioDeviceInfo>>(v.clone()).ok())
        .unwrap_or_default();
    let ports = val
        .get("ports")
        .and_then(|v| serde_json::from_value::<Vec<SerialPortInfo>>(v.clone()).ok())
        .unwrap_or_default();
    Some((inputs, outputs, ports))
}

/// The Hamlib `rigctld` that "managed rigctld" would start: the bundled `hamlib/rigctld[.exe]`
/// next to the GUI, else `rigctld` on PATH. `None` means the option is unavailable.
pub fn find_rigctld_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    let path_var = std::env::var_os("PATH");
    find_rigctld_exe_with(exe.as_deref(), path_var.as_deref())
}

fn find_rigctld_exe_with(current_exe: Option<&Path>, path_var: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(dir) = current_exe.and_then(|e| e.parent()) {
        for name in ["rigctld.exe", "rigctld"] {
            let cand = dir.join("hamlib").join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    find_in_path_var("rigctld", path_var)
}

/// Probe local audio & serial devices even before the daemon is started (first-run Setup Wizard).
///
/// Runs audio (`--list-audio-json`) and serial (`--list-serial-json`) in separate processes so a
/// PortAudio driver crash on Windows virtual audio (#21) cannot prevent COM ports from listing,
/// and preserves any valid JSON written before a teardown crash (e.g. `Pa_Terminate`).
pub fn probe_local_devices(
    cfg: &ClientConfig,
) -> (
    Vec<AudioDeviceInfo>,
    Vec<AudioDeviceInfo>,
    Vec<SerialPortInfo>,
    Option<String>,
) {
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    let mut ports = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    match discover_daemon(cfg) {
        Ok(launch) => {
            // 1. Probe serial COM ports first (fast, never loads PortAudio)
            let mut need_combined_fallback = false;
            match run_daemon_probe_flag(&launch, "--list-serial-json") {
                Ok(out) => {
                    let stderr_s = String::from_utf8_lossy(&out.stderr);
                    if !out.status.success() && stderr_s.contains("unrecognized arguments") {
                        need_combined_fallback = true;
                    } else if let Some((_, _, p)) = parse_probe_json(&out.stdout) {
                        ports = p;
                    } else if !out.status.success() {
                        errors.push(format_probe_failure("Serial port", &out));
                    }
                }
                Err(e) => errors.push(e),
            }

            // 2. Probe audio devices in isolation (or fall back to legacy --list-devices-json)
            if need_combined_fallback {
                match run_daemon_probe_flag(&launch, "--list-devices-json") {
                    Ok(out) => {
                        if let Some((ins, outs, p)) = parse_probe_json(&out.stdout) {
                            inputs = ins;
                            outputs = outs;
                            if ports.is_empty() {
                                ports = p;
                            }
                            if inputs.is_empty() && outputs.is_empty() {
                                let err_s = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                                if !err_s.is_empty() {
                                    errors.push(err_s);
                                }
                            }
                        } else if !out.status.success() {
                            errors.push(format_probe_failure("Device", &out));
                        } else {
                            errors.push("Device probe returned invalid JSON".into());
                        }
                    }
                    Err(e) => errors.push(e),
                }
            } else {
                match run_daemon_probe_flag(&launch, "--list-audio-json") {
                    Ok(out) => {
                        if let Some((ins, outs, _)) = parse_probe_json(&out.stdout) {
                            inputs = ins;
                            outputs = outs;
                            if inputs.is_empty() && outputs.is_empty() {
                                let err_s = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                                if !err_s.is_empty() {
                                    errors.push(err_s);
                                }
                            }
                        } else if !out.status.success() {
                            errors.push(format_probe_failure("Audio device", &out));
                        } else {
                            errors.push("Audio device probe returned invalid JSON".into());
                        }
                    }
                    Err(e) => errors.push(e),
                }
            }
        }
        Err(e) => {
            errors.push(e.to_string());
        }
    }

    // Native Linux fallback for serial ports if daemon probe returned none
    #[cfg(target_os = "linux")]
    if ports.is_empty() {
        if let Ok(entries) = std::fs::read_dir("/dev/serial/by-id") {
            for ent in entries.flatten() {
                let name = ent.file_name().to_string_lossy().into_owned();
                let target = std::fs::canonicalize(ent.path())
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| ent.path().to_string_lossy().into_owned());
                ports.push(SerialPortInfo {
                    port: target,
                    description: name,
                    vid: None,
                    pid: None,
                });
            }
        }
    }

    let probe_err = if errors.is_empty() {
        None
    } else {
        Some(errors.join(" | "))
    };
    (inputs, outputs, ports, probe_err)
}

/// Return `cfg` with `bandplan_profile_id` replaced by what the app actually shows as active.
///
/// The app falls back to `us-fcc` when the saved ID is unknown (deleted or invalid custom TOML),
/// but `ohf-modemd --profile <unknown>` exits with code 2. Passing the resolved ID keeps the
/// modem startable and in step with the UI; the returned note explains the fallback.
fn with_resolvable_profile(
    cfg: &ClientConfig,
    registry: &ProfileRegistry,
) -> (ClientConfig, Option<String>) {
    let wanted = cfg.bandplan_profile_id.trim();
    let resolved = registry.resolve_or_default(wanted).profile.id.clone();
    let mut out = cfg.clone();
    let note = (!wanted.is_empty() && !wanted.eq_ignore_ascii_case(&resolved)).then(|| {
        format!(
            "[supervisor] Bandplan profile {wanted:?} not found or invalid; starting modem with {resolved}."
        )
    });
    out.bandplan_profile_id = resolved;
    (out, note)
}

use ohf_proto::pskreporter::udp_backend_blocks_live_reporting as udp_backend_blocks_live_pskreporter;

fn pskreporter_udp_skip_notice(cfg: &ClientConfig) -> Option<String> {
    let host = cfg.effective_pskreporter_host();
    if cfg.pskreporter_enabled
        && udp_backend_blocks_live_pskreporter(
            &cfg.audio_backend,
            &host,
            cfg.effective_pskreporter_port(),
        )
    {
        Some(
            "[supervisor] PSKReporter: live reporting skipped on simulated UDP backend; use a loopback/custom host to test"
                .to_owned(),
        )
    } else {
        None
    }
}

pub(crate) fn build_daemon_args(cfg: &ClientConfig, rigctld_exe: Option<&Path>) -> Vec<String> {
    let mut args = vec![
        "--supervised".into(),
        "--callsign".into(),
        if cfg.callsign.trim().is_empty() {
            "N0CALL".into()
        } else {
            cfg.callsign.trim().to_ascii_uppercase()
        },
        "--backend".into(),
        if cfg.ptt_kind == PttKind::TciAudio { "tci".into() } else { cfg.audio_backend.clone() },
        "--tx-gain".into(),
        format!("{:.2}", cfg.tx_gain.clamp(0.05, 5.0)),
        "--ptt".into(),
        cfg.ptt_kind.cli_name().into(),
        "--initial-gear".into(),
        cfg.initial_gear.clone(),
        "--max-gear".into(),
        cfg.max_gear.clone(),
        "--api-port".into(),
        "0".into(),
        "--telemetry-port".into(),
        "0".into(),
        "--waterfall-fps".into(),
        cfg.waterfall_fps.clamp(15, 240).to_string(),
        "--rx-dir".into(),
        cfg.rx_dir.clone(),
    ];

    if cfg.ptt_kind != PttKind::TciAudio && !cfg.audio_in.trim().is_empty() {
        args.push("--audio-in".into());
        args.push(cfg.audio_in.trim().into());
    }
    if cfg.ptt_kind != PttKind::TciAudio && !cfg.audio_out.trim().is_empty() {
        args.push("--audio-out".into());
        args.push(cfg.audio_out.trim().into());
    }
    let sens = cfg.busy_sensitivity.trim().to_ascii_lowercase();
    if sens == "low" {
        args.push("--busy-sensitivity".into());
        args.push("low".into());
    }
    // One `--flag=value` token so a negative offset can't be mistaken for another option by argparse.
    // A hand-edited inf/NaN in client.toml is ignored: an infinite offset would disable BUSY.
    if cfg.busy_threshold_offset_db.is_finite() && cfg.busy_threshold_offset_db.abs() > 0.01 {
        args.push(format!("--busy-threshold-offset-db={:.1}", cfg.busy_threshold_offset_db));
    }
    if let Some(secs) = cfg.effective_tx_expire_sec() {
        args.push("--tx-expire-sec".into());
        args.push(format!("{secs:.1}"));
    }
    if !cfg.grid.trim().is_empty() {
        args.push("--grid".into());
        args.push(cfg.grid.trim().into());
    }
    args.push("--pwr-dbm".into());
    args.push(cfg.pwr_dbm.to_string());
    if cfg.beacon_interval_sec > 0.0 {
        args.push("--beacon-interval".into());
        args.push(format!("{:.0}", cfg.beacon_interval_sec));
    }
    if !cfg.uses_cat_dial_freq() && cfg.manual_freq_hz.is_finite() && cfg.manual_freq_hz > 0.0 {
        args.push("--freq-hz".into());
        args.push(format!("{:.0}", cfg.manual_freq_hz));
    }
    if cfg.narrow_only {
        args.push("--narrow-only".into());
    }
    if !cfg.bandplan_profile_id.trim().is_empty() {
        args.push("--profile".into());
        args.push(cfg.bandplan_profile_id.trim().into());
    }
    if cfg.enforce_bandplan {
        args.push("--enforce-bandplan".into());
    }
    if cfg.narrow_slots_enabled {
        args.push("--narrow-slots".into());
        args.push("default".into());
    }
    if cfg.monitor_dgrams {
        args.push("--monitor".into());
    }
    for tg in &cfg.default_talkgroups {
        let t = tg.trim();
        if !t.is_empty() {
            args.push("--talkgroup".into());
            args.push(t.into());
        }
    }
    if !cfg.qsy_auto_same_band {
        args.push("--no-qsy-auto-same-band".into());
    }
    if !cfg.qsy_auto_bands.is_empty() {
        let mut clean_bands: Vec<String> = Vec::new();
        for b in &cfg.qsy_auto_bands {
            let low = b.trim().to_ascii_lowercase();
            if crate::config::VALID_QSY_AUTO_BANDS.contains(&low.as_str())
                && !clean_bands.contains(&low)
            {
                clean_bands.push(low);
            }
        }
        if !clean_bands.is_empty() {
            args.push("--auto-bands".into());
            args.push(clean_bands.join(","));
        }
    }
    if cfg.cw_id_enabled {
        args.push("--cw-id".into());
    } else {
        args.push("--no-cw-id".into());
    }
    if cfg.winlink_enabled {
        args.push("--tnc-ctrl-port".into());
        args.push(cfg.winlink_ctrl_port.to_string());
        args.push("--tnc-data-port".into());
        args.push(cfg.winlink_data_port.to_string());
        let vara_ver = cfg.tnc_vara_version.trim();
        if !vara_ver.is_empty() {
            args.push("--tnc-vara-version".into());
            args.push(vara_ver.into());
        }
    } else {
        args.push("--tnc-ctrl-port".into());
        args.push("0".into());
    }
    if cfg.kiss_enabled && cfg.kiss_port > 0 {
        args.push("--kiss-port".into());
        args.push(cfg.kiss_port.to_string());
    } else {
        args.push("--kiss-port".into());
        args.push("0".into());
    }
    if !cfg.log_dir.trim().is_empty() {
        args.push("--log-dir".into());
        args.push(cfg.log_dir.trim().into());
        if cfg.save_failed_wavs {
            args.push("--save-failed-wavs".into());
            args.push("--max-failed-wavs".into());
            args.push(cfg.max_failed_wavs.to_string());
        }
    }
    let psk_host = cfg.effective_pskreporter_host();
    if cfg.pskreporter_enabled
        && !udp_backend_blocks_live_pskreporter(
            &cfg.audio_backend,
            &psk_host,
            cfg.effective_pskreporter_port(),
        )
    {
        args.push("--pskreporter".into());
        // Pass `--flag=value` so hyphen-leading text (e.g. `-3 dB loop`) is never parsed as a CLI option.
        args.push(format!("--pskreporter-host={psk_host}"));
        args.push(format!(
            "--pskreporter-port={}",
            cfg.effective_pskreporter_port()
        ));
        let mode = cfg.effective_pskreporter_mode();
        if !mode.is_empty() {
            args.push(format!("--pskreporter-mode={mode}"));
        }
        let ant = cfg.effective_pskreporter_antenna();
        if !ant.is_empty() {
            args.push(format!("--pskreporter-antenna={ant}"));
        }
        let rig = cfg.effective_pskreporter_rig();
        if !rig.is_empty() {
            args.push(format!("--pskreporter-rig={rig}"));
        }
        if cfg.pskreporter_include_hdr_only {
            args.push("--pskreporter-include-hdr-only".into());
        }
    }

    if cfg.ohfd_enabled {
        args.push("--ohfd".into());
        args.push(format!("--ohfd-center-hz={:.1}", cfg.ohfd_center_hz));
    } else {
        args.push("--no-ohfd".into());
    }

    if cfg.aprs_igate_enabled {
        args.push("--aprs-igate".into());
        let host = cfg.aprs_host.trim();
        if !host.is_empty() && host != crate::config::DEFAULT_APRS_HOST {
            args.push(format!("--aprs-host={host}"));
        }
        if cfg.aprs_port != 0 && cfg.aprs_port != crate::config::DEFAULT_APRS_PORT {
            args.push(format!("--aprs-port={}", cfg.aprs_port));
        }
    } else {
        args.push("--no-aprs-igate".into());
    }
    if cfg.sondehub_enabled {
        args.push("--sondehub".into());
    } else {
        args.push("--no-sondehub".into());
    }
    if cfg.pskreporter_ohfd_enabled {
        args.push("--pskreporter-ohfd".into());
    } else {
        args.push("--no-pskreporter-ohfd".into());
    }

    match cfg.ptt_kind {
        PttKind::Tci | PttKind::TciAudio => {
            args.extend([
                "--tci-host".into(), cfg.tci_host.clone(),
                "--tci-port".into(), cfg.tci_port.to_string(),
                "--tci-receiver".into(), cfg.tci_receiver.to_string(),
            ]);
        }
        PttKind::Flrig => {
            args.push("--flrig-host".into());
            args.push(cfg.flrig_host.clone());
            args.push("--flrig-port".into());
            args.push(cfg.flrig_port.to_string());
        }
        PttKind::Rigctld => {
            let managed = if cfg.rigctld_managed { rigctld_exe } else { None };
            args.push("--rigctld-host".into());
            args.push(if managed.is_some() {
                "127.0.0.1".into()
            } else {
                cfg.rigctld_host.clone()
            });
            args.push("--rigctld-port".into());
            args.push(cfg.rigctld_port.to_string());
            if let Some(exe) = managed {
                args.push("--rigctld-managed".into());
                args.push("--rigctld-exe".into());
                args.push(exe.to_string_lossy().into_owned());
                args.push("--rigctld-model".into());
                args.push(cfg.rigctld_model.to_string());
                if !cfg.rigctld_rig_path.trim().is_empty() {
                    args.push("--rigctld-rig-path".into());
                    args.push(cfg.rigctld_rig_path.trim().into());
                }
                if cfg.rigctld_serial_speed > 0 {
                    args.push("--rigctld-serial-speed".into());
                    args.push(cfg.rigctld_serial_speed.to_string());
                }
            }
        }
        PttKind::Civ => {
            args.push("--civ-port".into());
            args.push(cfg.civ_port.clone());
            args.push("--civ-baud".into());
            args.push(cfg.civ_baud.to_string());
            args.push("--civ-addr".into());
            args.push(cfg.civ_addr.clone());
        }
        PttKind::Kenwood => {
            args.push("--kenwood-port".into());
            args.push(cfg.kenwood_port.clone());
            args.push("--kenwood-baud".into());
            args.push(cfg.kenwood_baud.to_string());
            let mode = match cfg.kenwood_ptt_mode.trim().to_ascii_lowercase().as_str() {
                "rts" => "rts",
                "dtr" => "dtr",
                _ => "cat",
            };
            args.push("--kenwood-ptt-mode".into());
            args.push(mode.into());
            if !cfg.kenwood_ptt_port.trim().is_empty() {
                args.push("--kenwood-ptt-port".into());
                args.push(cfg.kenwood_ptt_port.trim().into());
            }
        }
        PttKind::Rts | PttKind::Dtr => {
            args.push("--serial-port".into());
            args.push(cfg.serial_port.clone());
        }
        PttKind::Vox => {}
    }
    args
}

/// Manages a supervised child daemon process. Dropping closes `stdin` so the daemon unkeys & exits;
/// a GUI crash closes the same pipe, so the daemon's stdin-EOF dead-man unkeys and exits on its own.
pub struct SupervisedDaemon {
    child: Child,
    // Kept open for the lifetime of the GUI — closing this triggers the daemon's dead-man switch!
    stdin_guard: Option<ChildStdin>,
    win_job: Option<WinJobGuard>,
    stopped: bool,
    pub ready: ReadyHandshake,
}

impl SupervisedDaemon {
    pub fn spawn(
        cfg: &ClientConfig,
        logs: Arc<Mutex<VecDeque<String>>>,
        wake_ui: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, SupervisorError> {
        let launch = discover_daemon(cfg)?;
        let rigctld = find_rigctld_exe();
        let registry = ProfileRegistry::load_from_dir(&default_profiles_dir());
        let (cfg_eff, profile_note) = with_resolvable_profile(cfg, &registry);
        if let Some(note) = profile_note {
            if let Ok(mut l) = logs.lock() {
                l.push_back(note);
            }
        }
        if let Some(note) = pskreporter_udp_skip_notice(&cfg_eff) {
            if let Ok(mut l) = logs.lock() {
                l.push_back(note);
            }
        }
        let args = build_daemon_args(&cfg_eff, rigctld.as_deref());

        let mut cmd = match &launch {
            DaemonLaunch::Direct(bin) => {
                let mut c = Command::new(bin);
                c.args(&args);
                c
            }
            DaemonLaunch::PythonScript { python, script } => {
                let mut c = Command::new(python);
                c.arg("-u").arg(script).args(&args);
                c
            }
        };

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_child_command(&mut cmd);

        let win_job = WinJobGuard::create(daemon_job_limit_flags());
        let mut child = cmd.spawn()?;
        if let Some(ref job) = win_job {
            job.assign_child(&child);
        }
        let stdin_guard = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let (ready_tx, ready_rx) = mpsc::channel::<Result<ReadyHandshake, String>>();
        let last_stderr: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        if let Some(out) = stdout {
            let logs_c = Arc::clone(&logs);
            let wake_c = Arc::clone(&wake_ui);
            thread::Builder::new()
                .name("ohf-daemon-stdout".into())
                .spawn(move || {
                    let mut reader = BufReader::new(out);
                    let mut buf = Vec::new();
                    let mut sent_ready = false;
                    let mut last_line = String::new();
                    while let Ok(Some(line)) = read_lossy_line(&mut reader, &mut buf) {
                        if let Some(res) = ReadyHandshake::parse_line(&line) {
                            if !sent_ready {
                                sent_ready = true;
                                match res {
                                    Ok(h) => {
                                        let _ = ready_tx.send(Ok(h));
                                    }
                                    Err(e) => {
                                        let _ = ready_tx.send(Err(format!("bad OHF_READY: {e}")));
                                    }
                                }
                            }
                        } else if !line.trim().is_empty() {
                            last_line = line.clone();
                        }
                        if let Ok(mut q) = logs_c.lock() {
                            if q.len() >= MAX_DAEMON_LOG_LINES {
                                q.pop_front();
                            }
                            q.push_back(line);
                        }
                        wake_c();
                    }
                    if !sent_ready {
                        let _ = ready_tx.send(Err(last_line));
                    }
                })
                .ok();
        }

        let stderr_handle = stderr.and_then(|err| {
            let logs_c = Arc::clone(&logs);
            let wake_c = Arc::clone(&wake_ui);
            let last_err_c = Arc::clone(&last_stderr);
            thread::Builder::new()
                .name("ohf-daemon-stderr".into())
                .spawn(move || {
                    let mut reader = BufReader::new(err);
                    let mut buf = Vec::new();
                    while let Ok(Some(line)) = read_lossy_line(&mut reader, &mut buf) {
                        if !line.trim().is_empty() {
                            if let Ok(mut le) = last_err_c.lock() {
                                *le = Some(line.clone());
                            }
                        }
                        if let Ok(mut q) = logs_c.lock() {
                            if q.len() >= MAX_DAEMON_LOG_LINES {
                                q.pop_front();
                            }
                            q.push_back(format!("[stderr] {line}"));
                        }
                        wake_c();
                    }
                })
                .ok()
        });

        let collect_early_reason = |stdout_last: String,
                                    status_fallback: Option<String>,
                                    stderr_join: Option<thread::JoinHandle<()>>|
         -> String {
            if let Some(h) = stderr_join {
                let _ = h.join();
            }
            if let Some(se) = last_stderr.lock().ok().and_then(|g| g.clone()) {
                if !se.trim().is_empty() {
                    return se;
                }
            }
            if !stdout_last.trim().is_empty() {
                return stdout_last;
            }
            status_fallback.unwrap_or_else(|| "daemon exited without output (check Logs)".into())
        };

        let deadline = Instant::now() + Duration::from_secs(12);
        let ready = loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                let _ = child.kill();
                return Err(SupervisorError::ReadyTimeout);
            }
            match ready_rx.recv_timeout(rem.min(Duration::from_millis(200))) {
                Ok(Ok(h)) => break h,
                Ok(Err(last)) => {
                    let st = child.wait().ok().map(|s| format!("exit status {s}"));
                    return Err(SupervisorError::ExitedEarly(collect_early_reason(
                        last,
                        st,
                        stderr_handle,
                    )));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Ok(Some(status)) = child.try_wait() {
                        return Err(SupervisorError::ExitedEarly(collect_early_reason(
                            String::new(),
                            Some(format!("exit status {status}")),
                            stderr_handle,
                        )));
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let st = child.wait().ok().map(|s| format!("exit status {s}"));
                    return Err(SupervisorError::ExitedEarly(collect_early_reason(
                        String::new(),
                        st.or_else(|| Some("stdout closed".into())),
                        stderr_handle,
                    )));
                }
            }
        };

        Ok(Self {
            child,
            stdin_guard,
            win_job,
            stopped: false,
            ready,
        })
    }

    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        // Closing stdin signals `--supervised` daemon to unkey and exit cleanly.
        self.stdin_guard.take();
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut exited = false;
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                exited = true;
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }
        if !exited {
            let _ = self.child.kill();
            // The graceful stop timed out: explicitly terminate the whole daemon tree (e.g. a
            // managed rigctld) through the Job Object, then release it.
            if let Some(job) = self.win_job.take() {
                job.terminate();
            }
            let kill_deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < kill_deadline {
                if let Ok(Some(_)) = self.child.try_wait() {
                    break;
                }
                thread::sleep(Duration::from_millis(40));
            }
        } else {
            self.win_job.take();
        }
        let mut owned_ports = vec![self.ready.api_port, self.ready.telemetry_port];
        if let Some(p) = self.ready.winlink_ctrl_port {
            owned_ports.push(p);
        }
        if let Some(p) = self.ready.winlink_data_port {
            owned_ports.push(p);
        }
        let _ = wait_for_ports_released(&owned_ports, Duration::from_secs(2));
    }
}

impl Drop for SupervisedDaemon {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_test_dir(label: &str) -> PathBuf {
        let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ohf_supervisor_test_{label}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn discovers_bundled_sibling_daemon_without_venv() {
        let root = temp_test_dir("bundled");
        let gui = root.join("ohf-gui.exe");
        let daemon = root.join("ohf-daemon.exe");
        fs::write(&gui, b"").unwrap();
        fs::write(&daemon, b"").unwrap();

        let cfg = ClientConfig::default();
        let found = discover_daemon_with(&cfg, Some(&gui), Some(&root), None).unwrap();
        assert_eq!(found, DaemonLaunch::Direct(daemon));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sibling_modemd_takes_precedence_over_bundled_daemon() {
        let root = temp_test_dir("modemd_prec");
        let gui = root.join("ohf-gui.exe");
        let modemd = root.join("ohf-modemd.exe");
        let daemon = root.join("ohf-daemon.exe");
        fs::write(&gui, b"").unwrap();
        fs::write(&modemd, b"").unwrap();
        fs::write(&daemon, b"").unwrap();

        let cfg = ClientConfig::default();
        let found = discover_daemon_with(&cfg, Some(&gui), Some(&root), None).unwrap();
        assert_eq!(found, DaemonLaunch::Direct(modemd));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dev_mode_venv_still_discovered_when_no_sibling_daemon() {
        let root = temp_test_dir("dev_venv");
        let target_dir = root.join("native").join("target").join("release");
        let venv_scripts = root.join(".venv").join("Scripts");
        fs::create_dir_all(&target_dir).unwrap();
        fs::create_dir_all(&venv_scripts).unwrap();

        let gui = target_dir.join("ohf-gui.exe");
        let venv_daemon = venv_scripts.join("ohf-daemon.exe");
        fs::write(&gui, b"").unwrap();
        fs::write(&venv_daemon, b"").unwrap();

        let cfg = ClientConfig::default();
        let found = discover_daemon_with(&cfg, Some(&gui), Some(&target_dir), None).unwrap();
        assert_eq!(found, DaemonLaunch::Direct(venv_daemon));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn managed_rigctld_args_only_when_enabled_and_found() {
        let mut cfg = ClientConfig {
            ptt_kind: PttKind::Rigctld,
            rigctld_host: "192.168.1.50".into(),
            ..Default::default()
        };
        let exe = PathBuf::from("C:/ohf/hamlib/rigctld.exe");

        let external = build_daemon_args(&cfg, Some(&exe));
        assert!(!external.iter().any(|a| a == "--rigctld-managed"));
        assert!(external.windows(2).any(|w| w[0] == "--rigctld-host" && w[1] == "192.168.1.50"));

        cfg.rigctld_managed = true;
        let missing = build_daemon_args(&cfg, None);
        assert!(!missing.iter().any(|a| a == "--rigctld-managed"));

        let managed = build_daemon_args(&cfg, Some(&exe));
        let pairs: Vec<(&str, &str)> = managed
            .windows(2)
            .map(|w| (w[0].as_str(), w[1].as_str()))
            .collect();
        assert!(managed.iter().any(|a| a == "--rigctld-managed"));
        assert!(pairs.contains(&("--rigctld-host", "127.0.0.1")));
        assert!(pairs.contains(&("--rigctld-port", "4532")));
        assert!(pairs.contains(&("--rigctld-model", "2036")));
        assert!(pairs.contains(&("--rigctld-rig-path", "127.0.0.1:60000")));
        assert!(!managed.iter().any(|a| a == "--rigctld-serial-speed"));
    }

    #[test]
    fn bundled_rigctld_found_next_to_gui() {
        let root = temp_test_dir("rigctld");
        let gui = root.join("ohf-gui.exe");
        let hamlib = root.join("hamlib");
        fs::create_dir_all(&hamlib).unwrap();
        fs::write(&gui, b"").unwrap();
        assert_eq!(find_rigctld_exe_with(Some(&gui), None), None);
        fs::write(hamlib.join("rigctld.exe"), b"").unwrap();
        assert_eq!(find_rigctld_exe_with(Some(&gui), None), Some(hamlib.join("rigctld.exe")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn explicit_daemon_cmd_overrides_sibling_and_venv() {
        let root = temp_test_dir("override");
        let gui = root.join("ohf-gui.exe");
        let sibling = root.join("ohf-daemon.exe");
        let custom = root.join("custom-daemon.exe");
        fs::write(&gui, b"").unwrap();
        fs::write(&sibling, b"").unwrap();
        fs::write(&custom, b"").unwrap();

        let cfg = ClientConfig {
            daemon_cmd: custom.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let found = discover_daemon_with(&cfg, Some(&gui), Some(&root), None).unwrap();
        assert_eq!(found, DaemonLaunch::Direct(custom));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lossy_line_reader_survives_windows_cp1252_em_dash() {
        // Simulates Windows venv stdout emitting cp1252 byte 0x97 (em-dash) before OHF_READY (#18).
        let raw: &[u8] = b"[ohf-daemon] RX Audio Check (OK \x97 live audio)\r\nOHF_READY {\"api_port\":7350}\r\n";
        let mut reader = BufReader::new(raw);
        let mut buf = Vec::new();

        let l1 = read_lossy_line(&mut reader, &mut buf).unwrap().unwrap();
        assert!(l1.contains("RX Audio Check"));
        assert!(l1.contains('\u{FFFD}'));

        let l2 = read_lossy_line(&mut reader, &mut buf).unwrap().unwrap();
        assert!(l2.starts_with("OHF_READY "));

        assert!(read_lossy_line(&mut reader, &mut buf).unwrap().is_none());
    }

    #[test]
    fn build_daemon_args_emits_kenwood_split_ptt_flags() {
        let cfg = ClientConfig {
            ptt_kind: PttKind::Kenwood,
            kenwood_port: "COM5".into(),
            kenwood_baud: 38400,
            kenwood_ptt_mode: "rts".into(),
            kenwood_ptt_port: "COM6".into(),
            ..Default::default()
        };

        let args = build_daemon_args(&cfg, None);
        assert!(args.windows(2).any(|w| w == ["--ptt", "kenwood"]));
        assert!(args.windows(2).any(|w| w == ["--kenwood-port", "COM5"]));
        assert!(args.windows(2).any(|w| w == ["--kenwood-baud", "38400"]));
        assert!(args.windows(2).any(|w| w == ["--kenwood-ptt-mode", "rts"]));
        assert!(args.windows(2).any(|w| w == ["--kenwood-ptt-port", "COM6"]));
    }

    #[test]
    fn daemon_gets_resolvable_profile_when_saved_one_is_missing_or_invalid() {
        let root = std::env::temp_dir().join(format!("ohf_sup_profiles_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("custom")).unwrap();
        std::fs::write(root.join("custom").join("broken.toml"), "id = \"broken\"\n").unwrap();
        let reg = ProfileRegistry::load_from_dir(&root);

        let profile_arg = |id: &str| {
            let cfg = ClientConfig {
                bandplan_profile_id: id.into(),
                ..Default::default()
            };
            let (eff, note) = with_resolvable_profile(&cfg, &reg);
            let args = build_daemon_args(&eff, None);
            let pos = args.iter().position(|a| a == "--profile").expect("--profile");
            (args[pos + 1].clone(), note)
        };
        // Deleted custom profile and a custom TOML that fails validation both fall back to us-fcc.
        let (a, n) = profile_arg("my-uk");
        assert_eq!(a, "us-fcc");
        assert!(n.unwrap().contains("my-uk"));
        assert_eq!(profile_arg("broken").0, "us-fcc");
        // Known IDs pass through unchanged, without a note.
        assert_eq!(profile_arg("uk-rsgb"), ("uk-rsgb".to_owned(), None));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn build_daemon_args_emits_kiss_port_and_probe_parser_handles_partial_json() {
        let mut cfg = ClientConfig {
            kiss_enabled: true,
            kiss_port: 8100,
            ..Default::default()
        };
        let args = build_daemon_args(&cfg, None);
        assert!(args.windows(2).any(|w| w == ["--kiss-port", "8100"]));

        cfg.kiss_enabled = false;
        let args_off = build_daemon_args(&cfg, None);
        assert!(args_off.windows(2).any(|w| w == ["--kiss-port", "0"]));

        let raw = br#"{"inputs":[{"id":"0","name":"DAX Audio RX 1","is_default":true,"sample_rates":[48000]}],"outputs":[],"ports":[{"port":"COM5","description":"SmartSDR CAT"}]}"#;
        let (ins, outs, ports) = parse_probe_json(raw).unwrap();
        assert_eq!(ins.len(), 1);
        assert_eq!(ins[0].name, "DAX Audio RX 1");
        assert!(outs.is_empty());
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].port, "COM5");
    }

    /// The Python reference daemon (`modem/open_hf_l2/cli.py`) accepts exactly these OHFD tokens
    /// (`test_python_daemon_accepts_supervisor_ohfd_flags`); keep both sides in step.
    #[test]
    fn build_daemon_args_ohfd_tokens_match_python_parser() {
        let mut cfg = ClientConfig::default();
        let on = build_daemon_args(&cfg, None);
        assert!(on.iter().any(|a| a == "--ohfd"), "{on:?}");
        assert!(on.iter().any(|a| a == "--ohfd-center-hz=2600.0"), "{on:?}");
        cfg.ohfd_enabled = false;
        let off = build_daemon_args(&cfg, None);
        assert!(off.iter().any(|a| a == "--no-ohfd"), "{off:?}");
        assert!(!off.iter().any(|a| a.starts_with("--ohfd")), "{off:?}");
    }

    #[test]
    fn busy_sensitivity_and_tx_expire_flags_only_when_changed() {
        let mut cfg = ClientConfig::default();
        let args = build_daemon_args(&cfg, None);
        assert!(!args.iter().any(|a| a.starts_with("--busy-")));
        assert!(!args.iter().any(|a| a == "--tx-expire-sec"), "default must not pass an expiry");
        cfg.busy_sensitivity = "low".into();
        cfg.busy_threshold_offset_db = 1.5;
        cfg.tx_expire_sec = Some(120.0);
        let args = build_daemon_args(&cfg, None);
        let pos = |flag: &str| args.iter().position(|a| a == flag).map(|i| args[i + 1].clone());
        assert_eq!(pos("--busy-sensitivity").as_deref(), Some("low"));
        assert!(args.iter().any(|a| a == "--busy-threshold-offset-db=1.5"), "{args:?}");
        assert!(!args.iter().any(|a| a == "--busy-threshold-offset-db"), "offset must be a single token");
        assert_eq!(pos("--tx-expire-sec").as_deref(), Some("120.0"));
        // 0 / negative / unset all mean "never expire": no flag, daemon default (0) applies.
        for v in [None, Some(0.0), Some(-3.0)] {
            cfg.tx_expire_sec = v;
            let args = build_daemon_args(&cfg, None);
            assert!(!args.iter().any(|a| a == "--tx-expire-sec"), "{v:?}");
        }
    }

    #[test]
    fn busy_offset_is_one_token_negative_ok_and_non_finite_is_ignored() {
        let offset_args = |v: f32| {
            let cfg = ClientConfig {
                busy_threshold_offset_db: v,
                ..Default::default()
            };
            build_daemon_args(&cfg, None)
                .into_iter()
                .filter(|a| a.contains("busy-threshold-offset-db"))
                .collect::<Vec<_>>()
        };
        assert_eq!(offset_args(-2.0), vec!["--busy-threshold-offset-db=-2.0".to_string()]);
        assert_eq!(offset_args(2.5), vec!["--busy-threshold-offset-db=2.5".to_string()]);
        // Hand-edited garbage must never reach the daemon (an infinite offset would disable BUSY).
        for bad in [f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
            assert!(offset_args(bad).is_empty(), "{bad}");
        }
        // Tiny offsets are "unset".
        assert!(offset_args(0.0).is_empty() && offset_args(0.005).is_empty());
    }

    #[test]
    fn tci_settings_round_trip_and_reach_daemon() {
        let cfg = ClientConfig {
            ptt_kind: PttKind::Tci,
            tci_host: "192.0.2.10".into(),
            tci_port: 40002,
            tci_receiver: 1,
            ..Default::default()
        };
        let cfg: ClientConfig = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        let args = build_daemon_args(&cfg, None);
        for (key, value) in [("--ptt", "tci"), ("--tci-host", "192.0.2.10"), ("--tci-port", "40002"), ("--tci-receiver", "1")] {
            assert!(args.windows(2).any(|pair| pair[0] == key && pair[1] == value));
        }
        assert!(!args.iter().any(|arg| arg == "--freq-hz"));
    }

    #[test]
    fn tci_audio_routes_without_soundcard_arguments_even_with_legacy_udp_setting() {
        let cfg = ClientConfig {
            ptt_kind: PttKind::TciAudio, audio_backend: "udp".into(),
            audio_in: "Old DAX RX".into(), audio_out: "Old DAX TX".into(),
            tci_host: "192.0.2.10".into(), tci_receiver: 1, ..Default::default()
        };
        let cfg: ClientConfig = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        let args = build_daemon_args(&cfg, None);
        assert!(args.windows(2).any(|p| p[0] == "--backend" && p[1] == "tci"));
        assert!(args.windows(2).any(|p| p[0] == "--ptt" && p[1] == "tci-audio"));
        assert!(!args.iter().any(|p| matches!(p.as_str(), "--audio-in" | "--audio-out" | "--freq-hz")));
        assert!(cfg.uses_cat_dial_freq());
    }

    #[test]
    fn manual_freq_flag_omitted_for_cat_modes_and_passed_for_vox_rts_udp() {
        let mut cfg = ClientConfig {
            manual_freq_hz: 14_115_000.0,
            ..Default::default()
        };

        for cat_kind in [PttKind::TciAudio, PttKind::Tci, PttKind::Rigctld, PttKind::Flrig, PttKind::Civ, PttKind::Kenwood] {
            cfg.ptt_kind = cat_kind;
            cfg.audio_backend = "sounddevice".into();
            let args = build_daemon_args(&cfg, None);
            assert!(!args.iter().any(|a| a == "--freq-hz"), "unexpected --freq-hz for {cat_kind:?}");
        }

        for non_cat in [PttKind::Vox, PttKind::Rts, PttKind::Dtr] {
            cfg.ptt_kind = non_cat;
            cfg.audio_backend = "sounddevice".into();
            let args = build_daemon_args(&cfg, None);
            assert!(args.windows(2).any(|w| w[0] == "--freq-hz" && w[1] == "14115000"));
        }

        cfg.ptt_kind = PttKind::Rigctld;
        cfg.audio_backend = "udp".into();
        let args = build_daemon_args(&cfg, None);
        assert!(args.windows(2).any(|w| w[0] == "--freq-hz" && w[1] == "14115000"));
    }

    #[test]
    fn pskreporter_daemon_args_omitted_by_default_and_passed_when_enabled() {
        let mut cfg = ClientConfig::default();
        let default_args = build_daemon_args(&cfg, None);
        assert!(
            !default_args.iter().any(|a| a.starts_with("--pskreporter")),
            "default config must not enable PSKReporter: {default_args:?}"
        );

        // Enabling falls back to qsl_ant and qsl_rig when pskreporter_* are blank
        cfg.pskreporter_enabled = true;
        cfg.qsl_ant = "40/20m Dipole".into();
        cfg.qsl_rig = "IC-7300".into();
        let args = build_daemon_args(&cfg, None);
        assert!(args.iter().any(|a| a == "--pskreporter"));
        assert!(args.iter().any(|a| a == "--pskreporter-host=report.pskreporter.info"));
        assert!(args.iter().any(|a| a == "--pskreporter-port=4739"));
        assert!(!args.iter().any(|a| a.starts_with("--pskreporter-mode")));
        assert!(args.iter().any(|a| a == "--pskreporter-antenna=40/20m Dipole"));
        assert!(args.iter().any(|a| a == "--pskreporter-rig=IC-7300"));
        assert!(!args.iter().any(|a| a == "--pskreporter-include-hdr-only"));

        // Explicit antenna/rig/host/port/mode and include_hdr_only override defaults & QSL fallbacks,
        // and hyphen-leading / control-char text is sanitized and passed safely via `--flag=value`.
        cfg.pskreporter_antenna = "-3 dB\r\nloop\0".into();
        cfg.pskreporter_rig = "Flex 6400".into();
        cfg.pskreporter_host = "127.0.0.1".into();
        cfg.pskreporter_port = 14739;
        cfg.pskreporter_mode = "OHF2800".into();
        cfg.pskreporter_include_hdr_only = true;
        let args2 = build_daemon_args(&cfg, None);
        assert!(args2.iter().any(|a| a == "--pskreporter-host=127.0.0.1"));
        assert!(args2.iter().any(|a| a == "--pskreporter-port=14739"));
        assert!(args2.iter().any(|a| a == "--pskreporter-mode=OHF2800"));
        assert!(args2.iter().any(|a| a == "--pskreporter-antenna=-3 dB  loop"));
        assert!(args2.iter().any(|a| a == "--pskreporter-rig=Flex 6400"));
        assert!(args2.iter().any(|a| a == "--pskreporter-include-hdr-only"));
    }

    #[test]
    fn pskreporter_omitted_for_udp_live_target_but_allowed_for_loopback() {
        let mut cfg = ClientConfig {
            audio_backend: "udp".into(),
            pskreporter_enabled: true,
            ..Default::default()
        };
        let live_args = build_daemon_args(&cfg, None);
        assert!(
            !live_args.iter().any(|a| a.starts_with("--pskreporter")),
            "udp backend with default live host must omit --pskreporter*: {live_args:?}"
        );

        cfg.pskreporter_host = "127.0.0.1".into();
        let loopback_args = build_daemon_args(&cfg, None);
        assert!(loopback_args.iter().any(|a| a == "--pskreporter"));
        assert!(loopback_args
            .iter()
            .any(|a| a == "--pskreporter-host=127.0.0.1"));
    }

    #[test]
    fn pskreporter_udp_skip_notice_emitted_only_when_udp_blocks_live_target() {
        let mut cfg = ClientConfig {
            audio_backend: "udp".into(),
            pskreporter_enabled: true,
            ..Default::default()
        };
        assert_eq!(
            pskreporter_udp_skip_notice(&cfg).as_deref(),
            Some("[supervisor] PSKReporter: live reporting skipped on simulated UDP backend; use a loopback/custom host to test")
        );

        cfg.pskreporter_enabled = false;
        assert_eq!(pskreporter_udp_skip_notice(&cfg), None);

        cfg.pskreporter_enabled = true;
        cfg.pskreporter_host = "127.0.0.1".into();
        assert_eq!(pskreporter_udp_skip_notice(&cfg), None);

        cfg.pskreporter_host.clear();
        cfg.audio_backend = "sounddevice".into();
        assert_eq!(pskreporter_udp_skip_notice(&cfg), None);
    }

    #[test]
    fn tnc_vara_version_flag_omitted_when_blank_and_passed_when_set() {
        let mut cfg = ClientConfig {
            winlink_enabled: true,
            ..Default::default()
        };
        let args_default = build_daemon_args(&cfg, None);
        assert!(!args_default.iter().any(|a| a == "--tnc-vara-version"));

        cfg.tnc_vara_version = "4.9.5".into();
        let args_custom = build_daemon_args(&cfg, None);
        assert!(args_custom
            .windows(2)
            .any(|w| w[0] == "--tnc-vara-version" && w[1] == "4.9.5"));

        cfg.winlink_enabled = false;
        let args_disabled = build_daemon_args(&cfg, None);
        assert!(!args_disabled.iter().any(|a| a == "--tnc-vara-version"));
    }

    #[test]
    fn igate_flags_default_off_and_never_emit_passcode() {
        let mut cfg = ClientConfig::default();
        let def = build_daemon_args(&cfg, None);
        assert!(def.iter().any(|a| a == "--no-aprs-igate"));
        assert!(def.iter().any(|a| a == "--no-sondehub"));
        assert!(def.iter().any(|a| a == "--no-pskreporter-ohfd"));
        assert!(!def.iter().any(|a| a.contains("passcode")));

        cfg.aprs_igate_enabled = true;
        cfg.aprs_host = "127.0.0.1".into();
        cfg.aprs_port = 14581;
        cfg.sondehub_enabled = true;
        cfg.pskreporter_ohfd_enabled = true;
        let on = build_daemon_args(&cfg, None);
        assert!(on.iter().any(|a| a == "--aprs-igate"));
        assert!(on.iter().any(|a| a == "--aprs-host=127.0.0.1"));
        assert!(on.iter().any(|a| a == "--aprs-port=14581"));
        assert!(on.iter().any(|a| a == "--sondehub"));
        assert!(on.iter().any(|a| a == "--pskreporter-ohfd"));
        assert!(!on.iter().any(|a| a.contains("passcode")));
    }

    #[test]
    fn failed_wav_cap_passed_when_save_failed_wavs_enabled() {
        let mut cfg = ClientConfig {
            log_dir: "/tmp/ohf_logs".into(),
            save_failed_wavs: true,
            ..ClientConfig::default()
        };

        // Default cap (100) is passed alongside --save-failed-wavs.
        let def_args = build_daemon_args(&cfg, None);
        assert!(def_args.iter().any(|a| a == "--save-failed-wavs"));
        assert!(
            def_args
                .windows(2)
                .any(|w| w[0] == "--max-failed-wavs" && w[1] == "100"),
            "{def_args:?}"
        );

        // Unlimited (0) is passed explicitly as "--max-failed-wavs 0".
        cfg.max_failed_wavs = 0;
        let unlim_args = build_daemon_args(&cfg, None);
        assert!(unlim_args.iter().any(|a| a == "--save-failed-wavs"));
        assert!(
            unlim_args
                .windows(2)
                .any(|w| w[0] == "--max-failed-wavs" && w[1] == "0"),
            "{unlim_args:?}"
        );

        // When save_failed_wavs is false, neither flag is emitted.
        cfg.save_failed_wavs = false;
        let off_args = build_daemon_args(&cfg, None);
        assert!(!off_args.iter().any(|a| a == "--save-failed-wavs"));
        assert!(!off_args.iter().any(|a| a == "--max-failed-wavs"));
    }

    #[test]
    fn daemon_job_is_not_kill_on_close_so_stdin_deadman_can_unkey() {
        // A kill-on-close job would TerminateProcess ohf-modemd the instant ohf-gui crashes,
        // before its stdin-EOF dead-man can drop PTT (stuck CAT-keyed transmitter).
        assert_eq!(
            daemon_job_limit_flags() & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            0,
            "supervised daemon job must not kill on close"
        );
    }

    #[test]
    fn wait_for_ports_released_blocks_until_listener_closes() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        // While still bound, a tiny timeout must report false (port still held).
        assert!(!wait_for_ports_released(&[port], Duration::from_millis(60)));
        let dropper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            drop(listener);
        });
        assert!(
            wait_for_ports_released(&[port, 0], Duration::from_secs(2)),
            "port should be detected as released once the previous listener drops"
        );
        dropper.join().unwrap();
    }
}
