//! PSKReporter rules shared by `ohf-modemd` (the reporter) and `ohf-app` (Setup + supervisor),
//! so the daemon and its frontends can never disagree about them.

/// Live PSKReporter IPFIX/UDP collector.
pub const DEFAULT_HOST: &str = "report.pskreporter.info";
pub const DEFAULT_PORT: u16 = 4739;

/// Returns `true` when simulated `--backend udp` should skip live PSKReporter reporting.
///
/// Only blocks when `backend` is `"udp"` (case-insensitive, trimmed) and the effective target
/// is the live PSKReporter service (`report.pskreporter.info`, or an empty host which defaults
/// to it, ignoring case and any trailing DNS dot) on port `4739` (or `0`, which defaults to it).
/// Non-UDP backends, loopback or custom test hosts, and other ports (such as the diagnostic
/// test port `14739`) return `false`.
pub fn udp_backend_blocks_live_reporting(backend: &str, host: &str, port: u16) -> bool {
    if !backend.trim().eq_ignore_ascii_case("udp") {
        return false;
    }
    let effective_port = if port == 0 { DEFAULT_PORT } else { port };
    if effective_port != DEFAULT_PORT {
        return false;
    }
    let norm_host = host.trim().trim_end_matches('.');
    norm_host.is_empty() || norm_host.eq_ignore_ascii_case(DEFAULT_HOST)
}

/// Validate a Maidenhead locator and return the 4- or 6-character form PSKReporter uses
/// (`CN85` or `CN85ab`), or an empty string if it is not a valid locator.
///
/// 8- and 10-character locators (`CN85ab12`, `CN85ab12cd`) are valid and are truncated to
/// 6 characters rather than rejected.
pub fn normalize_grid(raw: &str) -> String {
    let b = raw.trim().as_bytes();
    if !matches!(b.len(), 4 | 6 | 8 | 10) {
        return String::new();
    }
    let field_ok = |c: u8| matches!(c.to_ascii_uppercase(), b'A'..=b'R');
    let sub_ok = |c: u8| matches!(c.to_ascii_uppercase(), b'A'..=b'X');
    let digit_ok = |c: u8| c.is_ascii_digit();
    if !(field_ok(b[0]) && field_ok(b[1]) && digit_ok(b[2]) && digit_ok(b[3])) {
        return String::new();
    }
    if b.len() >= 6 && !(sub_ok(b[4]) && sub_ok(b[5])) {
        return String::new();
    }
    if b.len() >= 8 && !(digit_ok(b[6]) && digit_ok(b[7])) {
        return String::new();
    }
    if b.len() == 10 && !(sub_ok(b[8]) && sub_ok(b[9])) {
        return String::new();
    }
    let mut out = String::with_capacity(6);
    out.push(b[0].to_ascii_uppercase() as char);
    out.push(b[1].to_ascii_uppercase() as char);
    out.push(b[2] as char);
    out.push(b[3] as char);
    if b.len() >= 6 {
        out.push(b[4].to_ascii_lowercase() as char);
        out.push(b[5].to_ascii_lowercase() as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udp_backend_blocks_live_reporting_truth_table() {
        assert!(udp_backend_blocks_live_reporting("udp", DEFAULT_HOST, DEFAULT_PORT));
        assert!(udp_backend_blocks_live_reporting(" UDP ", "REPORT.PSKREPORTER.INFO.", 4739));
        assert!(udp_backend_blocks_live_reporting("udp", "", 4739));
        assert!(udp_backend_blocks_live_reporting("udp", "   ", 0));
        assert!(!udp_backend_blocks_live_reporting("udp", "127.0.0.1", 4739));
        assert!(!udp_backend_blocks_live_reporting("udp", "::1", 4739));
        assert!(!udp_backend_blocks_live_reporting("udp", "localhost", 4739));
        assert!(!udp_backend_blocks_live_reporting("udp", DEFAULT_HOST, 14739));
        assert!(!udp_backend_blocks_live_reporting("sounddevice", DEFAULT_HOST, DEFAULT_PORT));
        assert!(!udp_backend_blocks_live_reporting("sounddevice", "", 4739));
    }

    #[test]
    fn normalize_grid_accepts_4_to_10_chars_and_truncates_to_6() {
        assert_eq!(normalize_grid("cn85"), "CN85");
        assert_eq!(normalize_grid(" cn85AB "), "CN85ab");
        assert_eq!(normalize_grid("CN85ab12"), "CN85ab");
        assert_eq!(normalize_grid("CN85ab12CD"), "CN85ab");
        for bad in ["", "CN8", "CN85a", "SN85", "CN85zz", "CN85ab1", "CN85abXY", "CN85ab12z", "CN85ab12ZZ"] {
            assert_eq!(normalize_grid(bad), "", "{bad} must be rejected");
        }
    }
}
