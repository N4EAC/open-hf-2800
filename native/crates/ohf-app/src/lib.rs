//! `ohf-app` — UI-agnostic client controller, daemon supervisor, ADIF logger & waterfall store.

pub mod adif;
pub mod audio_select;
pub mod client;
#[doc(hidden)]
pub mod testkit;
pub mod coaching;
pub mod config;
pub mod diagnostics;
pub mod parity;
pub mod profiles_sync;
pub mod qsl;
pub mod state;
pub mod supervisor;
pub mod updater;
pub mod waterfall;

pub use adif::{
    calling_preset_mode_badge, calling_preset_short_label, freq_to_band,
    parse_qsy_input_for_profile, parse_qsy_input_hz, QsoLogEntry, CALLING_BAND_PRESETS,
};
pub use parity::{verify_frontend_parity, FeatureSupport, FrontendParity, UiFeature};
pub use profiles_sync::{
    default_profiles_dir, parse_and_verify_manifest, sha256_hex, sync_verified_profiles_online,
    sync_verified_profiles_with_fetcher, verify_sha256_hex, ProfileSyncState,
    PROFILES_MANIFEST_URL, PROFILES_RAW_BASE_URL,
};
pub use coaching::{
    compute_passband_edges, if_rolloff_shape, summarize_channel_health, ChannelHealthSummary,
    CoachingMonitor, CoachingSnapshot, HealthLevel, IfFilterDetector, IfRolloffShape,
    NarrowFilterAlert, PassbandEdgeStats, SessionEfficiencySummary, TxDriveAlert,
};
pub use config::{
    ClientConfig, ColormapKind, DaemonMode, OhfdTxPowerMode, PttKind, DEFAULT_MAX_FAILED_WAVS,
    DEFAULT_RAPID_QSO_CQ,
};
pub use diagnostics::{
    build_github_issue_url, build_mailto_url, capture_diagnostics_snapshot,
    export_diagnostics_bundle, export_diagnostics_bundle_to, format_plain_summary,
    reports_dir, write_diagnostics_bundle, DiagnosticReportInput, DiagnosticsSnapshot,
    ExportedBundle, ReportKind, DEFAULT_REPORT_EMAIL,
};
pub use qsl::{
    build_qsl_context, ensure_qsl_templates_seeded, import_qsl_template, list_qsl_templates,
    load_qsl_template_text, render_qsl_for_state, render_qsl_template, QslRenderResult,
    QslTemplateEntry, AGENT_INSTRUCTIONS_FILENAME, AGENT_INSTRUCTIONS_MD,
    DEFAULT_QSL_TEMPLATE, DEFAULT_TEMPLATE_FILENAME,
};
pub use state::{
    dgram_state_from_link_status, format_rapid_qso_cq, format_rf_freq_mhz, sync_auto_cq_text,
    pack_file_stream_payload, rapid_qso_gear, read_bulletin_file, telemetry_wake_interval,
    AppController, AppState, AutoCqStatus, BulletinItem, ChatMessage, ChatTxStatus,
    ConnectionState, FileTransferItem, HeardEntry, OhfdRxRecord, PendingQsyConfirm,
    PendingQsyPrompt, QsoFeedItem, TalkgroupMessage, TelemetryWakePacer, TransferDir, NARROW_QSO_GEAR,
    SOFTWARE_RENDERER_MAX_WAKE_FPS,
};
pub use updater::{
    detect_install_kind, ApplyUpdateResult, InstallKind, LinuxPkgManager, ReleaseAsset,
    ReleaseInfo, UpdateCheckOutcome, UpdateState, CURRENT_VERSION, GITHUB_RELEASES_PAGE,
};
pub use waterfall::{
    colormap_rgb, downsample_u8_max, OhfdWaterfallStore, StampedOhfdTag, WaterfallStore,
    OHFD_WF_BINS, OHFD_WF_HISTORY_ROWS, WATERFALL_BINS, WATERFALL_HISTORY_ROWS,
};

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_proto::{dbfs_to_u8, FftRow, AUDIO_FS_HZ};

    /// Full `LinkStatus` with neutral values for tests (hoisted for reuse, PR #100 review).
    pub(crate) fn blank_link_status() -> ohf_proto::LinkStatus {
        ohf_proto::LinkStatus {
            callsign: "K5PO".into(),
            state: "IDLE".into(),
            peer: None,
            session_id: 0,
            last_disconnect_reason: None,
            tx_gear: "G2".into(),
            tx_bps: 700,
            narrow_only: false,
            narrow_locked: false,
            unattended: false,
            regulatory_blocks: 0,
            channel_busy: false,
            ignore_busy: false,
            session_carrier_hz: 1500.0,
            narrow_slots_hz: vec![],
            monitor_dgrams: false,
            dial_freq_hz: Some(14_115_000.0),
            cat_live: Some(true),
            cat_rig_model: Some(2036),
            cat_rig_name: Some("SmartSDR".into()),
            tx_waiting_busy: false,
            tx_waiting_desc: None,
            tx_waiting_sec: None,
            tx_hold: false,
            tx_expire_sec: None,
            busy_sensitivity: None,
            busy_threshold_offset_db: None,
            tx_pending: vec![],
            tx_history: vec![],
            rx_snr_db: None,
            rx_evm_db: None,
            tx_check: ohf_proto::TxCheckStatus {
                state: "waiting".into(),
                reports: 0,
                best_evm_db: None,
                best_peer: None,
                best_gear: None,
                best_utc: None,
                hint: None,
            },
            rx_cfo_hz: 0.0,
            hum_freq_hz: 0.0,
            delay_spread_ms: 0.0,
            doppler_coherence: 0.0,
            tx_queue_bytes: 0,
            pending_dgrams: 0,
            pending_beacons: 0,
            heard_count: 0,
            in_flight_seq: None,
            in_flight_rv: None,
            frames_tx: 0,
            frames_rx: 0,
            harq_repairs_tx: 0,
            harq_repairs_rx: 0,
            bytes_tx_app: 0,
            bytes_rx_app: 0,
            bytes_tx_wire: 0,
            stream_tx_acked: std::collections::BTreeMap::new(),
            stream_tx_queued: std::collections::BTreeMap::new(),
            stream_tx_unacked: std::collections::BTreeMap::new(),
            capabilities: vec![],
            peer_capabilities: vec![],
            beacon_enabled: false,
            beacon_grid: String::new(),
            beacon_interval_sec: 0.0,
            id_count: 0,
            id_due_in_sec: 540.0,
            cw_id_enabled: true,
            cw_id_tx_count: 0,
            calibrating_tx: false,
            tx_gain: None,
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
        }
    }

    #[test]
    fn waterfall_ring_updates_spectrum_and_peak_hold() {
        let mut wf = WaterfallStore::new(308, 64);
        let mut bins = vec![dbfs_to_u8(-90.0); 308];
        bins[128] = dbfs_to_u8(-20.0);
        wf.push_fft_row(
            &FftRow {
                ts_us: 1_000_000,
                fs_hz: AUDIO_FS_HZ,
                fft_size: 4096,
                bin_start: 0,
                state_flags: 0,
                rx_rms_dbfs: -45.0,
                rx_peak_dbfs: -20.0,
                tx_rms_dbfs: -120.0,
                bins,
            },
            0.5,
        );
        assert_eq!(wf.total_rows, 1);
        assert_eq!(wf.write_row, 1);
        assert!(wf.peak_hold_db[128] > -21.0);
    }

    #[test]
    fn adif_record_formats_cleanly() {
        let rec = QsoLogEntry {
            call: "nt7s".into(),
            utc: chrono::DateTime::parse_from_rfc3339("2026-12-06T21:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
            freq_hz: Some(14_115_000.0),
            submode: "OHF2800".into(),
            rst_sent: "+18".into(),
            rst_rcvd: "+15".into(),
            gridsquare: "CN85kc".into(),
            comment: "POTA K-1234".into(),
        };
        let adif = rec.format_adif_record();
        assert!(adif.contains("<CALL:4>NT7S"));
        assert!(adif.contains("<BAND:3>20m"));
        assert!(adif.contains("<SUBMODE:7>OHF2800"));
        assert!(adif.ends_with("<EOR>\n"));
    }

    #[test]
    fn file_payload_packer_matches_stream2_wire_header() {
        let tmp = std::env::temp_dir().join("ohf_app_test_file.txt");
        std::fs::write(&tmp, b"Hello HF 73!").unwrap();
        let (packed, name, sha, size) = pack_file_stream_payload(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(name, "ohf_app_test_file.txt");
        assert_eq!(size, 12);
        assert_eq!(sha.len(), 64);
        let meta_len = u32::from_be_bytes(packed[0..4].try_into().unwrap()) as usize;
        assert_eq!(packed.len(), 4 + meta_len + 12);
        assert_eq!(&packed[4 + meta_len..], b"Hello HF 73!");
    }

    #[test]
    fn file_packer_refuses_files_over_transfer_limit() {
        let limit = ohf_proto::MAX_FILE_SIZE_BYTES as u64;
        assert!(state::check_file_size_limit(limit).is_ok());
        let err = state::check_file_size_limit(limit + 1).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("16 MiB"), "{err}");

        // Sparse file reporting MAX + 1 bytes: refused before being read
        let tmp = std::env::temp_dir().join(format!("ohf_app_big_{}.bin", std::process::id()));
        std::fs::File::create(&tmp).unwrap().set_len(limit + 1).unwrap();
        let res = pack_file_stream_payload(&tmp);
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(res.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn diagnostics_bundle_packs_json_logs_and_wavs() {
        let tmp = std::env::temp_dir().join("ohf_diag_bundle_test");
        let _ = std::fs::remove_dir_all(&tmp);
        let log_dir = tmp.join("logs");
        let wav_dir = log_dir.join("failed_bursts");
        std::fs::create_dir_all(&wav_dir).unwrap();
        std::fs::write(
            log_dir.join("ohf_session_NT7S_20261207.jsonl"),
            b"{\"kind\":\"startup\"}\n",
        )
        .unwrap();
        std::fs::write(wav_dir.join("fail_001.wav"), b"RIFF0000WAVE").unwrap();

        let cfg = ClientConfig {
            callsign: "NT7S-1".into(),
            log_dir: log_dir.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let st = AppState::new(cfg, Some("test".into()));
        let mut dlogs = std::collections::VecDeque::new();
        dlogs.push_back("[ohf-daemon] ready".into());
        let input = DiagnosticReportInput {
            kind: ReportKind::Bug,
            rig_model: "IC-7300".into(),
            band_power: "20m 25W".into(),
            summary: "Sample bug".into(),
            include_failed_wavs: true,
        };

        let out = export_diagnostics_bundle_to(&tmp, &st, &dlogs, &input).unwrap();
        assert_eq!(out.jsonl_count, 1);
        assert_eq!(out.wav_count, 1);
        assert!(out.zip_path.is_file());
        let f = std::fs::File::open(&out.zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(f).unwrap();
        assert!(archive.by_name("report.json").is_ok());
        assert!(archive.by_name("daemon.log").is_ok());
        assert!(archive.by_name("logs/ohf_session_NT7S_20261207.jsonl").is_ok());
        assert!(archive.by_name("failed_bursts/fail_001.wav").is_ok());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn bulletin_and_relay_frames_stay_out_of_qso_feed_and_group_chat_is_not_duplicated() {
        use base64::engine::general_purpose::STANDARD as B64;
        use base64::Engine as _;
        use ohf_proto::{ServerEvent, StreamId};

        let dgram = |dst: &str, stream_id: u8, data: &[u8]| ServerEvent::DgramRx {
            src: "W7AW".into(),
            dst: dst.into(),
            addressed_to_us: false,
            stream_id,
            seq: 1,
            gear: "G2".into(),
            snr_db: Some(10.0),
            evm_db: None,
            cfo_hz: None,
            carrier_hz: Some(1500.0),
            rf_freq_hz: None,
            delay_spread_ms: None,
            coherence: None,
            data_b64: B64.encode(data),
        };
        let mut st = AppState::new(ClientConfig::default(), None);
        let chat0 = st.chat.len();

        // 50 bulletin blocks + a relay envelope: binary CBOR, never shown as QSO/chat text.
        for _ in 0..50 {
            st.apply_event(dgram("#PNWNET", StreamId::Bulletin as u8, &[0xa5, 0x62, 0x6f, 0x70, 0xff]));
        }
        st.apply_event(dgram("#PNWNET", StreamId::Relay as u8, &[0xa6, 0x61, 0x76, 0x01]));
        assert!(st.qso_feed.is_empty(), "bulletin/relay frames leaked into the QSO feed");
        assert_eq!(st.chat.len(), chat0);

        // #TALKGROUP chat goes to the Roundtable feed only (via TALKGROUP_RX), not main chat or Rapid QSO.
        st.apply_event(dgram("#PNWNET", StreamId::Chat as u8, b"Hello net"));
        assert_eq!(st.chat.len(), chat0, "group chat duplicated into the main chat");
        assert!(st.qso_feed.is_empty(), "group chat leaked into the Rapid QSO feed");

        // Ordinary directed / CQ chat is unchanged.
        st.apply_event(dgram("NT7S", StreamId::Chat as u8, b"hi there"));
        assert_eq!(st.chat.len(), chat0 + 1);
        assert_eq!(st.qso_feed.len(), 1);
    }

    #[test]
    fn auto_cq_stops_automatically_on_connect_and_addressed_reply() {
        use ohf_proto::ServerEvent;

        let mut st = AppState::new(ClientConfig::default(), None);
        st.auto_cq.active = true;
        st.auto_cq.stop_on_reply = true;
        st.apply_event(ServerEvent::DgramRx {
            src: "W7AW".into(),
            dst: "NT7S".into(),
            addressed_to_us: true,
            stream_id: 0,
            seq: 1,
            gear: "G2".into(),
            snr_db: Some(12.0),
            evm_db: Some(-20.0),
            cfo_hz: None,
            carrier_hz: Some(1500.0),
            rf_freq_hz: Some(14_116_500.0),
            delay_spread_ms: None,
            coherence: None,
            data_b64: "REVOVDdTIEtB".into(),
        });
        assert!(!st.auto_cq.active);
        assert!(st
            .auto_cq
            .last_stop_reason
            .as_deref()
            .unwrap_or("")
            .contains("W7AW"));

        st.auto_cq.active = true;
        st.apply_event(ServerEvent::State {
            state: "CONNECTED".into(),
            peer: Some("K7POTA".into()),
        });
        assert!(!st.auto_cq.active);
        assert!(st
            .auto_cq
            .last_stop_reason
            .as_deref()
            .unwrap_or("")
            .contains("CONNECTED"));
    }

    #[test]
    fn legacy_client_config_toml_deserializes_with_new_beta4_defaults() {
        // Simulates a user upgrading from v0.4.0-beta.2 before Kenwood CAT or KISS fields existed.
        let legacy_toml = r#"
first_run_complete = true
daemon_mode = "managed_local"
callsign = "NT7S"
grid = "CN85kc"
audio_backend = "sounddevice"
audio_in = "USB Audio CODEC"
audio_out = "USB Audio CODEC"
tx_gain = 0.65
ptt_kind = "civ"
civ_port = "COM4"
winlink_enabled = true
"#;
        let cfg: ClientConfig = toml::from_str(legacy_toml).expect("legacy config must deserialize");
        assert_eq!(cfg.callsign, "NT7S");
        assert_eq!(cfg.grid, "CN85kc");
        assert_eq!(cfg.ptt_kind, PttKind::Civ);
        assert_eq!(cfg.civ_port, "COM4");
        assert!(cfg.winlink_enabled);
        // New beta.3 / beta.4 defaults must populate cleanly without clobbering user settings
        assert!(!cfg.kiss_enabled);
        assert_eq!(cfg.kiss_port, ohf_proto::DEFAULT_KISS_PORT);
        assert_eq!(cfg.kenwood_baud, 38_400);
        assert_eq!(cfg.kenwood_ptt_mode, "cat");
        assert_eq!(cfg.kenwood_ptt_port, "");

        // Round-trip new Kenwood + KISS fields
        let mut modern = cfg;
        modern.ptt_kind = PttKind::Kenwood;
        modern.kenwood_port = "COM10".into();
        modern.kenwood_ptt_mode = "rts".into();
        modern.kenwood_ptt_port = "COM11".into();
        modern.kiss_enabled = true;
        modern.kiss_port = 8105;
        let encoded = toml::to_string_pretty(&modern).unwrap();
        let decoded: ClientConfig = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.ptt_kind, PttKind::Kenwood);
        assert_eq!(decoded.kenwood_port, "COM10");
        assert_eq!(decoded.kenwood_ptt_mode, "rts");
        assert_eq!(decoded.kenwood_ptt_port, "COM11");
        assert!(decoded.kiss_enabled);
        assert_eq!(decoded.kiss_port, 8105);
    }

    #[test]
    fn app_state_syncs_link_status_override_busy_cat_freq_and_tx_meter() {
        use ohf_proto::{AudioMeter, LinkStatus, ServerEvent, TelemetryFrame, TxCheckStatus};

        let mut st = AppState::new(ClientConfig::default(), None);
        let status = LinkStatus {
            callsign: "NT7S".into(),
            state: "IDLE".into(),
            peer: None,
            session_id: 0,
            last_disconnect_reason: None,
            tx_gear: "G2".into(),
            tx_bps: 1800,
            narrow_only: false,
            narrow_locked: false,
            unattended: false,
            regulatory_blocks: 0,
            channel_busy: true,
            ignore_busy: true,
            session_carrier_hz: 1500.0,
            narrow_slots_hz: vec![],
            monitor_dgrams: false,
            dial_freq_hz: Some(7_078_000.0),
            cat_live: Some(true),
            cat_rig_model: Some(2036),
            cat_rig_name: Some("SmartSDR".into()),
            tx_waiting_busy: false,
            tx_waiting_desc: None,
            tx_waiting_sec: None,
            tx_hold: false,
            tx_expire_sec: None,
            busy_sensitivity: None,
            busy_threshold_offset_db: None,
            tx_pending: vec![],
            tx_history: vec![],
            rx_snr_db: Some(12.5),
            rx_evm_db: Some(-18.0),
            tx_check: TxCheckStatus {
                state: "ok".into(),
                reports: 3,
                best_evm_db: Some(-24.0),
                best_peer: Some("W7AW".into()),
                best_gear: Some("G4".into()),
                best_utc: None,
                hint: None,
            },
            rx_cfo_hz: 0.4,
            hum_freq_hz: 0.0,
            delay_spread_ms: 0.5,
            doppler_coherence: 0.98,
            tx_queue_bytes: 0,
            pending_dgrams: 0,
            pending_beacons: 0,
            heard_count: 1,
            in_flight_seq: None,
            in_flight_rv: None,
            frames_tx: 4,
            frames_rx: 2,
            harq_repairs_tx: 0,
            harq_repairs_rx: 0,
            bytes_tx_app: 120,
            bytes_rx_app: 64,
            bytes_tx_wire: 200,
            stream_tx_acked: Default::default(),
            stream_tx_queued: Default::default(),
            stream_tx_unacked: Default::default(),
            capabilities: vec!["winlink".into(), "kiss".into()],
            peer_capabilities: vec![],
            beacon_enabled: false,
            beacon_grid: String::new(),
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
        };
        st.apply_event(ServerEvent::LinkStatus(Box::new(status)));
        let ls = st.link_status.as_ref().expect("link_status populated");
        assert!(ls.ignore_busy);
        assert_eq!(ls.dial_freq_hz, Some(7_078_000.0));

        // AudioMeter updates live TX RMS + peak during PTT
        st.apply_telemetry(TelemetryFrame::AudioMeter(AudioMeter {
            ts_us: 2_000_000,
            rx_rms_dbfs: -52.0,
            rx_peak_dbfs: -38.0,
            tx_rms_dbfs: -12.5,
            tx_peak_dbfs: -3.2,
            state_flags: 0x01,
        }));
        assert!((st.waterfall.tx_rms_dbfs - (-12.5)).abs() < 0.01);
        assert!((st.waterfall.tx_peak_dbfs - (-3.2)).abs() < 0.01);

        // Next RX FFT row with idle TX clears tx_peak_dbfs cleanly
        st.apply_telemetry(TelemetryFrame::FftRow(FftRow {
            ts_us: 2_050_000,
            fs_hz: AUDIO_FS_HZ,
            fft_size: 4096,
            bin_start: 0,
            state_flags: 0,
            rx_rms_dbfs: -50.0,
            rx_peak_dbfs: -35.0,
            tx_rms_dbfs: -120.0,
            bins: vec![dbfs_to_u8(-90.0); 308],
        }));
        assert!(st.waterfall.tx_peak_dbfs <= -119.0);
    }

    #[test]
    fn dgram_and_stream_tx_badges_latch_and_ignore_non_dgram_or_restart_seq() {
        use ohf_proto::{LinkStatus, ServerEvent, TxHistoryItem, TxQueueItem};
        use std::sync::Arc;

        fn blank_status() -> LinkStatus {
            blank_link_status()
        }

        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));

        // 1. send_chat while offline or IDLE must NOT append a fake unbadged message.
        ctrl.send_chat("ghost line");
        assert!(ctrl.state.lock().unwrap().chat.is_empty());

        let mut st = AppState::new(ClientConfig::default(), None);
        st.conn_state = ConnectionState::Connected {
            host: "127.0.0.1".into(),
            api_port: 7350,
            telemetry_port: 0,
            managed: false,
        };
        let epoch = st.conn_epoch;
        let msg_id = st.push_chat_with_status(
            "K5PO -> CQ",
            "CQ POTA",
            true,
            false,
            Some(ChatTxStatus::Dgram {
                epoch,
                seq: 1,
                state: "queued".into(),
                reason: String::new(),
                expires_in_sec: None,
            }),
        );

        // 2. BEACON seq=1 marked "sent" must NOT mark DGRAM seq=1 as "sent"!
        let mut ls = blank_status();
        ls.tx_pending.push(TxQueueItem {
            kind: "DGRAM/RAW_CQ".into(),
            seq: 1,
            gear: "G2".into(),
            bytes: 7,
            state: "waiting".into(),
            reason: "channel busy".into(),
            held_sec: 4.0,
            expires_in_sec: Some(26.0),
        });
        ls.tx_history.push(TxHistoryItem {
            utc: "12:00:00Z".into(),
            state: "sent".into(),
            kind: "BEACON".into(),
            seq: 1,
            gear: "G0".into(),
            bytes: 0,
            held_sec: 0.0,
            dur_sec: Some(0.9),
            reason: String::new(),
        });
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        let badge = st.chat_by_id(msg_id).unwrap().tx_badge(st.link_status.as_ref()).unwrap();
        assert_eq!(badge.0, "waiting");
        assert_eq!(badge.2, Some(26.0));

        // 3. Active burst ("sending") shows "sending", never "sent", until completed.
        ls.tx_pending[0].state = "sending".into();
        ls.tx_pending[0].reason.clear();
        ls.tx_pending[0].expires_in_sec = None;
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        let badge = st.chat_by_id(msg_id).unwrap().tx_badge(st.link_status.as_ref()).unwrap();
        assert_eq!(badge.0, "sending");

        // 4. Once "sent", terminal state latches across tx_history eviction AND daemon restarts!
        ls.tx_pending.clear();
        ls.tx_history.push(TxHistoryItem {
            utc: "12:00:05Z".into(),
            state: "sent".into(),
            kind: "DGRAM/RAW_CQ".into(),
            seq: 1,
            gear: "G2".into(),
            bytes: 7,
            held_sec: 4.0,
            dur_sec: Some(3.8),
            reason: String::new(),
        });
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        // Evict all history entries (simulating >50 later TX items) + reuse seq=1 as "waiting":
        ls.tx_history.clear();
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        let badge = st.chat_by_id(msg_id).unwrap().tx_badge(st.link_status.as_ref()).unwrap();
        assert_eq!(badge.0, "sent");

        // 5. Stream #1 message tracks stream_tx_acked["1"] and cancels on disconnect before ACK.
        let s_epoch = st.conn_epoch;
        let sm1 = st.push_chat_with_status(
            "K5PO",
            "hello",
            true,
            false,
            Some(ChatTxStatus::Stream {
                epoch: s_epoch,
                end_offset: 6,
                state: "queued".into(),
                reason: String::new(),
            }),
        );
        let sm2 = st.push_chat_with_status(
            "K5PO",
            "world",
            true,
            false,
            Some(ChatTxStatus::Stream {
                epoch: s_epoch,
                end_offset: 12,
                state: "queued".into(),
                reason: String::new(),
            }),
        );
        ls.state = "CONNECTED".into();
        ls.peer = Some("NT7S".into());
        ls.stream_tx_acked.insert("1".into(), 6);
        ls.stream_tx_unacked.insert("1".into(), 6);
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        assert_eq!(st.chat_by_id(sm1).unwrap().tx_badge(st.link_status.as_ref()).unwrap().0, "sent");
        assert_eq!(st.chat_by_id(sm2).unwrap().tx_badge(st.link_status.as_ref()).unwrap().0, "queued");

        // Disconnect before sm2 is ACKed -> sm2 becomes "canceled", sm1 stays "sent", tx_pending cleared.
        st.on_modem_disconnected("modem stopped", false);
        assert_eq!(st.chat_by_id(sm1).unwrap().tx_badge(st.link_status.as_ref()).unwrap().0, "sent");
        assert_eq!(st.chat_by_id(sm2).unwrap().tx_badge(st.link_status.as_ref()).unwrap().0, "canceled");
    }

    fn push_stream1(st: &mut AppState, len: u64) -> u64 {
        // Same bookkeeping as `AppController::send_chat`.
        let end_offset = st.stream1_queued_bytes() + len;
        st.set_stream1_queued_bytes_for_test(end_offset);
        let epoch = st.conn_epoch;
        st.push_chat_with_status(
            "K5PO",
            "x",
            true,
            false,
            Some(ChatTxStatus::Stream { epoch, end_offset, state: "queued".into(), reason: String::new() }),
        )
    }

    fn stream_end(st: &AppState, id: u64) -> u64 {
        match st.chat_by_id(id).unwrap().tx_status.as_ref() {
            Some(ChatTxStatus::Stream { end_offset, .. }) => *end_offset,
            other => panic!("expected Stream status, got {other:?}"),
        }
    }

    #[test]
    fn stream1_rollback_handles_consecutive_failures_while_a_later_send_succeeds() {
        // Rapid sends: D succeeded earlier, then A (10 B) and B (20 B) fail while C (5 B) succeeds.
        let mut st = AppState::new(ClientConfig::default(), None);
        let epoch = st.conn_epoch;
        let d = push_stream1(&mut st, 7);
        let a = push_stream1(&mut st, 10);
        let b = push_stream1(&mut st, 20);
        let c = push_stream1(&mut st, 5);
        assert_eq!((stream_end(&st, d), stream_end(&st, a), stream_end(&st, b), stream_end(&st, c)), (7, 17, 37, 42));
        assert_eq!(st.stream1_queued_bytes(), 42);

        st.rollback_stream1_send(epoch, a, 10);
        assert_eq!((stream_end(&st, d), stream_end(&st, b), stream_end(&st, c)), (7, 27, 32));
        // B's own recorded offset is stale now; the rollback must still move C.
        st.rollback_stream1_send(epoch, b, 20);
        assert_eq!(stream_end(&st, d), 7, "earlier messages never move");
        assert_eq!(stream_end(&st, c), 12, "C must wait only for D (7) + C (5) bytes");
        assert_eq!(st.stream1_queued_bytes(), 12);
    }

    #[test]
    fn stream1_rollback_in_reverse_order_and_stale_epoch_is_a_noop() {
        let mut st = AppState::new(ClientConfig::default(), None);
        let epoch = st.conn_epoch;
        let a = push_stream1(&mut st, 10);
        let b = push_stream1(&mut st, 20);
        let c = push_stream1(&mut st, 5);
        // B fails first (its RPC returned first), then A.
        st.rollback_stream1_send(epoch, b, 20);
        assert_eq!((stream_end(&st, a), stream_end(&st, c)), (10, 15));
        st.rollback_stream1_send(epoch, a, 10);
        assert_eq!(stream_end(&st, c), 5);
        assert_eq!(st.stream1_queued_bytes(), 5);

        // A reply for an old connection must not touch the new one's counters.
        st.rollback_stream1_send(epoch + 1, c, 5);
        assert_eq!((stream_end(&st, c), st.stream1_queued_bytes()), (5, 5));
    }

    #[test]
    fn incoming_cq_populates_one_click_connect_metadata() {
        use ohf_proto::ServerEvent;

        let mut st = AppState::new(ClientConfig::default(), None);
        st.apply_event(ServerEvent::DgramRx {
            src: "K5CG".into(),
            dst: "CQ".into(),
            addressed_to_us: true,
            stream_id: 0,
            seq: 7,
            gear: "G2".into(),
            snr_db: Some(10.5),
            evm_db: Some(-18.2),
            cfo_hz: None,
            carrier_hz: Some(1500.0),
            rf_freq_hz: Some(28_111_500.0),
            delay_spread_ms: None,
            coherence: None,
            data_b64: "Q1EgQ1EgSzVDRw==".into(),
        });
        let last = st.chat.back().expect("CQ should append a chat entry");
        assert_eq!(last.reply_callsign.as_deref(), Some("K5CG"));
        assert_eq!(last.reply_carrier_hz, Some(1500.0));
        assert!(!last.is_local && !last.is_system);
    }

    #[test]
    fn adif_band_covers_160m_through_6m_including_60m_channels() {
        for (hz, expected) in [
            (1_845_000.0, "160m"),
            (3_585_000.0, "80m"),
            (5_330_500.0, "60m"),
            (5_357_000.0, "60m"),
            (5_403_500.0, "60m"),
            // ADIF 60m starts at 5.06 MHz; the QSY engine uses the same table.
            (5_100_000.0, "60m"),
            (7_088_000.0, "40m"),
            (10_133_000.0, "30m"),
            (14_115_000.0, "20m"),
            (18_095_000.0, "17m"),
            (21_115_000.0, "15m"),
            (24_908_000.0, "12m"),
            (28_110_000.0, "10m"),
            (50_320_000.0, "6m"),
        ] {
            assert_eq!(freq_to_band(hz), expected, "freq_hz={hz}");
        }
    }

    #[test]
    fn diagnostics_bundle_falls_back_to_cat_rig_name_and_exports_tx_check() {
        use std::io::Read;

        let tmp = std::env::temp_dir().join(format!(
            "ohf_app_diag_cat_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let mut st = AppState::new(
            ClientConfig {
                callsign: "NT7S".into(),
                ..Default::default()
            },
            None,
        );
        let ls = ohf_proto::LinkStatus {
            callsign: "NT7S".into(),
            state: "IDLE".into(),
            peer: None,
            session_id: 0,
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
            monitor_dgrams: false,
            dial_freq_hz: Some(14_115_000.0),
            cat_live: Some(true),
            cat_rig_model: Some(3073),
            cat_rig_name: Some("Icom IC-7300".into()),
            tx_waiting_busy: false,
            tx_waiting_desc: None,
            tx_waiting_sec: None,
            tx_hold: false,
            tx_expire_sec: None,
            busy_sensitivity: None,
            busy_threshold_offset_db: None,
            tx_pending: vec![],
            tx_history: vec![],
            rx_snr_db: Some(20.0),
            rx_evm_db: Some(-25.0),
            tx_check: ohf_proto::TxCheckStatus {
                state: "confirmed".into(),
                reports: 4,
                best_evm_db: Some(-27.5),
                best_peer: Some("W7AW".into()),
                best_gear: Some("G4".into()),
                best_utc: None,
                hint: None,
            },
            rx_cfo_hz: 0.0,
            hum_freq_hz: 0.0,
            delay_spread_ms: 0.2,
            doppler_coherence: 0.99,
            tx_queue_bytes: 0,
            pending_dgrams: 0,
            pending_beacons: 0,
            heard_count: 1,
            in_flight_seq: None,
            in_flight_rv: None,
            frames_tx: 4,
            frames_rx: 4,
            harq_repairs_tx: 0,
            harq_repairs_rx: 0,
            bytes_tx_app: 120,
            bytes_rx_app: 120,
            bytes_tx_wire: 200,
            stream_tx_acked: Default::default(),
            stream_tx_queued: Default::default(),
            stream_tx_unacked: Default::default(),
            capabilities: vec![],
            peer_capabilities: vec![],
            beacon_enabled: false,
            beacon_grid: String::new(),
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
        };
        st.link_status = Some(ls);

        let dlogs = std::collections::VecDeque::new();
        let input = DiagnosticReportInput {
            kind: ReportKind::TrialReport,
            rig_model: String::new(), // blank: should auto-fill from CAT
            band_power: "20m 50W".into(),
            summary: "Clean skywave trial".into(),
            include_failed_wavs: false,
        };

        let out = export_diagnostics_bundle_to(&tmp, &st, &dlogs, &input).unwrap();
        let f = std::fs::File::open(&out.zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(f).unwrap();
        let mut rtxt = String::new();
        archive.by_name("report.json").unwrap().read_to_string(&mut rtxt).unwrap();
        let v: serde_json::Value = serde_json::from_str(&rtxt).unwrap();
        assert_eq!(v["rig_model"], "Icom IC-7300");
        assert_eq!(v["cat_rig_model"], 3073);
        assert_eq!(v["cat_rig_name"], "Icom IC-7300");
        assert_eq!(v["tx_check"]["state"], "confirmed");
        assert_eq!(v["tx_check"]["reports"], 4);

        let plain = format_plain_summary(&st, &input, Some(&out.zip_path));
        assert!(plain.contains("Rig: Icom IC-7300 (CAT)"));
        let gh_url = build_github_issue_url(&st, &input);
        assert!(gh_url.contains("Icom%20IC-7300"));

        // With CAT down, a leftover rig name must not fill in the report.
        st.link_status.as_mut().unwrap().cat_live = Some(false);
        let out = export_diagnostics_bundle_to(&tmp, &st, &dlogs, &input).unwrap();
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&out.zip_path).unwrap()).unwrap();
        let mut rtxt = String::new();
        archive.by_name("report.json").unwrap().read_to_string(&mut rtxt).unwrap();
        let v: serde_json::Value = serde_json::from_str(&rtxt).unwrap();
        assert_eq!(v["rig_model"], "");
        assert!(v["cat_rig_name"].is_null());
        assert!(v["cat_rig_model"].is_null());
        assert!(format_plain_summary(&st, &input, None).contains("Rig: (specify)"));
        assert!(!build_github_issue_url(&st, &input).contains("IC-7300"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn github_issue_urls_match_actual_issue_template_field_ids_issue_72() {
        let st = crate::state::AppState::new(ClientConfig::default(), None);
        let tmpl_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../.github/ISSUE_TEMPLATE");

        for (kind, expected_key, expected_keys) in [
            (
                ReportKind::Bug,
                "summary",
                &["template", "title", "version", "rig", "band_mode", "summary"][..],
            ),
            (
                ReportKind::Enhancement,
                "problem",
                &["template", "title", "problem"][..],
            ),
            (
                ReportKind::TrialReport,
                "notes",
                &["template", "title", "rig", "path", "metrics", "notes"][..],
            ),
        ] {
            let input = DiagnosticReportInput {
                kind,
                rig_model: "IC-7300mk2".into(),
                band_power: "40m 50W".into(),
                summary: "Entered feedback text".into(),
                include_failed_wavs: false,
            };
            let url = build_github_issue_url(&st, &input);
            let query = url.split_once('?').expect("URL must have query").1;
            let mut params = std::collections::HashMap::<String, String>::new();
            for pair in query.split('&') {
                let (k, v) = pair.split_once('=').expect("query param");
                params.insert(k.to_owned(), v.to_owned());
            }
            assert_eq!(
                params.get("template").map(String::as_str),
                Some(kind.github_template())
            );
            let actual_keys: std::collections::HashSet<&str> =
                params.keys().map(String::as_str).collect();
            let wanted_keys: std::collections::HashSet<&str> =
                expected_keys.iter().copied().collect();
            assert_eq!(
                actual_keys, wanted_keys,
                "{kind:?} URL query keys mismatch: {url}"
            );
            let body_val = params
                .get(expected_key)
                .unwrap_or_else(|| panic!("{kind:?} URL missing '{expected_key}': {url}"));
            assert!(
                body_val.contains("Entered%20feedback%20text"),
                "{kind:?} URL must transfer entered text into '{expected_key}', got: {url}"
            );
            if kind == ReportKind::TrialReport {
                assert!(
                    body_val.contains("ohf-gui%20"),
                    "TrialReport notes should include version context: {url}"
                );
                // `rig` is "Transceiver, Power & Antenna": the power must land there.
                assert!(
                    params["rig"].contains("IC-7300mk2") && params["rig"].contains("50W"),
                    "TrialReport rig must carry power: {url}"
                );
            }

            // In full repo checkouts (including CI), also cross-check every emitted parameter
            // against actual `id:` fields in `.github/ISSUE_TEMPLATE/*.yml`.
            // (`native/build_on_random.sh` syncs only `native/` and `profiles/`.)
            if tmpl_dir.is_dir() {
                let yml = std::fs::read_to_string(tmpl_dir.join(kind.github_template()))
                    .expect("issue template YAML must exist");
                let ids: std::collections::HashSet<&str> = yml
                    .lines()
                    .filter_map(|line| line.trim().strip_prefix("id:"))
                    .map(str::trim)
                    .collect();
                for key in params.keys() {
                    if key == "template" || key == "title" {
                        continue;
                    }
                    assert!(
                        ids.contains(key.as_str()),
                        "{kind:?} URL emits unknown query param '{key}' not in {} (valid ids: {ids:?})",
                        kind.github_template()
                    );
                }
            }
        }
    }

    #[test]
    fn running_auto_cq_moves_off_wide_gear_when_session_goes_narrow_issue_70() {
        use ohf_proto::{LinkStatus, ServerEvent};
        let status = |narrow_only: bool| -> LinkStatus {
            serde_json::from_value(serde_json::json!({
                "callsign": "NT7S", "state": "IDLE", "peer": null, "session_id": 0,
                "tx_gear": "G2", "tx_bps": 1800,
                "narrow_only": narrow_only, "narrow_locked": false, "unattended": false,
                "regulatory_blocks": 0, "channel_busy": false, "ignore_busy": false,
                "session_carrier_hz": 1500.0, "narrow_slots_hz": [],
                "monitor_dgrams": false, "dial_freq_hz": 7_044_000.0, "rx_snr_db": null, "rx_evm_db": null,
                "tx_check": { "state": "none", "reports": 0 },
                "rx_cfo_hz": 0.0, "hum_freq_hz": 0.0, "delay_spread_ms": 0.0,
                "doppler_coherence": 1.0, "tx_queue_bytes": 0, "pending_dgrams": 0,
                "pending_beacons": 0, "heard_count": 0, "in_flight_seq": null,
                "in_flight_rv": null, "frames_tx": 0, "frames_rx": 0, "harq_repairs_tx": 0,
                "harq_repairs_rx": 0, "bytes_tx_app": 0, "bytes_rx_app": 0,
                "bytes_tx_wire": 0, "id_due_in_sec": 580.0
            }))
            .unwrap()
        };
        let mut st = crate::state::AppState::new(ClientConfig::default(), None);
        st.auto_cq.active = true;
        st.auto_cq.gear = "G2".into();

        // Still Wide: the operator's gear is kept.
        st.apply_event(ServerEvent::LinkStatus(Box::new(status(false))));
        assert_eq!(st.auto_cq.gear, "G2");
        assert!(!st.effective_narrow_only());

        // Auto-narrow preset flips the live session narrow: Auto-CQ must not keep calling at G2.
        st.apply_event(ServerEvent::LinkStatus(Box::new(status(true))));
        assert!(st.effective_narrow_only());
        assert_eq!(st.auto_cq.gear, "N1");
        assert!(st.chat.iter().any(|m| m.text.contains("Auto-CQ gear G2 -> N1")));

        // Back to Wide: N1 is legal there too, so it is left alone.
        st.apply_event(ServerEvent::LinkStatus(Box::new(status(false))));
        assert_eq!(st.auto_cq.gear, "N1");

        // An inactive Auto-CQ is never touched; offline falls back to Setup's narrow_only.
        st.auto_cq.active = false;
        st.auto_cq.gear = "G4".into();
        st.apply_event(ServerEvent::LinkStatus(Box::new(status(true))));
        assert_eq!(st.auto_cq.gear, "G4");
        st.link_status = None;
        st.config.narrow_only = true;
        assert!(st.effective_narrow_only());
    }

    #[test]
    fn offline_narrow_toggle_does_not_become_setup_narrow_lock() {
        let ctrl = std::sync::Arc::new(crate::state::AppController::new(
            ClientConfig::default(),
            std::sync::Arc::new(|| {}),
        ));
        assert!(!ctrl.state.lock().unwrap().config.narrow_only);
        ctrl.set_narrow_only_live(true);
        let start = std::time::Instant::now();
        while ctrl.state.lock().unwrap().last_notice.is_none()
            && start.elapsed() < std::time::Duration::from_secs(5)
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Copy out and release the lock before asserting: a failed assert while holding it would
        // poison the mutex and abort in AppController's Drop.
        let (narrow_only, notice) = {
            let st = ctrl.state.lock().unwrap();
            (st.config.narrow_only, st.last_notice.clone().unwrap_or_default())
        };
        assert!(
            !narrow_only,
            "offline /narrow on must not set Setup's permanent narrow_only (=> --narrow-only hard lock)"
        );
        assert!(notice.contains("No modem connected"), "unexpected notice: {notice}");
    }

    #[test]
    fn qsy_proposal_needing_confirmation_raises_a_confirm_prompt_not_a_dead_end() {
        use crate::testkit::FakeDaemon;
        let ctrl = std::sync::Arc::new(crate::state::AppController::new(
            ClientConfig::default(),
            std::sync::Arc::new(|| {}),
        ));
        let (conn, log) = FakeDaemon::spawn(|cmd| {
            if cmd["confirmed"] == serde_json::json!(true) {
                serde_json::json!({"ok": true, "qid": 3})
            } else {
                serde_json::json!({
                    "ok": false,
                    "error": "Bandplan advisory at 14.0950 MHz: narrow only — confirm explicitly",
                    "needs_confirm": true
                })
            }
        });
        ctrl.attach_connection_for_test(conn);

        ctrl.propose_qsy(14_095_000.0, None, None, Some("off-calling".into()), false);
        let start = std::time::Instant::now();
        let mut pending = None;
        while pending.is_none() && start.elapsed() < std::time::Duration::from_secs(5) {
            pending = ctrl.state.lock().unwrap().pending_qsy_confirm.clone();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let p = pending.expect("advisory refusal must raise a confirm prompt");
        assert_eq!(p.freq_hz, 14_095_000.0);
        assert_eq!(p.narrow, None, "confirm must keep the original narrow choice");
        assert!(p.message.contains("Bandplan advisory"));
        assert!(FakeDaemon::wait_for_cmd(&log, "QSY_PROPOSE").is_some());

        // Confirming resends with confirmed=true and clears the prompt.
        ctrl.propose_qsy(p.freq_hz, p.fallback_sec, p.narrow, p.reason, true);
        let start = std::time::Instant::now();
        while log.lock().unwrap().len() < 2 && start.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let second = log.lock().unwrap()[1].clone();
        assert_eq!(second["confirmed"], serde_json::json!(true));
    }

    /// Deep-SNR review: a station callsign with an SSID (`NT7S-7`) must reach `OHFD_TX` as
    /// base callsign + native SSID; `NT7S-7` as the callsign is rejected by the OHFD encoder.
    #[test]
    fn ohfd_tx_splits_station_ssid_into_native_field() {
        use crate::testkit::FakeDaemon;
        assert_eq!(crate::state::split_callsign_ssid("nt7s-7"), ("NT7S".into(), 7));
        assert_eq!(crate::state::split_callsign_ssid("NT7S"), ("NT7S".into(), 0));
        assert_eq!(crate::state::split_callsign_ssid("NT7S-99"), ("NT7S-99".into(), 0));
        let cfg = ClientConfig {
            callsign: "NT7S-7".into(),
            ..ClientConfig::default()
        };
        let ctrl = std::sync::Arc::new(crate::state::AppController::new(
            cfg,
            std::sync::Arc::new(|| {}),
        ));
        let (conn, log) = FakeDaemon::spawn(|_| serde_json::json!({"ok": true}));
        ctrl.attach_connection_for_test(conn);

        // Connected before first LINK_STATUS arrives: non-zero backoff fails closed so a fast send
        // cannot hit an older remote daemon at full drive.
        ctrl.send_ohfd_beacon("OHFD30", None);
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert!(
            !log.lock().unwrap().iter().any(|v| v["cmd"] == "OHFD_TX"),
            "backed-off OHFD_TX must wait for initial LINK_STATUS before transmitting"
        );
        let wait_notice = ctrl.state.lock().unwrap().last_notice.clone().unwrap_or_default();
        assert!(
            wait_notice.contains("waiting for daemon status"),
            "expected wait notice, got: {wait_notice}"
        );

        // Once daemon advertises backoff support, OHFD_TX proceeds with split SSID + backoff.
        let mut supported_daemon = blank_link_status();
        supported_daemon.ohfd_tx_backoff_supported = true;
        ctrl.state.lock().unwrap().link_status = Some(supported_daemon.clone());
        ctrl.send_ohfd_beacon("OHFD30", None);
        let cmd = FakeDaemon::wait_for_cmd(&log, "OHFD_TX").expect("OHFD_TX must be sent");
        assert_eq!(cmd["callsign"], serde_json::json!("NT7S"), "{cmd}");
        assert_eq!(cmd["ssid"], serde_json::json!(7), "{cmd}");
        // Default config: pwr_dbm=40, ohfd_tx_backoff_db=10.0, mode=Auto -> power_dbm=30, backoff=10.0.
        assert_eq!(cmd["power_dbm"], serde_json::json!(30), "{cmd}");
        assert_eq!(cmd["tx_backoff_db"], serde_json::json!(10.0), "{cmd}");

        // Fixed power override + custom backoff + OHFD_ABORT.
        ctrl.set_ohfd_tx_backoff_db(15.0, false);
        ctrl.state.lock().unwrap().config.ohfd_tx_power_mode = OhfdTxPowerMode::Fixed;
        ctrl.state.lock().unwrap().config.ohfd_tx_power_dbm = 37;
        log.lock().unwrap().clear();
        ctrl.send_ohfd_beacon("OHFD60", None);
        let cmd2 = FakeDaemon::wait_for_cmd(&log, "OHFD_TX").expect("second OHFD_TX");
        assert_eq!(cmd2["power_dbm"], serde_json::json!(37), "{cmd2}");
        assert_eq!(cmd2["tx_backoff_db"], serde_json::json!(15.0), "{cmd2}");

        // Omit power mode omits power_dbm from JSON.
        ctrl.state.lock().unwrap().config.ohfd_tx_power_mode = OhfdTxPowerMode::Omit;
        log.lock().unwrap().clear();
        ctrl.send_ohfd_beacon("OHFD30", None);
        let cmd3 = FakeDaemon::wait_for_cmd(&log, "OHFD_TX").expect("third OHFD_TX");
        assert!(cmd3.get("power_dbm").is_none(), "Omit mode must omit power_dbm: {cmd3}");

        // PR #100 review: a daemon that does not advertise backoff support would drop
        // `tx_backoff_db` and key at full drive, so a backed-off OHFD TX must not be sent to it.
        let mut old_daemon = blank_link_status();
        old_daemon.ohfd_tx_backoff_supported = false;
        ctrl.state.lock().unwrap().link_status = Some(old_daemon.clone());
        log.lock().unwrap().clear();
        ctrl.send_ohfd_beacon("OHFD30", None);
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            !log.lock().unwrap().iter().any(|v| v["cmd"] == "OHFD_TX"),
            "backed-off OHFD_TX must not reach a daemon that ignores tx_backoff_db"
        );
        let notice = ctrl.state.lock().unwrap().last_notice.clone().unwrap_or_default();
        assert!(notice.contains("too old"), "operator must be told why: {notice}");
        // 0 dB backoff is safe on an old daemon; a supporting daemon gets any backoff.
        ctrl.set_ohfd_tx_backoff_db(0.0, false);
        ctrl.send_ohfd_beacon("OHFD30", None);
        assert!(FakeDaemon::wait_for_cmd(&log, "OHFD_TX").is_some(), "0 dB TX must be sent");
        ctrl.set_ohfd_tx_backoff_db(10.0, false);
        old_daemon.ohfd_tx_backoff_supported = true;
        old_daemon.ohfd_tx_active = true;
        ctrl.state.lock().unwrap().link_status = Some(old_daemon);
        log.lock().unwrap().clear();
        ctrl.send_ohfd_beacon("OHFD30", None);
        let cmd4 = FakeDaemon::wait_for_cmd(&log, "OHFD_TX").expect("supporting daemon gets TX");
        assert_eq!(cmd4["tx_backoff_db"], serde_json::json!(10.0), "{cmd4}");

        ctrl.abort_ohfd_tx();
        let abort_cmd = FakeDaemon::wait_for_cmd(&log, "OHFD_ABORT").expect("OHFD_ABORT must be sent");
        assert_eq!(abort_cmd["cmd"], serde_json::json!("OHFD_ABORT"));

        // Disconnect without clearing link_status must clear stale `ohfd_tx_active`.
        ctrl.state.lock().unwrap().on_modem_disconnected("dropped", false);
        assert!(
            !ctrl
                .state
                .lock()
                .unwrap()
                .link_status
                .as_ref()
                .unwrap()
                .ohfd_tx_active,
            "disconnect must clear stale ohfd_tx_active"
        );
    }

    #[test]
    fn qsy_setup_policy_is_pushed_to_an_attached_daemon() {
        use crate::testkit::FakeDaemon;
        let ctrl = std::sync::Arc::new(crate::state::AppController::new(
            ClientConfig::default(),
            std::sync::Arc::new(|| {}),
        ));
        // Offline: config only, no "Modem is offline" error for a Setup edit.
        ctrl.set_qsy_config_live(Some(false), None);
        std::thread::sleep(std::time::Duration::from_millis(50));
        {
            let st = ctrl.state.lock().unwrap();
            assert!(!st.config.qsy_auto_same_band);
            assert!(st.last_notice.is_none(), "offline Setup edit must not raise an error");
        }
        let (conn, log) = FakeDaemon::spawn(|_| serde_json::json!({"ok": true}));
        ctrl.attach_connection_for_test(conn);
        ctrl.set_qsy_config_live(None, Some(vec!["40m".into()]));
        let cmd = FakeDaemon::wait_for_cmd(&log, "SET_QSY_CONFIG")
            .expect("Setup QSY change must reach the running daemon");
        assert_eq!(cmd["auto_bands"], serde_json::json!(["40m"]));
    }

    #[cfg(unix)]
    #[test]
    fn bulletin_file_size_is_checked_before_reading() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ohf-bul-size-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // Oversized (sparse) and unreadable: only a metadata check can report "too large";
        // reading it first fails with "permission denied" instead.
        let big = dir.join("big.bin");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(ohf_proto::MAX_BULLETIN_BYTES as u64 + 1).unwrap();
        drop(f);
        std::fs::set_permissions(&big, std::fs::Permissions::from_mode(0o000)).unwrap();
        let err = read_bulletin_file(&big).unwrap_err();
        assert!(err.contains("too large"), "{err}");

        // Normal file is read as-is.
        let ok = dir.join("ok.txt");
        std::fs::write(&ok, b"net bulletin").unwrap();
        assert_eq!(read_bulletin_file(&ok).unwrap(), b"net bulletin");

        let _ = std::fs::set_permissions(&big, std::fs::Permissions::from_mode(0o600));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn profile_sync_reloads_live_registry_and_pushes_updated_active_profile() {
        use ohf_proto::{builtin_profile, ProfileRegistry, ProfileSource};

        let root = std::env::temp_dir().join(format!("ohf_sync_apply_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut st = crate::state::AppState::new(ClientConfig::default(), None);
        st.bandplan_registry = ProfileRegistry::load_from_dir(&root);
        st.config.bandplan_profile_id = "uk-rsgb".into();

        // While the sync ran: a custom profile was saved through the live registry...
        let mut custom = builtin_profile("iaru-r1").unwrap();
        custom.id = "my-club".into();
        st.bandplan_registry.save_custom(&custom).unwrap();
        // ...and the sync installed a newer uk-rsgb into verified/ on disk.
        let mut uk = builtin_profile("uk-rsgb").unwrap();
        uk.revision = "2099-01-01".into();
        let mut other = ProfileRegistry::load_from_dir(&root);
        other
            .save_verified_toml("uk-rsgb", &uk.to_toml_pretty().unwrap())
            .unwrap();

        let push = st.apply_profile_sync_outcome(Ok((vec!["uk-rsgb".into()], 0)));
        let (p, _enf) = push.expect("active profile updated by sync must be pushed to the daemon");
        assert_eq!(p.revision, "2099-01-01");
        assert_eq!(st.active_bandplan().source, ProfileSource::Verified);
        assert!(st.bandplan_registry.get("my-club").is_some(), "custom saved during sync lost");

        // Installing some other profile doesn't push.
        assert!(st
            .apply_profile_sync_outcome(Ok((vec!["iaru-r3".into()], 1)))
            .is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn disconnect_and_state_drop_clear_stale_qsy_modals_and_sanitize_auto_bands() {
        use ohf_proto::ServerEvent;

        let cfg = ClientConfig {
            qsy_auto_bands: vec!["40M".into(), "bogus_band".into(), "4m".into(), "40m".into()],
            ..Default::default()
        };
        let args = crate::supervisor::build_daemon_args(&cfg, None);
        let idx = args.iter().position(|a| a == "--auto-bands").expect("--auto-bands emitted");
        assert_eq!(args[idx + 1], "40m,4m");

        let mut st = crate::state::AppState::new(cfg, None);
        st.pending_qsy = Some(PendingQsyPrompt {
            qid: 3,
            peer: "W7AW".into(),
            from_hz: 14_115_000.0,
            to_hz: 7_088_000.0,
            from_band: Some("20m".into()),
            to_band: Some("40m".into()),
            is_cross_band: true,
            narrow: false,
            fallback_sec: 15,
            advisory: None,
            reason: None,
        });
        st.pending_qsy_confirm = Some(PendingQsyConfirm {
            freq_hz: 7_088_000.0,
            fallback_sec: None,
            narrow: Some(false),
            reason: None,
            message: "confirm cross-band".into(),
        });
        st.apply_event(ServerEvent::State {
            state: "IDLE".into(),
            peer: None,
        });
        assert!(st.pending_qsy.is_none());
        assert!(st.pending_qsy_confirm.is_none());

        // Re-arm and verify on_modem_disconnected clears modals + transient link_status fields.
        st.pending_qsy_confirm = Some(PendingQsyConfirm {
            freq_hz: 7_088_000.0,
            fallback_sec: None,
            narrow: None,
            reason: None,
            message: "confirm".into(),
        });
        st.on_modem_disconnected("stopped", false);
        assert!(st.pending_qsy.is_none());
        assert!(st.pending_qsy_confirm.is_none());
    }

    #[test]
    fn narrow_slots_and_mode_options_push_live_and_persist_to_profile() {
        use crate::testkit::FakeDaemon;
        let prof = format!("test-live-slots-{}", std::process::id());
        let cfg_path = ClientConfig::config_path_for(Some(&prof));
        let _ = std::fs::remove_file(&cfg_path);

        let ctrl = std::sync::Arc::new(crate::state::AppController::with_profile(
            ClientConfig::default(),
            Some(prof.clone()),
            std::sync::Arc::new(|| {}),
        ));
        ctrl.state.lock().unwrap().link_status = Some(ohf_proto::LinkStatus {
            callsign: "M9IAN".into(),
            state: "IDLE".into(),
            peer: None,
            session_id: 0,
            last_disconnect_reason: None,
            tx_gear: "G2".into(),
            tx_bps: 1800,
            narrow_only: false,
            narrow_locked: false,
            unattended: false,
            regulatory_blocks: 0,
            channel_busy: false,
            ignore_busy: false,
            session_carrier_hz: 1500.0,
            narrow_slots_hz: vec![],
            monitor_dgrams: false,
            dial_freq_hz: Some(3_581_000.0),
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
            tx_pending: vec![],
            tx_history: vec![],
            rx_snr_db: None,
            rx_evm_db: None,
            tx_check: ohf_proto::TxCheckStatus {
                state: "none".into(),
                reports: 0,
                best_evm_db: None,
                best_peer: None,
                best_gear: None,
                best_utc: None,
                hint: None,
            },
            rx_cfo_hz: 0.0,
            hum_freq_hz: 0.0,
            delay_spread_ms: 0.0,
            doppler_coherence: 1.0,
            tx_queue_bytes: 0,
            pending_dgrams: 0,
            pending_beacons: 0,
            heard_count: 0,
            in_flight_seq: None,
            in_flight_rv: None,
            frames_tx: 0,
            frames_rx: 0,
            harq_repairs_tx: 0,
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
            beacon_grid: String::new(),
            beacon_interval_sec: 0.0,
            id_count: 0,
            id_due_in_sec: 600.0,
            cw_id_enabled: false,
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
            profile_id: "uk-rsgb".into(),
            profile_name: "United Kingdom (RSGB 2026 / Ofcom)".into(),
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

        let (conn, log) = FakeDaemon::spawn(|cmd| match cmd["cmd"].as_str().unwrap_or("") {
            "SET_NARROW_SLOTS" => {
                let en = cmd["enabled"].as_bool().unwrap_or(false);
                let slots = if en {
                    serde_json::json!([600.0, 1150.0, 1700.0, 2250.0])
                } else {
                    serde_json::json!([])
                };
                serde_json::json!({"ok": true, "cmd": "SET_NARROW_SLOTS", "enabled": en, "narrow_slots_hz": slots})
            }
            "SET_MONITOR" => serde_json::json!({"ok": true, "cmd": "SET_MONITOR", "monitor_dgrams": cmd["enabled"]}),
            "SET_CW_ID" => serde_json::json!({"ok": true, "cmd": "SET_CW_ID", "cw_id_enabled": cmd["enabled"]}),
            "SET_NARROW_ONLY" => serde_json::json!({"ok": true, "cmd": "SET_NARROW_ONLY", "narrow_only": cmd["enabled"]}),
            _ => serde_json::json!({"ok": true}),
        });
        ctrl.attach_connection_for_test(conn);

        // Enable 4-Slot 500 Hz RX live
        ctrl.set_narrow_slots_live(true);
        let cmd = FakeDaemon::wait_for_cmd(&log, "SET_NARROW_SLOTS").expect("SET_NARROW_SLOTS sent");
        assert_eq!(cmd["enabled"], serde_json::json!(true));
        let start = std::time::Instant::now();
        while ctrl.state.lock().unwrap().link_status.as_ref().unwrap().narrow_slots_hz.is_empty()
            && start.elapsed() < std::time::Duration::from_secs(5)
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            ctrl.state.lock().unwrap().link_status.as_ref().unwrap().narrow_slots_hz,
            ohf_proto::DEFAULT_NARROW_SLOTS_HZ.to_vec()
        );
        assert!(ClientConfig::load_profile(Some(&prof)).narrow_slots_enabled);

        // Monitor, CW ID, and Narrow Only setup toggles also push live
        ctrl.set_monitor_dgrams_live(true);
        assert!(FakeDaemon::wait_for_cmd(&log, "SET_MONITOR").is_some());
        ctrl.set_cw_id_live(true);
        assert!(FakeDaemon::wait_for_cmd(&log, "SET_CW_ID").is_some());
        ctrl.set_narrow_only_setup(true);
        assert!(FakeDaemon::wait_for_cmd(&log, "SET_NARROW_ONLY").is_some());

        let start = std::time::Instant::now();
        while (!ctrl.state.lock().unwrap().link_status.as_ref().unwrap().narrow_only
            || !ctrl.state.lock().unwrap().link_status.as_ref().unwrap().monitor_dgrams
            || !ctrl.state.lock().unwrap().link_status.as_ref().unwrap().cw_id_enabled)
            && start.elapsed() < std::time::Duration::from_secs(5)
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let disk = ClientConfig::load_profile(Some(&prof));
        assert!(disk.narrow_slots_enabled);
        assert!(disk.monitor_dgrams);
        assert!(disk.cw_id_enabled);
        assert!(disk.narrow_only);

        let _ = std::fs::remove_file(&cfg_path);
    }

    #[test]
    fn rapid_qso_cq_defaults_to_cq_de_call_grid_and_supports_custom_templates() {
        let cfg = ClientConfig::default();
        assert_eq!(cfg.rapid_qso_cq, DEFAULT_RAPID_QSO_CQ);
        assert!(!cfg.rapid_qso_cq.to_ascii_uppercase().contains("POTA"));

        assert_eq!(
            format_rapid_qso_cq(&cfg.rapid_qso_cq, "nt7s", "cn85kc"),
            "CQ DE NT7S CN85kc"
        );
        assert_eq!(
            format_rapid_qso_cq(&cfg.rapid_qso_cq, "NT7S", ""),
            "CQ DE NT7S"
        );
        assert_eq!(
            format_rapid_qso_cq("CQ POTA US-1234 DE {call} {grid}", "nt7s", "CN85"),
            "CQ POTA US-1234 DE NT7S CN85"
        );
        assert_eq!(
            format_rapid_qso_cq("CQ DX DE NT7S", "NT7S", "CN85"),
            "CQ DX DE NT7S"
        );
        // Empty template safely falls back to the default template
        assert_eq!(format_rapid_qso_cq("   ", "NT7S", "CN85"), "CQ DE NT7S CN85");

        // TOML round-trip preserves custom rapid_qso_cq and omits default fallback cleanly
        let custom = ClientConfig {
            rapid_qso_cq: "CQ SOTA DE {CALL} {GRID}".into(),
            ..Default::default()
        };
        let toml_s = toml::to_string_pretty(&custom).unwrap();
        let parsed: ClientConfig = toml::from_str(&toml_s).unwrap();
        assert_eq!(parsed.rapid_qso_cq, "CQ SOTA DE {CALL} {GRID}");
    }

    #[test]
    fn chat_and_qso_feed_stamp_rf_freq_across_band_changes() {
        use ohf_proto::ServerEvent;

        assert_eq!(format_rf_freq_mhz(Some(14_146_500.0)).as_deref(), Some("14.1465 MHz"));
        assert_eq!(format_rf_freq_mhz(Some(0.0)), None);
        assert_eq!(format_rf_freq_mhz(None), None);

        let mut st = AppState::new(ClientConfig::default(), None);
        // 20m incoming DGRAM
        st.apply_event(ServerEvent::DgramRx {
            src: "K5PO".into(),
            dst: "CQ".into(),
            addressed_to_us: true,
            stream_id: 0,
            seq: 1,
            gear: "N2".into(),
            snr_db: Some(8.5),
            evm_db: Some(-14.0),
            cfo_hz: None,
            carrier_hz: Some(1500.0),
            rf_freq_hz: Some(14_146_500.0),
            delay_spread_ms: None,
            coherence: None,
            data_b64: "Q1EgREUgSzVQTw==".into(),
        });
        // Later switch to 40m
        st.apply_event(ServerEvent::DgramRx {
            src: "W7AW".into(),
            dst: "CQ".into(),
            addressed_to_us: true,
            stream_id: 0,
            seq: 2,
            gear: "G2".into(),
            snr_db: Some(12.0),
            evm_db: Some(-19.0),
            cfo_hz: None,
            carrier_hz: Some(1500.0),
            rf_freq_hz: Some(7_089_500.0),
            delay_spread_ms: None,
            coherence: None,
            data_b64: "Q1EgREUgVzdBVw==".into(),
        });

        assert_eq!(st.chat.len(), 2);
        assert_eq!(st.chat[0].rf_freq_hz, Some(14_146_500.0));
        assert_eq!(st.chat[1].rf_freq_hz, Some(7_089_500.0));
        assert_eq!(st.qso_feed.len(), 2);
        assert_eq!(st.qso_feed[0].rf_freq_hz, Some(14_146_500.0));
        assert_eq!(st.qso_feed[1].rf_freq_hz, Some(7_089_500.0));
    }

    #[test]
    fn file_abort_events_update_transfer_cards_and_controller_sends_stream_abort() {
        use std::sync::Arc;
        use crate::testkit::FakeDaemon;
        use ohf_proto::ServerEvent;

        let ctrl = AppController::new(ClientConfig::default(), Arc::new(|| {}));
        let (conn, log) = FakeDaemon::spawn(|cmd| match cmd["cmd"].as_str().unwrap_or("") {
            "STREAM_ABORT" => serde_json::json!({
                "ok": true,
                "cmd": "STREAM_ABORT",
                "stream_id": cmd["stream_id"],
                "side": cmd["side"],
                "aborted": true
            }),
            _ => serde_json::json!({"ok": true}),
        });
        ctrl.attach_connection_for_test(conn);

        {
            let mut st = ctrl.state.lock().unwrap();
            st.transfers.push(FileTransferItem {
                id: 1,
                dir: TransferDir::Outgoing,
                name: "big.zip".into(),
                size: 100_000,
                bytes_done: 20_000,
                peer: "K5PO".into(),
                sha256: String::new(),
                sha_ok: None,
                path: None,
                done: false,
                error: None,
            });
            st.transfers.push(FileTransferItem {
                id: 2,
                dir: TransferDir::Incoming,
                name: "photo.jpg".into(),
                size: 50_000,
                bytes_done: 10_000,
                peer: "K5PO".into(),
                sha256: String::new(),
                sha_ok: None,
                path: None,
                done: false,
                error: None,
            });
        }

        ctrl.abort_file_transfer(TransferDir::Outgoing);
        let cmd = FakeDaemon::wait_for_cmd(&log, "STREAM_ABORT").expect("STREAM_ABORT sent");
        assert_eq!(cmd["stream_id"], serde_json::json!(2));
        assert_eq!(cmd["side"], serde_json::json!("tx"));

        // Local StreamAbort event marks the outgoing card done with an abort message
        {
            let mut st = ctrl.state.lock().unwrap();
            st.apply_event(ServerEvent::StreamAbort {
                stream_id: 2,
                side: "tx".into(),
                by: "local".into(),
            });
            assert!(st.transfers[0].done);
            assert!(st.transfers[0].error.as_deref().unwrap_or("").contains("Aborted"));

            // Incoming FileRx aborted event marks the incoming card done with error
            st.apply_event(ServerEvent::FileRx {
                phase: "aborted".into(),
                name: Some("photo.jpg".into()),
                size: Some(50_000),
                bytes_rx: Some(10_000),
                pct: None,
                path: None,
                sha256: None,
                sha_ok: None,
                snr_db: None,
                peer: Some("K5PO".into()),
                error: Some("Aborted by peer".into()),
            });
            assert!(st.transfers[1].done);
            assert_eq!(st.transfers[1].error.as_deref(), Some("Aborted by peer"));
        }
    }

    #[test]
    fn stream_abort_marks_every_queued_card_and_cq_placeholders_ignore_case_pr81() {
        use ohf_proto::ServerEvent;

        let mut st = AppState::new(ClientConfig::default(), None);
        for (id, name) in [(1, "a.zip"), (2, "b.zip")] {
            st.transfers.push(FileTransferItem {
                id,
                dir: TransferDir::Outgoing,
                name: name.into(),
                size: 10_000,
                bytes_done: if id == 1 { 4_000 } else { 0 },
                peer: "K5PO".into(),
                sha256: String::new(),
                sha_ok: None,
                path: None,
                done: false,
                error: None,
            });
        }
        // The daemon drops the whole Stream #2 queue, so the file on the air (a.zip, the OLDEST
        // card) must not be left "sending" forever.
        st.apply_event(ServerEvent::StreamAbort {
            stream_id: 2,
            side: "tx".into(),
            by: "local".into(),
        });
        assert!(st.transfers.iter().all(|t| t.done && t.error.is_some()));

        assert_eq!(
            format_rapid_qso_cq("CQ DE {Call} {Grid}", "nt7s", "CN85kc"),
            "CQ DE NT7S CN85kc"
        );
        assert_eq!(format_rapid_qso_cq("{cAlL}{CALL}", "nt7s", ""), "NT7SNT7S");
    }

    #[test]
    fn sync_auto_cq_text_updates_after_wizard_and_preserves_manual_edits() {
        let mut cq_input = "CQ DE N0CALL".to_owned();
        let mut cq_auto = cq_input.clone();

        // Completing the First-Run Wizard replaces "CQ DE N0CALL" with the real callsign and grid.
        sync_auto_cq_text(&mut cq_input, &mut cq_auto, "CQ DE W7XYZ CN85kc".into());
        assert_eq!(cq_input, "CQ DE W7XYZ CN85kc");

        // Editing the CQ template updates the untouched text.
        sync_auto_cq_text(&mut cq_input, &mut cq_auto, "CQ POTA US-1234 DE W7XYZ CN85kc".into());
        assert_eq!(cq_input, "CQ POTA US-1234 DE W7XYZ CN85kc");

        // A manual edit survives later config changes.
        cq_input = "CQ DX W7XYZ".into();
        sync_auto_cq_text(&mut cq_input, &mut cq_auto, "CQ DE W7XYZ CN85".into());
        assert_eq!(cq_input, "CQ DX W7XYZ");
    }

    #[test]
    fn pskreporter_mismatch_warning_only_when_restart_helps_pr81() {
        let mut cfg = ClientConfig {
            pskreporter_enabled: true,
            ..Default::default()
        };
        assert!(cfg.pskreporter_running_mismatch_warning(None).is_none(), "older daemon: unknown");
        assert!(cfg.pskreporter_running_mismatch_warning(Some(true)).is_none());
        assert!(cfg
            .pskreporter_running_mismatch_warning(Some(false))
            .is_some_and(|w| w.contains("restart")));
        cfg.pskreporter_enabled = false;
        assert!(cfg.pskreporter_running_mismatch_warning(Some(true)).is_some());
        // Local Setup cannot restart a remote daemon.
        cfg.daemon_mode = DaemonMode::Remote;
        assert!(cfg.pskreporter_running_mismatch_warning(Some(true)).is_none());
        // Simulated UDP backend with the default live host intentionally omits `--pskreporter`,
        // so `running=false` is expected and must not prompt a futile restart.
        cfg.daemon_mode = DaemonMode::ManagedLocal;
        cfg.audio_backend = "udp".into();
        cfg.pskreporter_enabled = true;
        assert!(cfg.pskreporter_running_mismatch_warning(Some(false)).is_none());
        cfg.pskreporter_host = "127.0.0.1".into();
        assert!(cfg.pskreporter_running_mismatch_warning(Some(false)).is_some());
    }

    #[test]
    fn github_issue_url_prefills_title_with_current_version() {
        let mut st = AppState::new(ClientConfig::default(), None);
        st.config.callsign = "NT7S".into();
        let input = DiagnosticReportInput {
            kind: ReportKind::Bug,
            rig_model: "Yaesu FT-857D".into(),
            band_power: "20m 25W".into(),
            summary: "TX audio silent on DIG mode".into(),
            include_failed_wavs: false,
        };
        let url = build_github_issue_url(&st, &input);
        assert!(url.contains("&title="), "expected pre-filled title in URL: {url}");
        assert!(
            url.contains(&format!("ohf-gui%20{CURRENT_VERSION}")),
            "expected current version in title: {url}"
        );
        assert!(!url.contains("0.4.0-beta.1"));
    }

    #[test]
    fn dgram_rf_freq_matches_engine_carrier_rules_and_start_closes_replaced_incoming_pr81() {
        use std::sync::Arc;
        use ohf_proto::{LinkStatus, ServerEvent};

        let ctrl = AppController::new(ClientConfig::default(), Arc::new(|| {}));
        {
            let mut st = ctrl.state.lock().unwrap();
            let ls: LinkStatus = serde_json::from_value(serde_json::json!({
                "callsign": "NT7S",
                "state": "CONNECTED",
                "peer": "K5PO",
                "session_id": 1,
                "tx_gear": "N1",
                "tx_bps": 240,
                "narrow_only": false,
                "narrow_locked": false,
                "unattended": false,
                "regulatory_blocks": 0,
                "channel_busy": false,
                "ignore_busy": false,
                "session_carrier_hz": 600.0,
                "narrow_slots_hz": [],
                "monitor_dgrams": false,
                "dial_freq_hz": 14_145_000.0,
                "rx_snr_db": null,
                "rx_evm_db": null,
                "tx_check": { "state": "none", "reports": 0 },
                "rx_cfo_hz": 0.0,
                "hum_freq_hz": 0.0,
                "delay_spread_ms": 0.0,
                "doppler_coherence": 1.0,
                "tx_queue_bytes": 0,
                "pending_dgrams": 0,
                "pending_beacons": 0,
                "heard_count": 0,
                "in_flight_seq": null,
                "in_flight_rv": null,
                "frames_tx": 0,
                "frames_rx": 0,
                "harq_repairs_tx": 0,
                "harq_repairs_rx": 0,
                "bytes_tx_app": 0,
                "bytes_rx_app": 0,
                "bytes_tx_wire": 0,
                "id_due_in_sec": 600.0
            }))
            .unwrap();
            st.link_status = Some(ls);
        }

        // Wide gear G2 always transmits at 1500 Hz even if carrier_hz=Some(600.0) or session_carrier=600 Hz
        ctrl.send_dgram("CQ", "CQ WIDE", 0, Some("G2".into()), Some(600.0));
        // Narrow gear N1 with explicit slot 600 Hz stamps dial + 600 Hz
        ctrl.send_dgram("CQ", "CQ NARROW", 0, Some("N1".into()), Some(600.0));
        // Narrow gear N1 with carrier_hz=None stamps dial + 1500 Hz (matches engine.rs)
        ctrl.send_dgram("CQ", "CQ NARROW DEFAULT", 0, Some("N1".into()), None);

        let mut st = ctrl.state.lock().unwrap();
        let freqs: Vec<Option<f64>> = st.chat.iter().map(|m| m.rf_freq_hz).collect();
        assert_eq!(
            freqs,
            vec![
                Some(14_146_500.0),
                Some(14_145_600.0),
                Some(14_146_500.0),
            ]
        );

        // Finding #7 defense-in-depth: a new incoming `start` closes any stale unfinished incoming card
        st.apply_event(ServerEvent::FileRx {
            phase: "start".into(),
            name: Some("first.bin".into()),
            size: Some(4096),
            bytes_rx: Some(0),
            pct: Some(0.0),
            path: None,
            sha256: None,
            sha_ok: None,
            snr_db: None,
            peer: Some("K5PO".into()),
            error: None,
        });
        assert!(!st.transfers[0].done);
        st.apply_event(ServerEvent::FileRx {
            phase: "start".into(),
            name: Some("second.bin".into()),
            size: Some(1024),
            bytes_rx: Some(0),
            pct: Some(0.0),
            path: None,
            sha256: None,
            sha_ok: None,
            snr_db: None,
            peer: Some("K5PO".into()),
            error: None,
        });
        assert_eq!(st.transfers.len(), 2);
        assert!(st.transfers[0].done && st.transfers[0].error.is_some());
        assert!(!st.transfers[1].done);
    }

    #[test]
    fn cat_live_transitions_surface_offline_and_reconnect_alerts() {
        use ohf_proto::{LinkStatus, ServerEvent};

        let base_json = serde_json::json!({
            "callsign": "K5PO",
            "state": "IDLE",
            "peer": null,
            "session_id": 0,
            "last_disconnect_reason": null,
            "tx_gear": "G2",
            "tx_bps": 1800,
            "narrow_only": false,
            "narrow_locked": false,
            "unattended": false,
            "regulatory_blocks": 0,
            "channel_busy": false,
            "ignore_busy": false,
            "session_carrier_hz": 1500.0,
            "narrow_slots_hz": [],
            "monitor_dgrams": false,
            "dial_freq_hz": 14_145_000.0,
            "cat_live": true,
            "rx_snr_db": null,
            "rx_evm_db": null,
            "tx_check": { "state": "untested", "reports": 0, "best_evm_db": null },
            "rx_cfo_hz": 0.0,
            "hum_freq_hz": 0.0,
            "delay_spread_ms": 0.0,
            "doppler_coherence": 1.0,
            "tx_queue_bytes": 0,
            "pending_dgrams": 0,
            "pending_beacons": 0,
            "heard_count": 0,
            "in_flight_seq": null,
            "in_flight_rv": null,
            "frames_tx": 0,
            "frames_rx": 0,
            "harq_repairs_tx": 0,
            "harq_repairs_rx": 0,
            "bytes_tx_app": 0,
            "bytes_rx_app": 0,
            "bytes_tx_wire": 0
        });
        let base: LinkStatus = serde_json::from_value(base_json).unwrap();

        let mut st = AppState::new(ClientConfig::default(), None);
        st.apply_event(ServerEvent::LinkStatus(Box::new(base.clone())));
        assert!(st.last_notice.is_none());
        assert!(st.chat.is_empty());

        // CAT drops offline -> clear notice + CAT system chat alert
        let mut cat_down = base.clone();
        cat_down.cat_live = Some(false);
        st.apply_event(ServerEvent::LinkStatus(Box::new(cat_down.clone())));
        assert!(
            st.last_notice
                .as_deref()
                .is_some_and(|n| n.contains("CAT offline")),
            "expected CAT offline notice, got {:?}",
            st.last_notice
        );
        assert_eq!(
            st.chat.iter().filter(|m| m.from == "CAT" && m.is_system).count(),
            1,
            "expected one CAT offline chat alert"
        );

        // Repeated offline poll does not duplicate the CAT chat alert
        st.apply_event(ServerEvent::LinkStatus(Box::new(cat_down.clone())));
        assert_eq!(
            st.chat.iter().filter(|m| m.from == "CAT" && m.is_system).count(),
            1,
            "repeated CAT offline status must not spam duplicate chat alerts"
        );

        // CAT recovers -> clear reconnect notice + CAT system chat alert
        st.apply_event(ServerEvent::LinkStatus(Box::new(base)));
        assert_eq!(st.last_notice.as_deref(), Some("CAT reconnected."));
        assert!(
            st.chat
                .back()
                .is_some_and(|m| m.from == "CAT" && m.is_system && m.text == "CAT reconnected."),
            "expected CAT reconnected chat alert, got {:?}",
            st.chat.back().map(|m| (&m.from, &m.text))
        );

        // Starting directly with CAT offline sets the notice without spamming a chat drop alert
        let mut st_cold = AppState::new(ClientConfig::default(), None);
        st_cold.apply_event(ServerEvent::LinkStatus(Box::new(cat_down)));
        assert!(
            st_cold
                .last_notice
                .as_deref()
                .is_some_and(|n| n.contains("CAT offline")),
            "expected CAT offline notice on initial offline status"
        );
        assert!(
            st_cold.chat.is_empty(),
            "initial offline status should not push a disconnect chat line"
        );
    }
}
