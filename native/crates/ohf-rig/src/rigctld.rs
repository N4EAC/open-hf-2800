//! Optional managed Hamlib `rigctld` child process (`--rigctld-managed`).
//!
//! Port of `modem/open_hf_l2/rigctld_manager.py`: spawns `rigctld` with explicit model, rig path,
//! and listen port, logs stdout/stderr, auto-restarts with exponential backoff (2..30 s), reuses
//! an already-listening `rigctld` on the target port, and cleanly terminates the child on drop.

use std::io::{BufRead, BufReader};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Locate `rigctld` (explicit path, sibling `hamlib/rigctld[.exe]`, or `PATH`).
pub fn find_rigctld(explicit: &str) -> Option<PathBuf> {
    let trimmed = explicit.trim();
    if !trimmed.is_empty() {
        let p = PathBuf::from(trimmed);
        return p.is_file().then_some(p);
    }
    let exe_name = if cfg!(windows) {
        "rigctld.exe"
    } else {
        "rigctld"
    };
    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            let cand = dir.join("hamlib").join(exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Build the `rigctld` command-line arguments (matching `rigctld_manager.py`).
pub fn build_rigctld_args(
    model: u32,
    rig_path: &str,
    listen_port: u16,
    serial_speed: u32,
    listen_host: &str,
) -> Vec<String> {
    let mut args = vec!["-m".into(), model.to_string()];
    if !rig_path.trim().is_empty() {
        args.push("-r".into());
        args.push(rig_path.trim().to_owned());
    }
    if serial_speed > 0 {
        args.push("-s".into());
        args.push(serial_speed.to_string());
    }
    args.push("-t".into());
    args.push(listen_port.to_string());
    args.push("-T".into());
    args.push(listen_host.to_owned());
    args
}

/// Return `true` if a TCP server is accepting connections on `host:port`.
pub fn port_is_listening(host: &str, port: u16, timeout: Duration) -> bool {
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    let list: Vec<SocketAddr> = addrs.collect();
    for addr in list {
        if TcpStream::connect_timeout(&addr, timeout).is_ok() {
            return true;
        }
    }
    false
}

#[cfg(windows)]
fn configure_child_platform(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(target_os = "linux")]
fn configure_child_platform(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    // Ask the kernel to send SIGTERM to rigctld if the parent daemon dies unexpectedly (e.g. SIGKILL).
    // SAFETY: `prctl(PR_SET_PDEATHSIG, SIGTERM)` is async-signal-safe and takes no heap allocations.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
}

#[cfg(all(not(windows), not(target_os = "linux")))]
fn configure_child_platform(_cmd: &mut Command) {}

/// Windows Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so managed `rigctld.exe` exits
/// automatically if `ohf-modemd.exe` is hard-killed or crashes (matches `rigctld_manager.py`).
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
    fn create_kill_on_close() -> Option<Self> {
        use std::ffi::c_void;
        use std::mem::{size_of, zeroed};

        const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
        const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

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
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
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
    fn create_kill_on_close() -> Option<Self> {
        None
    }

    fn assign_child(&self, _child: &Child) {}
}

pub struct ManagedRigctld {
    exe: PathBuf,
    args: Vec<String>,
    listen_host: String,
    listen_port: u16,
    stopping: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    win_job: Arc<Mutex<Option<WinJobGuard>>>,
    log: Arc<dyn Fn(String) + Send + Sync>,
    external_flag: Arc<AtomicBool>,
    pub external: bool,
}

impl ManagedRigctld {
    pub fn new(
        exe: impl AsRef<Path>,
        model: u32,
        rig_path: &str,
        listen_port: u16,
        serial_speed: u32,
        listen_host: &str,
        log: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ) -> Self {
        let log_fn = log.unwrap_or_else(|| Arc::new(|line: String| println!("{line}")));
        Self {
            exe: exe.as_ref().to_path_buf(),
            args: build_rigctld_args(model, rig_path, listen_port, serial_speed, listen_host),
            listen_host: listen_host.to_owned(),
            listen_port,
            stopping: Arc::new(AtomicBool::new(false)),
            child: Arc::new(Mutex::new(None)),
            win_job: Arc::new(Mutex::new(WinJobGuard::create_kill_on_close())),
            log: log_fn,
            external_flag: Arc::new(AtomicBool::new(false)),
            external: false,
        }
    }

    /// True if currently relying on an external (unowned) `rigctld` listener on `listen_port`.
    pub fn is_external(&self) -> bool {
        self.external_flag.load(Ordering::SeqCst)
    }

    fn spawn_once(
        exe: &Path,
        args: &[String],
        win_job: &Arc<Mutex<Option<WinJobGuard>>>,
        log: &Arc<dyn Fn(String) + Send + Sync>,
    ) -> std::io::Result<Child> {
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_child_platform(&mut cmd);
        let mut child = cmd.spawn()?;
        if let Some(ref job) = *win_job.lock().unwrap() {
            job.assign_child(&child);
        }
        if let Some(stdout) = child.stdout.take() {
            let log_c = Arc::clone(log);
            let _ = thread::Builder::new()
                .name("ohf-rigctld-out".into())
                .spawn(move || {
                    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                        let t = line.trim_end();
                        if !t.is_empty() {
                            log_c(format!("[rigctld] {t}"));
                        }
                    }
                });
        }
        if let Some(stderr) = child.stderr.take() {
            let log_c = Arc::clone(log);
            let _ = thread::Builder::new()
                .name("ohf-rigctld-err".into())
                .spawn(move || {
                    for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                        let t = line.trim_end();
                        if !t.is_empty() {
                            log_c(format!("[rigctld] {t}"));
                        }
                    }
                });
        }
        Ok(child)
    }

    /// Start `rigctld` (or adopt an external listener on `listen_port`). Waits up to `wait_sec`.
    ///
    /// Even when an external `rigctld` is adopted at startup, the supervisor thread keeps watching
    /// `listen_port`: it never stops an unowned external `rigctld`, but if that external listener
    /// disappears while `ohf-modemd` is still running, the supervisor automatically starts a
    /// managed `rigctld` to restore CAT/PTT.
    pub fn start(&mut self, wait_sec: f64) -> bool {
        let mut ready = false;
        let adopted_external =
            port_is_listening(&self.listen_host, self.listen_port, Duration::from_millis(300));
        if adopted_external {
            self.external = true;
            self.external_flag.store(true, Ordering::SeqCst);
            (self.log)(format!(
                "[rigctld] Port {} is already in use; using the rigctld that is already running instead of starting one (will take over if it exits).",
                self.listen_port
            ));
            ready = true;
        } else {
            self.external = false;
            self.external_flag.store(false, Ordering::SeqCst);
            (self.log)(format!(
                "[rigctld] Starting: {} {}",
                self.exe.display(),
                self.args.join(" ")
            ));
            {
                let mut g = self.child.lock().unwrap();
                if self.stopping.load(Ordering::SeqCst) {
                    return false;
                }
                match Self::spawn_once(&self.exe, &self.args, &self.win_job, &self.log) {
                    Ok(c) => *g = Some(c),
                    Err(e) => {
                        (self.log)(format!("[rigctld] Failed to start: {e}"));
                        return false;
                    }
                }
            }
            let deadline = Instant::now() + Duration::from_secs_f64(wait_sec.max(0.1));
            while Instant::now() < deadline && !self.stopping.load(Ordering::SeqCst) {
                if port_is_listening(&self.listen_host, self.listen_port, Duration::from_millis(200))
                {
                    (self.log)(format!(
                        "[rigctld] Listening on {}:{}",
                        self.listen_host, self.listen_port
                    ));
                    ready = true;
                    break;
                }
                let exited = {
                    let mut g = self.child.lock().unwrap();
                    if let Some(ref mut c) = *g {
                        match c.try_wait() {
                            Ok(Some(st)) => Some(st),
                            _ => None,
                        }
                    } else {
                        None
                    }
                };
                if let Some(st) = exited {
                    (self.log)(format!("[rigctld] Exited during start-up with {st}"));
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }

        if !self.stopping.load(Ordering::SeqCst) {
            let exe = self.exe.clone();
            let args = self.args.clone();
            let host = self.listen_host.clone();
            let port = self.listen_port;
            let stopping = Arc::clone(&self.stopping);
            let child = Arc::clone(&self.child);
            let win_job = Arc::clone(&self.win_job);
            let log = Arc::clone(&self.log);
            let external_flag = Arc::clone(&self.external_flag);
            let _ = thread::Builder::new()
                .name("ohf-rigctld-supervisor".into())
                .spawn(move || {
                    let mut backoff = 2.0_f64;
                    let mut started: Option<Instant> = if adopted_external {
                        None
                    } else {
                        Some(Instant::now())
                    };
                    let mut ext_miss_count: u32 = 0;
                    while !stopping.load(Ordering::SeqCst) {
                        let (has_child, exited) = {
                            let mut g = child.lock().unwrap();
                            match g.as_mut() {
                                Some(c) => match c.try_wait() {
                                    Ok(Some(st)) => {
                                        *g = None;
                                        (true, Some(st))
                                    }
                                    _ => (true, None),
                                },
                                None => (false, None),
                            }
                        };

                        if !has_child && external_flag.load(Ordering::SeqCst) {
                            // Watching an adopted external rigctld: never kill it, but start a
                            // managed replacement if the port goes silent for 2 consecutive checks.
                            // Poll every 3 s while healthy (limits connect/EOF churn on external
                            // rigctld / proxies) and confirm a miss after 1 s.
                            if port_is_listening(&host, port, Duration::from_millis(300)) {
                                ext_miss_count = 0;
                                for _ in 0..15 {
                                    if stopping.load(Ordering::SeqCst) {
                                        return;
                                    }
                                    thread::sleep(Duration::from_millis(200));
                                }
                                continue;
                            }
                            ext_miss_count = ext_miss_count.saturating_add(1);
                            if ext_miss_count < 2 {
                                for _ in 0..5 {
                                    if stopping.load(Ordering::SeqCst) {
                                        return;
                                    }
                                    thread::sleep(Duration::from_millis(200));
                                }
                                continue;
                            }
                            ext_miss_count = 0;
                            let mut g = child.lock().unwrap();
                            if stopping.load(Ordering::SeqCst) {
                                return;
                            }
                            if port_is_listening(&host, port, Duration::from_millis(300)) {
                                continue;
                            }
                            external_flag.store(false, Ordering::SeqCst);
                            log(format!(
                                "[rigctld] Adopted external rigctld on {host}:{port} disappeared; starting managed rigctld: {} {}",
                                exe.display(),
                                args.join(" ")
                            ));
                            match Self::spawn_once(&exe, &args, &win_job, &log) {
                                Ok(c) => {
                                    *g = Some(c);
                                    started = Some(Instant::now());
                                    backoff = 2.0;
                                }
                                Err(e) => {
                                    log(format!(
                                        "[rigctld] Managed takeover failed ({e}); retrying in {backoff:.0} s"
                                    ));
                                }
                            }
                            continue;
                        }

                        if !has_child {
                            // Previous managed spawn/takeover failed (`external_flag == false`):
                            // retry with exponential backoff instead of treating as external watch.
                            let wake = Instant::now() + Duration::from_secs_f64(backoff);
                            while Instant::now() < wake {
                                if stopping.load(Ordering::SeqCst) {
                                    return;
                                }
                                thread::sleep(Duration::from_millis(200));
                            }
                            backoff = (backoff * 2.0).min(30.0);
                            let mut g = child.lock().unwrap();
                            if stopping.load(Ordering::SeqCst) {
                                return;
                            }
                            if port_is_listening(&host, port, Duration::from_millis(300)) {
                                external_flag.store(true, Ordering::SeqCst);
                                ext_miss_count = 0;
                                log(format!(
                                    "[rigctld] Port {port} is now served externally; adopting it and watching for exit."
                                ));
                                continue;
                            }
                            match Self::spawn_once(&exe, &args, &win_job, &log) {
                                Ok(c) => {
                                    *g = Some(c);
                                    external_flag.store(false, Ordering::SeqCst);
                                    started = Some(Instant::now());
                                    backoff = 2.0;
                                }
                                Err(e) => {
                                    log(format!(
                                        "[rigctld] Managed restart failed ({e}); retrying in {backoff:.0} s"
                                    ));
                                }
                            }
                            continue;
                        }

                        let Some(st) = exited else {
                            thread::sleep(Duration::from_millis(500));
                            continue;
                        };
                        if let Some(t0) = started {
                            if t0.elapsed() > Duration::from_secs(30) {
                                backoff = 2.0;
                            }
                        }
                        started = None;
                        if stopping.load(Ordering::SeqCst) {
                            return;
                        }
                        log(format!(
                            "[rigctld] Exited with {st}; restarting in {backoff:.0} s"
                        ));
                        let wake = Instant::now() + Duration::from_secs_f64(backoff);
                        while Instant::now() < wake {
                            if stopping.load(Ordering::SeqCst) {
                                return;
                            }
                            thread::sleep(Duration::from_millis(200));
                        }
                        backoff = (backoff * 2.0).min(30.0);
                        let mut g = child.lock().unwrap();
                        if stopping.load(Ordering::SeqCst) {
                            return;
                        }
                        if port_is_listening(&host, port, Duration::from_millis(300)) {
                            external_flag.store(true, Ordering::SeqCst);
                            ext_miss_count = 0;
                            log(format!(
                                "[rigctld] Port {port} is now served externally; adopting it and watching for exit."
                            ));
                            continue;
                        }
                        match Self::spawn_once(&exe, &args, &win_job, &log) {
                            Ok(c) => {
                                *g = Some(c);
                                external_flag.store(false, Ordering::SeqCst);
                                started = Some(Instant::now());
                            }
                            Err(e) => {
                                log(format!("[rigctld] Restart failed: {e}"));
                            }
                        }
                    }
                });
        }
        ready
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let mut g = self.child.lock().unwrap();
        // Never kill an unowned external rigctld: `self.child` is only `Some` for a child we spawned.
        if let Some(mut c) = g.take() {
            if c.try_wait().ok().flatten().is_none() {
                let _ = c.kill();
                let _ = c.wait();
                (self.log)("[rigctld] Stopped".into());
            }
        }
        *self.win_job.lock().unwrap() = None;
    }
}

impl Drop for ManagedRigctld {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn external_rigctld_is_adopted_never_stopped_and_triggers_takeover_when_gone() {
        let ext_listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
        let port = ext_listener.local_addr().unwrap().port();
        let logs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let logs_c = Arc::clone(&logs);
        let log_cb: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |line| {
            logs_c.lock().unwrap().push(line);
        });

        // Point exe at a nonexistent path so any takeover attempt logs cleanly without spawning a real process.
        let fake_exe = std::env::temp_dir().join("ohf_nonexistent_rigctld_for_test");
        let mut mgr = ManagedRigctld::new(
            &fake_exe,
            2036,
            "",
            port,
            0,
            "127.0.0.1",
            Some(log_cb),
        );
        assert!(mgr.start(0.5), "should adopt already-listening external rigctld");
        assert!(mgr.external && mgr.is_external());

        // Dropping the external listener simulates the external rigctld crashing/exiting.
        drop(ext_listener);

        let deadline = Instant::now() + Duration::from_secs(7);
        let mut saw_takeover = false;
        while Instant::now() < deadline {
            if logs
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("Adopted external rigctld") && l.contains("disappeared"))
            {
                saw_takeover = true;
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        assert!(
            saw_takeover,
            "supervisor must detect adopted external rigctld disappearing and attempt managed takeover; logs={:?}",
            logs.lock().unwrap()
        );
        assert!(
            !mgr.is_external(),
            "after takeover starts, supervisor must leave external-watch mode so retries use managed backoff"
        );
        mgr.stop();
    }

    #[test]
    fn stop_never_disturbs_adopted_external_listener() {
        let ext_listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
        let port = ext_listener.local_addr().unwrap().port();
        let fake_exe = std::env::temp_dir().join("ohf_nonexistent_rigctld_for_test");
        let mut mgr = ManagedRigctld::new(
            &fake_exe,
            2036,
            "",
            port,
            0,
            "127.0.0.1",
            Some(Arc::new(|_| {})),
        );
        assert!(mgr.start(0.5));
        assert!(mgr.is_external());
        mgr.stop();
        assert!(
            port_is_listening("127.0.0.1", port, Duration::from_millis(200)),
            "stopping ManagedRigctld must never stop an unowned external listener"
        );
        drop(ext_listener);
    }
}
