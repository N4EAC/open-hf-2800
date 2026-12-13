//! Command-line arguments for `ohf-tui`.

use clap::Parser;
use ohf_app::{ClientConfig, DaemonMode};
use ohf_proto::{DEFAULT_API_PORT, DEFAULT_TELEMETRY_PORT};

/// Keyboard-first native terminal UI for `open-hf-2800`.
///
/// By default, `ohf-tui` attaches to an already-running `ohf-modemd` daemon
/// (such as a headless Raspberry Pi systemd service) without disturbing it on
/// exit. Pass `--local` to spawn and supervise a local `ohf-modemd` using your
/// saved profile config.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "ohf-tui",
    version,
    about = "Native terminal UI (ratatui) for open-hf-2800"
)]
pub struct CliArgs {
    /// Launch and supervise a local `ohf-modemd` process using profile config.
    #[arg(long)]
    pub local: bool,

    /// Daemon host when attaching remotely (ignored when `--local` is set).
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,

    /// Daemon JSON control API port when attaching remotely.
    #[arg(long, default_value_t = DEFAULT_API_PORT)]
    pub api_port: u16,

    /// Daemon binary OHFT telemetry port when attaching remotely.
    #[arg(long, default_value_t = DEFAULT_TELEMETRY_PORT)]
    pub telemetry_port: u16,

    /// Named configuration profile (shares `client_<profile>.toml` with `ohf-gui`).
    #[arg(short = 'p', long)]
    pub profile: Option<String>,

    /// Maximum terminal redraw / spectrum refresh rate in Hz (2..=30, default 12).
    #[arg(long, default_value_t = 12)]
    pub fps: u16,

    /// Start with the compact RF spectrum & audio meter deck collapsed (toggle with F2).
    #[arg(long)]
    pub no_rf_deck: bool,
}

impl CliArgs {
    /// Effective clamped terminal redraw rate in Hz.
    pub fn clamped_fps(&self) -> u16 {
        self.fps.clamp(2, 30)
    }

    /// Apply CLI overrides onto a loaded `ClientConfig`.
    pub fn apply_to_config(&self, cfg: &mut ClientConfig) {
        if self.local {
            cfg.daemon_mode = DaemonMode::ManagedLocal;
        } else {
            cfg.daemon_mode = DaemonMode::Remote;
            cfg.remote_host = self.host.trim().to_owned();
            if cfg.remote_host.is_empty() {
                cfg.remote_host = "127.0.0.1".into();
            }
            cfg.remote_api_port = self.api_port;
            cfg.remote_telemetry_port = self.telemetry_port;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_cli_attaches_to_local_daemon_remotely() {
        let cli = CliArgs::parse_from(["ohf-tui"]);
        assert!(!cli.local);
        assert_eq!(cli.host, "127.0.0.1");
        assert_eq!(cli.api_port, DEFAULT_API_PORT);
        assert_eq!(cli.telemetry_port, DEFAULT_TELEMETRY_PORT);
        assert_eq!(cli.clamped_fps(), 12);
        let mut cfg = ClientConfig::default();
        assert_eq!(cfg.daemon_mode, DaemonMode::ManagedLocal);
        cli.apply_to_config(&mut cfg);
        assert_eq!(cfg.daemon_mode, DaemonMode::Remote);
        assert_eq!(cfg.remote_host, "127.0.0.1");
    }

    #[test]
    fn local_flag_switches_to_managed_local_and_clamps_fps() {
        let cli = CliArgs::parse_from([
            "ohf-tui",
            "--local",
            "--profile",
            "field",
            "--fps",
            "120",
            "--no-rf-deck",
        ]);
        assert!(cli.local);
        assert_eq!(cli.profile.as_deref(), Some("field"));
        assert_eq!(cli.clamped_fps(), 30);
        assert!(cli.no_rf_deck);
        let mut cfg = ClientConfig {
            daemon_mode: DaemonMode::Remote,
            ..ClientConfig::default()
        };
        cli.apply_to_config(&mut cfg);
        assert_eq!(cfg.daemon_mode, DaemonMode::ManagedLocal);
    }

    #[test]
    fn remote_host_and_ports_override_config() {
        let cli = CliArgs::parse_from([
            "ohf-tui",
            "--host",
            "10.0.0.42",
            "--api-port",
            "7450",
            "--telemetry-port",
            "7451",
            "--fps",
            "1",
        ]);
        assert_eq!(cli.clamped_fps(), 2);
        let mut cfg = ClientConfig::default();
        cli.apply_to_config(&mut cfg);
        assert_eq!(cfg.daemon_mode, DaemonMode::Remote);
        assert_eq!(cfg.remote_host, "10.0.0.42");
        assert_eq!(cfg.remote_api_port, 7450);
        assert_eq!(cfg.remote_telemetry_port, 7451);
    }
}
