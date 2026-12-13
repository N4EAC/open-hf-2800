//! `ohf-tui` — Keyboard-first native terminal UI (`ratatui` + `crossterm`) for `open-hf-2800`.

mod app;
mod cli;
mod commands;
mod parity;
mod ui;

use std::io::{self, Stdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use crossterm::event::{self, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ohf_app::{AppController, ClientConfig, DaemonMode, UpdateState};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use crate::app::{ConnSettings, TuiApp};
use crate::cli::CliArgs;

/// Restore terminal state safely on normal exit, SIGTERM, or panic.
fn restore_terminal_state() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), LeaveAlternateScreen);
}

/// RAII terminal guard guaranteeing raw mode + alternate screen are always cleaned up.
struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(e) = execute!(stdout, EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(e);
        }
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(e) => {
                restore_terminal_state();
                return Err(e);
            }
        };
        terminal.clear()?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = self.terminal.show_cursor();
        restore_terminal_state();
    }
}

fn main() -> io::Result<()> {
    let cli = CliArgs::parse();

    let mut cfg = ClientConfig::load_profile(cli.profile.as_deref());
    // Remember the attach settings as saved on disk: CLI overrides apply to this session
    // only, and Setup save must not write them into the profile `ohf-gui` shares.
    let saved_conn = ConnSettings::from_config(&cfg);
    cli.apply_to_config(&mut cfg);
    let attach_banner = match cfg.daemon_mode {
        DaemonMode::Remote => format!(
            "Attaching to daemon at {}:{} (pass --local to supervise ohf-modemd).",
            cfg.remote_host, cfg.remote_api_port
        ),
        DaemonMode::ManagedLocal => "Launching supervised local ohf-modemd...".into(),
    };

    // A panic on the UI (main) thread ends the TUI, so restore the operator's terminal before
    // printing diagnostics. A panic on a background thread doesn't stop the draw loop: leaving
    // raw mode / the alternate screen then would leave the TUI drawing into a broken terminal.
    let main_thread = std::thread::current().id();
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == main_thread {
            restore_terminal_state();
        }
        prev_hook(info);
    }));

    let term_signal = Arc::new(AtomicBool::new(false));
    let sig_flag = Arc::clone(&term_signal);
    if let Err(e) = ctrlc::set_handler(move || {
        sig_flag.store(true, Ordering::SeqCst);
    }) {
        eprintln!("[ohf-tui] warning: failed to install signal handler: {e}");
    }

    let wake_dirty = Arc::new(AtomicBool::new(true));
    let wake_cb_flag = Arc::clone(&wake_dirty);
    let ctrl = Arc::new(AppController::with_profile(
        cfg,
        cli.profile.clone(),
        Arc::new(move || {
            wake_cb_flag.store(true, Ordering::Release);
        }),
    ));

    // Pace telemetry redraws so SSH / serial terminal bandwidth stays minimal.
    let min_frame_interval = Duration::from_secs_f64(1.0 / (cli.clamped_fps() as f64));
    // A detached relauncher can't bring a TUI back into this terminal, so updates just exit.
    ctrl.set_update_relaunch(false);
    let mut app = TuiApp::new(Arc::clone(&ctrl), !cli.no_rf_deck);
    app.saved_conn = saved_conn;
    app.set_notice(attach_banner, false);

    // Connect / launch daemon before entering alternate screen? Enter TUI first so errors display cleanly.
    let mut guard = TerminalGuard::enter()?;
    ctrl.start_or_connect();
    ctrl.check_for_updates(false);

    let mut last_draw = Instant::now() - min_frame_interval;
    let mut force_redraw = true;

    loop {
        if term_signal.load(Ordering::SeqCst) || app.should_quit {
            break;
        }
        if ctrl.state.lock().unwrap().update_restart_requested {
            break;
        }

        let now = Instant::now();
        let dirty = wake_dirty.load(Ordering::Acquire);
        if force_redraw || (dirty && now.duration_since(last_draw) >= min_frame_interval) {
            wake_dirty.store(false, Ordering::Release);
            force_redraw = false;
            last_draw = now;
            guard.terminal.draw(|f| ui::render(f, &app))?;
        }

        // Poll terminal input with short timeout so daemon wakes are responsive at low CPU.
        let poll_timeout = Duration::from_millis(40);
        if event::poll(poll_timeout)? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if app.handle_key(key) {
                        force_redraw = true;
                    }
                }
                Event::Resize(_, _) => {
                    force_redraw = true;
                }
                _ => {}
            }
        }
    }

    // Restore terminal BEFORE shutting down supervised daemon so any final messages are legible.
    drop(guard);
    ctrl.shutdown_managed_daemon_on_exit();
    let update_note = {
        let st = ctrl.state.lock().unwrap();
        match (&st.update_state, st.update_restart_requested) {
            (UpdateState::LaunchingInstaller { detail, .. }, true) => Some(detail.clone()),
            _ => None,
        }
    };
    if let Some(detail) = update_note {
        println!("[ohf-tui] {detail}");
    }
    Ok(())
}
