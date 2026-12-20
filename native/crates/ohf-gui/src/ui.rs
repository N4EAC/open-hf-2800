//! Main operator GUI layout: Top RF/Link HUD, Chat & Files, Rapid QSO (4-Slot), Winlink Bridge & Setup Wizard.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::Utc;
use eframe::egui::{self, Color32, RichText};
use ohf_app::{
    build_github_issue_url, build_mailto_url, detect_install_kind, ensure_qsl_templates_seeded,
    export_diagnostics_bundle, format_plain_summary, format_rapid_qso_cq, format_rf_freq_mhz,
    sync_auto_cq_text,
    freq_to_band, import_qsl_template, list_qsl_templates, parse_qsy_input_for_profile,
    render_qsl_for_state, AppController, ConnectionState, DaemonMode, DiagnosticReportInput,
    ExportedBundle, FeatureSupport, FrontendParity, ProfileSyncState, PttKind, QslTemplateEntry,
    QsoLogEntry, ReportKind, TransferDir, UiFeature, UpdateState, AGENT_INSTRUCTIONS_FILENAME,
    CURRENT_VERSION, DEFAULT_RAPID_QSO_CQ, DEFAULT_REPORT_EMAIL, DEFAULT_TEMPLATE_FILENAME,
    GITHUB_RELEASES_PAGE,
};
use ohf_proto::{
    state_flags, AdvisoryKind, BandplanError, BandplanProfile, CalibrateMode, CallingMode,
    CallingPreset, ProfileSource, StreamId, DEFAULT_NARROW_SLOTS_HZ, USB_CARRIER_HZ,
};

use crate::deep_snr_tab::{show_deep_snr_tab, DeepSnrTabState};
use crate::rf_deck::show_rf_deck;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTab {
    ChatFiles,
    RapidQso,
    Roundtable,
    DeepSnr,
    Winlink,
    Setup,
}

#[derive(Debug, Clone)]
enum ProfileImportOutcome {
    Imported(String),
    ConfirmOverwrite { id: String, src: PathBuf },
    Error(String),
}

pub struct OhfGuiApp {
    ctrl: Arc<AppController>,
    tab: ActiveTab,
    capture_dir: Option<PathBuf>,
    capture_step: usize,
    capture_wait_frames: usize,
    capture_requested: bool,
    capture_shot: Arc<Mutex<Option<Arc<egui::ColorImage>>>>,
    // Chat & Files form state
    connect_peer_input: String,
    was_connected: bool,
    connect_gear: String,
    last_wide_connect_gear: String,
    last_narrow_only: bool,
    chat_input: String,
    cq_input: String,
    /// Last auto-expanded `rapid_qso_cq` value placed in `cq_input`, so updating callsign/grid in
    /// the First-Run Wizard or Setup (or editing Tab 2 `CQ Msg:`) refreshes `cq_input` unless the
    /// operator manually typed custom text into Tab 1.
    cq_input_auto: String,
    rapid_cq_dirty: bool,
    auto_cq_interval_sec: u32,
    auto_cq_timeout_min: u32,
    auto_cq_stop_on_reply: bool,
    file_path_input: String,
    // QSL Card Studio modal state
    show_qsl_modal: bool,
    qsl_templates: Vec<QslTemplateEntry>,
    qsl_selected_template: String,
    qsl_peer_override: String,
    qsl_feedback_msg: Option<String>,
    qsl_import_result: Arc<Mutex<Option<Result<QslTemplateEntry, String>>>>,
    // QSO form state
    qso_call: String,
    qso_grid: String,
    qso_rst_sent: String,
    qso_rst_rcvd: String,
    qso_comment: String,
    qso_custom_msg: String,
    selected_heard: Option<String>,
    // Roundtable & FLAMP Bulletin form state
    tg_join_input: String,
    tg_active_target: String,
    tg_msg_input: String,
    bul_dst_input: String,
    bul_title_input: String,
    bul_body_input: String,
    bul_file_input: String,
    bul_compress: bool,
    // Frequency entry
    freq_mhz_input: String,
    show_logs_drawer: bool,
    show_report_modal: bool,
    show_update_modal: bool,
    // Bandplan Profile Duplicate & Customize modal state
    show_profile_modal: bool,
    profile_edit_draft: Option<BandplanProfile>,
    profile_edit_id: String,
    profile_edit_name: String,
    profile_edit_new_band: String,
    profile_edit_new_label: String,
    profile_edit_new_mhz: String,
    profile_edit_new_narrow: bool,
    profile_edit_new_note: String,
    profile_edit_feedback: Option<String>,
    profile_import_result: Arc<Mutex<Option<ProfileImportOutcome>>>,
    pending_profile_overwrite: Option<(String, PathBuf)>,
    /// Per-tab: was anything pending (or TX Hold on) last frame? Used to pop the TX queue panel open once.
    txq_was_active: std::collections::HashMap<String, bool>,
    report_input: DiagnosticReportInput,
    last_exported_bundle: Option<ExportedBundle>,
    report_feedback_msg: Option<String>,
    deck_height: f32,
    // Setup: "Auto-expire pending TX (seconds)" text and its validation message (None = valid).
    tx_expire_input: String,
    tx_expire_err: Option<String>,
    // Setup: "Auto-Join Talkgroups" comma-separated list and validation message (None = valid).
    default_talkgroups_input: String,
    default_talkgroups_err: Option<String>,
    // Setup & session: Coordinated CAT QSY inputs, antenna whitelist, and cross-band confirm modal.
    qsy_peer_input: String,
    qsy_peer_narrow: bool,
    /// Outgoing QSY awaiting the operator's confirm (cross-band or bandplan advisory).
    qsy_confirm_modal: Option<ohf_app::PendingQsyConfirm>,
    /// Setup changed the QSY auto-accept policy; pushed live once the state lock is released.
    pending_qsy_cfg_push: Option<(Option<bool>, Option<Vec<String>>)>,
    qsy_auto_bands_input: String,
    qsy_auto_bands_err: Option<String>,
    // Setup & Deep-SNR tab: OHFD30/60/120 center frequency input, deferred live actions & tab state.
    ohfd_center_input: String,
    ohfd_center_err: Option<String>,
    pending_ohfd_cfg_push: Option<(Option<bool>, Option<f32>)>,
    deep_snr_tab: DeepSnrTabState,
    // Setup: opt-in iGate / reporting fan-out port validation state.
    aprs_port_input: String,
    aprs_port_err: Option<String>,
    // Setup Step 4: live/momentary TX calibration & real-time Digital TX Gain streaming.
    cal_mode: CalibrateMode,
    cal_hold_active: bool,
    cal_started_at: Option<std::time::Instant>,
    last_live_tx_gain: Option<f32>,
    last_live_tx_gain_at: std::time::Instant,
    // Optional opt-in render-rate telemetry (`OHF_GUI_LOG_STATS=1`) for CI resource-budget checks.
    log_render_stats: bool,
    stats_window_start: std::time::Instant,
    stats_window_frames: u64,
}

/// fix11: does the Setup "Auto-expire pending TX" value differ from what the running daemon reports?
/// `running` is `None` when there is no status yet; then nothing is flagged.
fn expire_setting_differs(shown: Option<f32>, running: Option<Option<f32>>) -> bool {
    match running {
        None => false,
        Some(run) => match (shown, run) {
            (None, None) => false,
            (Some(a), Some(b)) => (a - b).abs() > 0.05,
            _ => true,
        },
    }
}

impl OhfGuiApp {
    pub fn new(ctrl: Arc<AppController>, capture_dir: Option<PathBuf>) -> Self {
        let is_capture = capture_dir.is_some();
        let (
            first_run,
            freq_mhz,
            acq_iv,
            acq_to,
            acq_stop,
            qsl_sel,
            qsl_dir,
            auto_check_updates,
            tx_expire_text,
            default_tg_text,
            auto_bands_text,
            ohfd_center_text,
            aprs_port_text,
            narrow_only_init,
            cq_text_init,
        ) = {
            let st = ctrl.state.lock().unwrap();
            (
                !st.config.first_run_complete,
                format!("{:.3}", st.config.manual_freq_hz / 1e6),
                st.config.auto_cq_interval_sec,
                st.config.auto_cq_timeout_min,
                st.config.auto_cq_stop_on_reply,
                st.config.qsl_selected_template.clone(),
                PathBuf::from(&st.config.qsl_templates_dir),
                st.config.auto_check_updates,
                ohf_app::config::format_tx_expire_input(st.config.effective_tx_expire_sec()),
                ohf_app::config::format_default_talkgroups(&st.config.default_talkgroups),
                ohf_app::config::format_auto_bands(&st.config.qsy_auto_bands),
                format!("{:.0}", st.config.ohfd_center_hz),
                st.config.aprs_port.to_string(),
                st.config.narrow_only,
                // Same expanded `rapid_qso_cq` text the TUI `/cq` and `/autocq` send by default.
                format_rapid_qso_cq(
                    &st.config.rapid_qso_cq,
                    &st.config.callsign,
                    &st.config.grid,
                ),
            )
        };
        let _ = ensure_qsl_templates_seeded(&qsl_dir);
        let qsl_templates = list_qsl_templates(&qsl_dir);
        let qsl_selected = if qsl_templates.iter().any(|t| t.filename == qsl_sel) {
            qsl_sel
        } else {
            qsl_templates
                .first()
                .map(|t| t.filename.clone())
                .unwrap_or_else(|| DEFAULT_TEMPLATE_FILENAME.to_owned())
        };
        let app = Self {
            ctrl,
            tab: if first_run && !is_capture {
                ActiveTab::Setup
            } else {
                ActiveTab::ChatFiles
            },
            capture_dir,
            capture_step: 0,
            capture_wait_frames: 4,
            capture_requested: false,
            capture_shot: Arc::new(Mutex::new(None)),
            connect_peer_input: if is_capture { "W7AW".into() } else { String::new() },
            was_connected: is_capture,
            connect_gear: if narrow_only_init { "N1".into() } else { "G2".into() },
            last_wide_connect_gear: "G2".into(),
            last_narrow_only: narrow_only_init,
            chat_input: String::new(),
            cq_input: cq_text_init.clone(),
            cq_input_auto: cq_text_init,
            rapid_cq_dirty: false,
            auto_cq_interval_sec: acq_iv,
            auto_cq_timeout_min: acq_to,
            auto_cq_stop_on_reply: acq_stop,
            file_path_input: String::new(),
            show_qsl_modal: false,
            qsl_templates,
            qsl_selected_template: qsl_selected,
            qsl_peer_override: String::new(),
            qsl_feedback_msg: None,
            qsl_import_result: Arc::new(Mutex::new(None)),
            qso_call: if is_capture { "K7POTA".into() } else { String::new() },
            qso_grid: if is_capture { "CN85".into() } else { String::new() },
            qso_rst_sent: if is_capture { "+14".into() } else { "+10".into() },
            qso_rst_rcvd: if is_capture { "+12".into() } else { "+10".into() },
            qso_comment: if is_capture { "POTA US-3182".into() } else { String::new() },
            qso_custom_msg: String::new(),
            selected_heard: if is_capture { Some("K7POTA".into()) } else { None },
            tg_join_input: String::new(),
            tg_active_target: "#PNWNET".into(),
            tg_msg_input: String::new(),
            bul_dst_input: "#PNWNET".into(),
            bul_title_input: "bulletin.txt".into(),
            bul_body_input: String::new(),
            bul_file_input: String::new(),
            bul_compress: true,
            freq_mhz_input: freq_mhz,
            show_logs_drawer: false,
            show_report_modal: false,
            show_update_modal: false,
            show_profile_modal: false,
            profile_edit_draft: None,
            profile_edit_id: String::new(),
            profile_edit_name: String::new(),
            profile_edit_new_band: "80m".into(),
            profile_edit_new_label: String::new(),
            profile_edit_new_mhz: String::new(),
            profile_edit_new_narrow: false,
            profile_edit_new_note: String::new(),
            profile_edit_feedback: None,
            profile_import_result: Arc::new(Mutex::new(None)),
            pending_profile_overwrite: None,
            txq_was_active: Default::default(),
            report_input: DiagnosticReportInput::default(),
            last_exported_bundle: None,
            report_feedback_msg: None,
            deck_height: 270.0,
            tx_expire_input: tx_expire_text,
            tx_expire_err: None,
            default_talkgroups_input: default_tg_text,
            default_talkgroups_err: None,
            qsy_peer_input: "+5".into(),
            qsy_peer_narrow: false,
            qsy_confirm_modal: None,
            pending_qsy_cfg_push: None,
            qsy_auto_bands_input: auto_bands_text,
            qsy_auto_bands_err: None,
            ohfd_center_input: ohfd_center_text,
            ohfd_center_err: None,
            pending_ohfd_cfg_push: None,
            deep_snr_tab: DeepSnrTabState::default(),
            aprs_port_input: aprs_port_text,
            aprs_port_err: None,
            cal_mode: CalibrateMode::BurstG4,
            cal_hold_active: false,
            cal_started_at: None,
            last_live_tx_gain: None,
            last_live_tx_gain_at: std::time::Instant::now(),
            log_render_stats: std::env::var_os("OHF_GUI_LOG_STATS").is_some(),
            stats_window_start: std::time::Instant::now(),
            stats_window_frames: 0,
        };
        if !is_capture {
            // Always populate local audio & serial device lists immediately on startup,
            // and auto-start/connect if setup already completed.
            app.ctrl.refresh_devices();
            if auto_check_updates {
                app.ctrl.check_for_updates(false);
            }
            if !first_run {
                let c = Arc::clone(&app.ctrl);
                std::thread::spawn(move || c.start_or_connect());
            }
        }
        app
    }

    fn show_top_hud(&mut self, ui: &mut egui::Ui) {
        let (
            conn_state,
            link_status,
            wf_flags,
            wf_has_rows,
            callsign_cfg,
            narrow_only_cfg,
            profile_name,
            auto_cq,
            update_state,
            coaching,
            active_bandplan,
        ) = {
            let st = self.ctrl.state.lock().unwrap();
            (
                st.conn_state.clone(),
                st.link_status.clone(),
                st.waterfall.state_flags,
                st.waterfall.total_rows > 0,
                st.config.callsign.clone(),
                st.config.narrow_only,
                st.profile_name.clone(),
                st.auto_cq.clone(),
                st.update_state.clone(),
                st.coaching.snapshot(std::time::Instant::now()),
                st.active_bandplan().profile.clone(),
            )
        };

        egui::Panel::top("top_hud").show(ui, |ui| {
            ui.add_space(2.0);
            // Row 1: Station identity, daemon state, CAT frequency & band presets
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;

                let call = link_status
                    .as_ref()
                    .map(|s| s.callsign.as_str())
                    .unwrap_or(callsign_cfg.as_str());
                ui.label(
                    RichText::new("open-hf-2800")
                        .strong()
                        .size(14.0)
                        .color(Color32::from_rgb(80, 220, 245)),
                );
                if let Some(p) = &profile_name {
                    pill(
                        ui,
                        p,
                        Color32::from_rgb(56, 38, 78),
                        Color32::from_rgb(225, 195, 255),
                    );
                }
                pill(ui, call, Color32::from_rgb(35, 50, 72), Color32::WHITE);

                let lifecycle_busy = self.ctrl.is_lifecycle_busy();
                match &conn_state {
                    ConnectionState::Connected {
                        api_port,
                        telemetry_port,
                        managed,
                        ..
                    } => {
                        let lbl = if *managed {
                            format!("LOCAL :{api_port}/:{telemetry_port}")
                        } else {
                            format!("REMOTE :{api_port}")
                        };
                        pill(
                            ui,
                            &lbl,
                            Color32::from_rgb(20, 72, 46),
                            Color32::from_rgb(130, 250, 175),
                        );
                        let stop_lbl = if lifecycle_busy { "Stopping..." } else { "Stop" };
                        if ui
                            .add_enabled(!lifecycle_busy, egui::Button::new(stop_lbl).small())
                            .on_disabled_hover_text("Daemon start/stop transition is already in progress.")
                            .clicked()
                        {
                            let c = Arc::clone(&self.ctrl);
                            std::thread::spawn(move || c.stop_or_disconnect());
                        }
                    }
                    ConnectionState::Connecting => {
                        pill(
                            ui,
                            "STARTING...",
                            Color32::from_rgb(82, 65, 20),
                            Color32::from_rgb(255, 225, 110),
                        );
                    }
                    ConnectionState::Disconnected => {
                        pill(
                            ui,
                            if lifecycle_busy { "BUSY..." } else { "OFFLINE" },
                            Color32::from_rgb(60, 40, 40),
                            Color32::from_rgb(230, 160, 160),
                        );
                        if ui
                            .add_enabled(!lifecycle_busy, egui::Button::new("Start / Connect").small())
                            .on_disabled_hover_text("Daemon start/stop transition is already in progress.")
                            .clicked()
                        {
                            let c = Arc::clone(&self.ctrl);
                            std::thread::spawn(move || c.start_or_connect());
                        }
                    }
                    ConnectionState::Error(msg) => {
                        pill(
                            ui,
                            "ERROR",
                            Color32::from_rgb(115, 28, 28),
                            Color32::from_rgb(255, 200, 200),
                        )
                        .on_hover_text(msg);
                        if ui
                            .add_enabled(!lifecycle_busy, egui::Button::new("Retry").small())
                            .on_disabled_hover_text("Daemon start/stop transition is already in progress.")
                            .clicked()
                        {
                            let c = Arc::clone(&self.ctrl);
                            std::thread::spawn(move || c.start_or_connect());
                        }
                    }
                }

                ui.separator();

                let top_cat = link_status.as_ref().map(CatStatus::from);
                let cat_live = top_cat.as_ref().and_then(|c| c.live) == Some(true);
                let calibrating_tx = link_status.as_ref().map(|s| s.calibrating_tx).unwrap_or(false);
                if let Some((text, color)) = cat_problem(top_cat.as_ref()) {
                    let is_down = top_cat.as_ref().and_then(|c| c.live) == Some(false);
                    let pill_bg = if is_down {
                        Color32::from_rgb(135, 28, 28)
                    } else {
                        Color32::from_rgb(118, 68, 16)
                    };
                    pill(ui, &text, pill_bg, color)
                        .on_hover_text(cat_problem_help(top_cat.as_ref()));
                } else if let Some(f) = link_status.as_ref().and_then(|s| s.dial_freq_hz) {
                    ui.label(
                        RichText::new(format!("{:.4} MHz", f / 1e6))
                            .monospace()
                            .strong()
                            .size(12.5)
                            .color(Color32::from_rgb(250, 215, 110)),
                    )
                    .on_hover_text(if cat_live {
                        "Live transceiver dial frequency via CAT"
                    } else {
                        "Manual dial frequency (no live CAT)"
                    });
                }

                ui.add_enabled_ui(!calibrating_tx, |ui| {
                    let qsy_hint = if cat_live {
                        "Enter frequency in MHz (14.145), kHz (14145), Hz, or band (20m) and press Enter or QSY to tune via CAT"
                    } else {
                        "Enter frequency in MHz (14.145), kHz (14145), Hz, or band (20m) and press Enter or QSY"
                    };
                    let resp = ui
                        .add(
                            egui::TextEdit::singleline(&mut self.freq_mhz_input)
                                .desired_width(68.0)
                                .hint_text("14.145"),
                        )
                        .on_hover_text(qsy_hint);
                    let enter_pressed =
                        resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let qsy_clicked = ui
                        .small_button("QSY")
                        .on_hover_text(if cat_live {
                            "Tune transceiver via CAT"
                        } else {
                            "Set dial frequency"
                        })
                        .clicked();
                    if enter_pressed || qsy_clicked {
                        if let Some((hz, preset_mode)) =
                            parse_qsy_input_for_profile(&self.freq_mhz_input, &active_bandplan)
                        {
                            self.freq_mhz_input = format!("{:.4}", hz / 1e6);
                            if let Some(m) = preset_mode {
                                self.ctrl.select_calling_preset(hz, m);
                            } else {
                                self.ctrl.set_freq_hz(hz);
                            }
                        } else {
                            self.ctrl.state.lock().unwrap().set_last_notice(
                                "Invalid QSY frequency — enter MHz (14.145), kHz (14145), Hz, or band (20m, 80m n).",
                            );
                        }
                    }

                    let cur_dial_hz = link_status.as_ref().and_then(|s| s.dial_freq_hz);
                    let cur_preset_label = cur_dial_hz.and_then(|f| {
                        active_bandplan
                            .all_calling_presets()
                            .into_iter()
                            .find(|(_, p)| (p.dial_hz as f64 - f).abs() < 500.0)
                            .map(|(_, p)| ohf_app::calling_preset_short_label(&p.label, p.mode))
                    });
                    let cur_band = cur_preset_label.unwrap_or_else(|| {
                        cur_dial_hz
                            .map(freq_to_band)
                            .filter(|b| !b.is_empty())
                            .unwrap_or("Band")
                            .to_owned()
                    });
                    let auto_switch_mode = self.ctrl.state.lock().unwrap().config.auto_narrow_on_preset;
                    egui::ComboBox::from_id_salt("qsy_band_pick")
                        .width(80.0)
                        .selected_text(cur_band)
                        .show_ui(ui, |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "Profile: {} ({})",
                                    active_bandplan.name, active_bandplan.id
                                ))
                                .size(10.5)
                                .color(Color32::from_rgb(155, 190, 220)),
                            );
                            ui.separator();
                            for (_band_def, preset) in active_bandplan.all_calling_presets() {
                                let target_hz = preset.dial_hz as f64;
                                let mhz = target_hz / 1e6;
                                let selected = cur_dial_hz
                                    .map(|f| (f - target_hz).abs() < 500.0)
                                    .unwrap_or(false);
                                let short_label =
                                    ohf_app::calling_preset_short_label(&preset.label, preset.mode);
                                let mode_badge = ohf_app::calling_preset_mode_badge(
                                    preset.mode,
                                    active_bandplan.rules.wide_max_bw_hz,
                                );
                                let badge_color = if preset.mode.is_narrow() {
                                    Color32::from_rgb(255, 205, 110)
                                } else {
                                    Color32::from_rgb(130, 205, 255)
                                };
                                let row_txt = if preset.note.is_empty() {
                                    format!("{short_label:<8}  {:>7.4} MHz  [{mode_badge:<11}]", mhz)
                                } else {
                                    format!(
                                        "{short_label:<8}  {:>7.4} MHz  [{mode_badge:<11}]  ({})",
                                        mhz, preset.note
                                    )
                                };
                                let mode_action = if !auto_switch_mode {
                                    ""
                                } else if preset.mode.is_narrow() {
                                    " · switches to 500 Hz Narrow+OHFD"
                                } else {
                                    " · switches to Wide"
                                };
                                let tip = if cat_live {
                                    format!(
                                        "QSY via CAT to {mhz:.4} MHz ({short_label} · {mode_badge}{mode_action})"
                                    )
                                } else {
                                    format!(
                                        "Set dial frequency to {mhz:.4} MHz ({short_label} · {mode_badge}{mode_action})"
                                    )
                                };
                                if ui
                                    .selectable_label(
                                        selected,
                                        RichText::new(row_txt)
                                            .monospace()
                                            .size(11.5)
                                            .color(badge_color),
                                    )
                                    .on_hover_text(tip)
                                    .clicked()
                                {
                                    self.freq_mhz_input = format!("{mhz:.4}");
                                    self.ctrl.select_calling_preset(target_hz, preset.mode);
                                }
                            }
                        })
                        .response
                        .on_hover_text(format!(
                            "Select a calling frequency preset for active profile: {} ({})",
                            active_bandplan.name, active_bandplan.id
                        ));
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.toggle_value(&mut self.show_logs_drawer, "Logs");
                    if ui
                        .small_button("Report")
                        .on_hover_text("Export diagnostics .zip or report a bug / enhancement")
                        .clicked()
                    {
                        self.show_report_modal = true;
                        self.report_feedback_msg = None;
                    }
                    match &update_state {
                        UpdateState::Available(rel) => {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(format!("Update v{}", rel.version))
                                            .monospace()
                                            .strong()
                                            .size(11.0)
                                            .color(Color32::from_rgb(220, 255, 235)),
                                    )
                                    .fill(Color32::from_rgb(22, 98, 62)),
                                )
                                .on_hover_text(format!(
                                    "New version v{} available (current: v{CURRENT_VERSION}) — click to view & update",
                                    rel.version
                                ))
                                .clicked()
                            {
                                self.show_update_modal = true;
                            }
                        }
                        UpdateState::Downloading { version, .. }
                        | UpdateState::LaunchingInstaller { version, .. } => {
                            if ui
                                .small_button(format!("Updating v{version}..."))
                                .clicked()
                            {
                                self.show_update_modal = true;
                            }
                        }
                        UpdateState::ManualInstallReady { version, .. }
                            if ui
                                .small_button(format!("v{version} Ready"))
                                .clicked() =>
                        {
                            self.show_update_modal = true;
                        }
                        _ => {}
                    }
                    if auto_cq.active {
                        let rem = auto_cq.remaining_timeout_sec();
                        let lbl = format!("STOP AUTO-CQ {:02}:{:02}", rem / 60, rem % 60);
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(lbl)
                                        .monospace()
                                        .strong()
                                        .size(11.0)
                                        .color(Color32::from_rgb(255, 225, 130)),
                                )
                                .fill(Color32::from_rgb(115, 62, 14)),
                            )
                            .on_hover_text("Auto-CQ is running — click to stop immediately")
                            .clicked()
                        {
                            self.ctrl.stop_auto_cq("Stopped from top bar");
                        }
                    }
                });
            });

            ui.add_space(2.0);

            // Row 2: Live RF state, active link gear/bps, § 97.119 ID timer & tx_check badge.
            // Wraps so the right-hand badges (ID, TX CLEAN) never clip on 1024–1280 px windows.
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;

                let is_tx = (wf_flags & state_flags::PTT) != 0;
                let is_busy = if wf_has_rows {
                    (wf_flags & state_flags::BUSY) != 0
                } else {
                    link_status
                        .as_ref()
                        .map(|s| s.channel_busy)
                        .unwrap_or(false)
                };
                if is_tx {
                    pill(ui, "TX", Color32::from_rgb(175, 32, 32), Color32::WHITE);
                } else if is_busy {
                    pill(
                        ui,
                        "BUSY",
                        Color32::from_rgb(135, 92, 18),
                        Color32::from_rgb(255, 235, 150),
                    );
                } else {
                    pill(
                        ui,
                        "RX",
                        Color32::from_rgb(22, 68, 56),
                        Color32::from_rgb(130, 240, 200),
                    );
                }

                if let Some(st) = &link_status {
                    let mut ign = st.ignore_busy;
                    if ui
                        .add_enabled(!st.unattended, egui::Checkbox::new(&mut ign, "Override BUSY"))
                        .changed()
                    {
                        self.ctrl.set_ignore_busy(ign);
                    }

                    if st.tx_waiting_busy {
                        let held = st.tx_waiting_sec.map(|t| format!(" for {t:.0}s")).unwrap_or_default();
                        let desc = st.tx_waiting_desc.as_deref().unwrap_or("queued transmission");
                        pill(
                            ui,
                            &format!("TX waiting: channel busy{held}"),
                            Color32::from_rgb(120, 60, 10),
                            Color32::from_rgb(255, 220, 140),
                        )
                        .on_hover_text(format!(
                            "Listen-before-talk is holding: {desc}. Tick Override BUSY to send anyway \
                             (listen first). Details and detector levels are in the Logs pane ([BUSY] lines)."
                        ));
                        if !st.ignore_busy
                            && !st.unattended
                            && ui
                                .small_button("Send anyway (Override BUSY)")
                                .on_hover_text("Turns the modem's BUSY override on; listen before you transmit.")
                                .clicked()
                        {
                            self.ctrl.set_ignore_busy(true);
                        }
                    }

                    if st.nav_remaining_sec > 0.05 {
                        let nav_tip = match st.nav_source.as_deref() {
                            Some(src) if !src.is_empty() => format!(
                                "Virtual Carrier Sense (NAV) active from overheard third-party exchange ({src}). \
                                 Shared-channel datagrams defer automatically to avoid hidden-node collisions."
                            ),
                            _ => "Virtual Carrier Sense (NAV) active from overheard third-party burst.".into(),
                        };
                        pill(
                            ui,
                            &format!("NAV {:.1}s", st.nav_remaining_sec),
                            Color32::from_rgb(130, 74, 16),
                            Color32::from_rgb(255, 224, 150),
                        )
                        .on_hover_text(nav_tip);
                    }
                    if !st.accept_inbound_connects {
                        pill(
                            ui,
                            "LISTEN OFF",
                            Color32::from_rgb(110, 40, 40),
                            Color32::from_rgb(255, 205, 205),
                        )
                        .on_hover_text(
                            "A Winlink/VARA TNC client sent LISTEN OFF: inbound calls are refused and \
                             auto-beacons, roundtable/PING acknowledgements and relays are paused. \
                             Clears when that client sends LISTEN ON or disconnects.",
                        );
                    }
                    if st.csma_backoff_sec > 0.05 {
                        pill(
                            ui,
                            &format!("CSMA {:.1}s", st.csma_backoff_sec),
                            Color32::from_rgb(30, 76, 118),
                            Color32::from_rgb(185, 230, 255),
                        )
                        .on_hover_text("Slotted CSMA/CA random contention backoff before shared-channel TX.");
                    }
                    if !st.qsy_state.is_empty() && st.qsy_state != "idle" {
                        let tgt = st
                            .qsy_target_hz
                            .map(|f| format!("{:.4} MHz", f / 1e6))
                            .unwrap_or_default();
                        let rem = if st.qsy_remaining_sec > 0.05 {
                            format!(" ({:.0}s)", st.qsy_remaining_sec)
                        } else {
                            String::new()
                        };
                        let lbl = format!("QSY {} {tgt}{rem}", st.qsy_state.to_ascii_uppercase());
                        pill(
                            ui,
                            &lbl,
                            Color32::from_rgb(120, 62, 145),
                            Color32::from_rgb(245, 225, 255),
                        )
                        .on_hover_text(
                            "Active coordinated CAT QSY handshake. If bidirectional contact is not verified before fallback expires, both radios roll back atomically.",
                        );
                        if ui.small_button("Cancel QSY").clicked() {
                            self.ctrl.cancel_qsy();
                        }
                    }

                    let mut hold = st.tx_hold;
                    let hold_btn = egui::Button::new(
                        RichText::new(if hold { "⏸ TX HOLD: ON" } else { "TX Hold" })
                            .strong()
                            .color(if hold { Color32::BLACK } else { Color32::from_rgb(220, 225, 235) }),
                    )
                    .fill(if hold { Color32::from_rgb(255, 170, 40) } else { Color32::from_rgb(45, 52, 66) });
                    if ui
                        .add(hold_btn)
                        .on_hover_text(
                            "Pause the TX queue: while on, nothing keys and queued items stay pending. \
                             Turning it on during a burst aborts the burst and drops PTT. Any auto-expire timer keeps running.",
                        )
                        .clicked()
                    {
                        hold = !hold;
                        self.ctrl.set_tx_hold(hold);
                    }
                    if !st.tx_pending.is_empty() {
                        pill(
                            ui,
                            &format!("Pending TX: {}", st.tx_pending.len()),
                            Color32::from_rgb(90, 70, 20),
                            Color32::from_rgb(255, 225, 140),
                        )
                        .on_hover_text("Queued or waiting transmissions. See Pending TX in Chat & Files or Rapid QSO.");
                    }
                    let can_abort = st.state != "IDLE"
                        || st.in_flight_seq.is_some()
                        || st.tx_queue_bytes > 0
                        || !st.tx_pending.is_empty()
                        || st.calibrating_tx;
                    if can_abort {
                        let abort_btn = egui::Button::new(
                            RichText::new("Abort")
                                .strong()
                                .color(Color32::from_rgb(255, 220, 220)),
                        )
                        .fill(Color32::from_rgb(145, 36, 36));
                        if ui
                            .add(abort_btn)
                            .on_hover_text(
                                "Immediately abort active TX, connect/retry loops, and pending queues, returning to IDLE.",
                            )
                            .clicked()
                        {
                            self.ctrl.abort_link();
                        }
                    }

                    let peer_s = st.peer.as_deref().unwrap_or("IDLE");
                    let (link_lbl, link_bg, link_fg) = match st.state.as_str() {
                        "CONNECTED" => (
                            format!("CONNECTED · {} · TX {} ({} bps)", peer_s, st.tx_gear, st.tx_bps),
                            Color32::from_rgb(20, 118, 60),
                            Color32::from_rgb(225, 255, 232),
                        ),
                        "CONNECTING" => (
                            format!("CONNECTING · {} · TX {}", peer_s, st.tx_gear),
                            Color32::from_rgb(138, 86, 18),
                            Color32::from_rgb(255, 238, 175),
                        ),
                        "DISCONNECTING" => (
                            match st.peer.as_deref() {
                                Some(p) => format!("DISCONNECTING · {p}"),
                                None => "DISCONNECTING · EOT ID".to_owned(),
                            },
                            Color32::from_rgb(100, 62, 24),
                            Color32::from_rgb(255, 224, 180),
                        ),
                        _ => (
                            format!("IDLE · TX {} ({} bps)", st.tx_gear, st.tx_bps),
                            Color32::from_rgb(30, 42, 60),
                            Color32::from_rgb(190, 225, 250),
                        ),
                    };
                    pill(ui, &link_lbl, link_bg, link_fg).on_hover_text(
                        "TX gear is per-direction: each station chooses its own outbound gear from the peer's SNR/EVM reports.",
                    );

                    if ui
                        .small_button(format!("ID {:.0}s", st.id_due_in_sec))
                        .on_hover_text("Transmit FCC § 97.119 station identification now")
                        .clicked()
                    {
                        self.ctrl.id_now();
                    }

                    let (bg, fg, lbl) = match st.tx_check.state.as_str() {
                        "confirmed" => (
                            Color32::from_rgb(22, 85, 48),
                            Color32::from_rgb(140, 255, 180),
                            format!(
                                "TX CLEAN ({:.1} dB)",
                                st.tx_check.best_evm_db.unwrap_or(-26.0)
                            ),
                        ),
                        "not_confirmed" => {
                            let poor = st.tx_check.best_evm_db.unwrap_or(-30.0) > -20.0
                                && st.tx_check.reports >= 10;
                            if poor {
                                (
                                    Color32::from_rgb(135, 32, 32),
                                    Color32::from_rgb(255, 210, 210),
                                    format!(
                                        "CHECK ALC ({:.1} dB)",
                                        st.tx_check.best_evm_db.unwrap_or(0.0)
                                    ),
                                )
                            } else {
                                (
                                    Color32::from_rgb(95, 76, 20),
                                    Color32::from_rgb(255, 232, 130),
                                    format!(
                                        "TX UNCONF ({:.1} dB)",
                                        st.tx_check.best_evm_db.unwrap_or(0.0)
                                    ),
                                )
                            }
                        }
                        _ => (
                            Color32::from_rgb(44, 50, 60),
                            Color32::from_rgb(170, 180, 195),
                            "TX CHECK: --".into(),
                        ),
                    };
                    let tip = st
                        .tx_check
                        .hint
                        .clone()
                        .unwrap_or_else(|| "Peer-reported EVM <= -26 dB confirms clean <2.8 kHz TX".into());
                    pill(ui, &lbl, bg, fg).on_hover_text(tip);

                    let showing_check_alc = st.tx_check.state == "not_confirmed"
                        && st.tx_check.best_evm_db.unwrap_or(-30.0) > -20.0
                        && st.tx_check.reports >= 10;
                    if !showing_check_alc {
                        if let Some(alert) = &coaching.tx_drive_alert {
                            pill(
                                ui,
                                alert.pill_label(),
                                Color32::from_rgb(148, 52, 22),
                                Color32::from_rgb(255, 226, 195),
                            )
                            .on_hover_text(alert.tooltip());
                        }
                    }
                    if let Some(alert) = &coaching.narrow_filter_alert {
                        pill(
                            ui,
                            alert.pill_label(),
                            Color32::from_rgb(122, 82, 16),
                            Color32::from_rgb(255, 234, 165),
                        )
                        .on_hover_text(alert.tooltip());
                    }

                    if let Some(adv) = &st.bandplan_advisory {
                        let (adv_lbl, adv_bg, adv_fg) = match adv.kind {
                            AdvisoryKind::SuggestNarrow => (
                                format!("BANDPLAN: ≤{} Hz", adv.max_bw_hz.max(500)),
                                Color32::from_rgb(132, 84, 16),
                                Color32::from_rgb(255, 236, 170),
                            ),
                            AdvisoryKind::Keepout => (
                                "KEEP-OUT".to_owned(),
                                Color32::from_rgb(148, 42, 24),
                                Color32::from_rgb(255, 225, 210),
                            ),
                            AdvisoryKind::ModeOrChannel => (
                                "BANDPLAN".to_owned(),
                                Color32::from_rgb(138, 72, 20),
                                Color32::from_rgb(255, 230, 180),
                            ),
                        };
                        pill(ui, &adv_lbl, adv_bg, adv_fg).on_hover_text(&adv.message);
                        if adv.kind == AdvisoryKind::SuggestNarrow
                            && !st.narrow_only
                            && ui
                                .small_button("Switch to 500 Hz Narrow")
                                .on_hover_text("Switch this session to 500 Hz Narrow Only (G0/N1–N3) without restarting the modem")
                                .clicked()
                        {
                            self.ctrl.set_narrow_only_live(true);
                        }
                    }

                    if st.rx_audio_drops > 0 {
                        let drop_lbl = format!("RX DROPS: {}", st.rx_audio_drops);
                        let drop_tip = format!(
                            "Dropped {} RX audio block(s) because CPU or audio capture fell behind real time \
                             (queue depth: {} blk, shed blocks: {} recent / {} session). Decoding will fail while drops occur. \
                             Uncheck '4-Slot 500 Hz RX' in Setup, lower Waterfall FPS to 30, disable Windows Battery Saver, or close heavy apps.",
                            st.rx_audio_drops, st.rx_queue_depth, st.rx_scans_shed_recent, st.rx_scans_shed
                        );
                        pill(
                            ui,
                            &drop_lbl,
                            Color32::from_rgb(155, 28, 28),
                            Color32::from_rgb(255, 220, 220),
                        )
                        .on_hover_text(drop_tip);
                    } else if st.rx_queue_depth >= 8 || st.rx_scans_shed_recent > 0 {
                        let lag_lbl = if st.rx_queue_depth >= 8 {
                            format!("RX CPU LAG ({} blk)", st.rx_queue_depth)
                        } else {
                            format!("RX CPU LOAD ({} blk)", st.rx_scans_shed_recent)
                        };
                        let lag_tip = format!(
                            "RX audio scanning is near this CPU's real-time limit (queue depth: {} blk, \
                             shed blocks: {} in last 30s / {} session). Backpressure prevented audio drops, and this warning \
                             clears automatically after 30 s of healthy RX. For more headroom on modest PCs, uncheck \
                             '4-Slot 500 Hz RX' in Setup, lower Waterfall FPS to 30, or switch Windows off Battery Saver.",
                            st.rx_queue_depth, st.rx_scans_shed_recent, st.rx_scans_shed
                        );
                        pill(
                            ui,
                            &lag_lbl,
                            Color32::from_rgb(130, 82, 16),
                            Color32::from_rgb(255, 234, 160),
                        )
                        .on_hover_text(lag_tip);
                    }
                } else if narrow_only_cfg {
                    pill(
                        ui,
                        "500 Hz NARROW",
                        Color32::from_rgb(45, 58, 82),
                        Color32::from_rgb(175, 215, 255),
                    );
                }
            });

            // Always-visible global session banner across every tab when CONNECTED or CONNECTING (#36)
            if let Some(st) = &link_status {
                if let Some((badge, detail, is_connected)) = session_banner_spec(
                    &st.state,
                    st.peer.as_deref(),
                    &st.tx_gear,
                    st.tx_bps,
                    st.rx_snr_db,
                ) {
                    let (banner_bg, border_col, badge_bg, text_col) = if is_connected {
                        (
                            Color32::from_rgb(18, 74, 42),
                            Color32::from_rgb(56, 196, 108),
                            Color32::from_rgb(30, 148, 76),
                            Color32::from_rgb(220, 255, 230),
                        )
                    } else {
                        (
                            Color32::from_rgb(66, 44, 14),
                            Color32::from_rgb(220, 155, 45),
                            Color32::from_rgb(165, 102, 20),
                            Color32::from_rgb(255, 236, 175),
                        )
                    };
                    ui.add_space(2.0);
                    egui::Frame::group(ui.style())
                        .fill(banner_bg)
                        .stroke(egui::Stroke::new(1.0_f32, border_col))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                pill(ui, badge, badge_bg, Color32::WHITE);
                                ui.label(
                                    RichText::new(detail)
                                        .monospace()
                                        .strong()
                                        .size(12.0)
                                        .color(text_col),
                                );
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    let abort_btn = egui::Button::new(
                                        RichText::new("Abort")
                                            .small()
                                            .strong()
                                            .color(Color32::from_rgb(255, 225, 225)),
                                    )
                                    .fill(Color32::from_rgb(145, 36, 36));
                                    if ui
                                        .add(abort_btn)
                                        .on_hover_text("Immediately abort session/TX and return to IDLE")
                                        .clicked()
                                    {
                                        self.ctrl.abort_link();
                                    }
                                    if is_connected && ui.small_button("Disconnect").clicked() {
                                        self.ctrl.disconnect_peer();
                                    }
                                    if self.tab != ActiveTab::ChatFiles
                                        && ui
                                            .small_button("Open Chat")
                                            .on_hover_text("Switch to Chat & Files for this active session")
                                            .clicked()
                                    {
                                        self.tab = ActiveTab::ChatFiles;
                                    }
                                });
                            });
                        });
                }
            }
            ui.add_space(2.0);
        });
    }

    fn show_chat_files_tab(&mut self, ui: &mut egui::Ui) {
        let (heard_calls, link_state, chat_msgs, transfers, active_slot, auto_cq, daemon_connected, link_status_for_chat, narrow_only_now) = {
            let st = self.ctrl.state.lock().unwrap();
            let narrow_only_now = st.effective_narrow_only();
            (
                st.heard.keys().cloned().collect::<Vec<_>>(),
                st.link_status.as_ref().map(|s| (s.state.clone(), s.peer.clone())),
                st.chat.clone(),
                st.transfers.clone(),
                st.active_slot_hz,
                st.auto_cq.clone(),
                matches!(st.conn_state, ConnectionState::Connected { .. }),
                st.link_status.clone(),
                narrow_only_now,
            )
        };
        sync_connect_gear_for_mode(
            &mut self.connect_gear,
            &mut self.last_wide_connect_gear,
            &mut self.last_narrow_only,
            narrow_only_now,
        );

        let state_str = link_state
            .as_ref()
            .map(|(s, _)| s.as_str())
            .unwrap_or("IDLE");
        let is_conn = matches!(state_str, "CONNECTED" | "CONNECTING");
        let is_connected = state_str == "CONNECTED";
        let has_active_tx = link_status_for_chat
            .as_ref()
            .map(|ls| {
                ls.state != "IDLE"
                    || ls.in_flight_seq.is_some()
                    || ls.tx_queue_bytes > 0
                    || !ls.tx_pending.is_empty()
                    || ls.calibrating_tx
            })
            .unwrap_or(false);
        // Auto-populate Peer field on connect, and clear it cleanly when a session drops back to IDLE
        if is_conn {
            if let Some((_, Some(active_peer))) = &link_state {
                if self.connect_peer_input != *active_peer {
                    self.connect_peer_input = active_peer.clone();
                }
            }
        } else if self.was_connected {
            self.connect_peer_input.clear();
        }
        self.was_connected = is_conn;

        // Connection & CQ bar
        ui.horizontal_wrapped(|ui| {
            if is_conn {
                let st_lbl = link_state
                    .as_ref()
                    .map(|(s, _)| s.as_str())
                    .unwrap_or("CONNECTED");
                pill(
                    ui,
                    st_lbl,
                    Color32::from_rgb(20, 82, 48),
                    Color32::from_rgb(135, 250, 180),
                );
            } else {
                pill(
                    ui,
                    "IDLE",
                    Color32::from_rgb(46, 52, 62),
                    Color32::from_rgb(175, 185, 200),
                );
            }
            ui.label("Peer:");
            ui.add_enabled(
                !is_conn,
                egui::TextEdit::singleline(&mut self.connect_peer_input)
                    .desired_width(110.0)
                    .hint_text("K7POTA-1"),
            );
            if !is_conn && !heard_calls.is_empty() {
                egui::ComboBox::from_id_salt("heard_pick")
                    .width(92.0)
                    .selected_text("Heard...")
                    .show_ui(ui, |ui| {
                        for cs in &heard_calls {
                            if ui.selectable_label(false, cs).clicked() {
                                self.connect_peer_input = cs.clone();
                            }
                        }
                    });
            }
            egui::ComboBox::from_id_salt("init_gear")
                .width(54.0)
                .selected_text(&self.connect_gear)
                .show_ui(ui, |ui| {
                    let gears: &[&str] = if narrow_only_now {
                        &["G0", "N1", "N2", "N3"]
                    } else {
                        &["G0", "G1", "G2", "G3", "G4", "G5", "G6", "G7", "N1", "N2", "N3"]
                    };
                    for g in gears {
                        ui.selectable_value(&mut self.connect_gear, (*g).into(), *g);
                    }
                });
            if !is_conn {
                if ui.button("Connect").clicked() && !self.connect_peer_input.trim().is_empty() {
                    let tx_carrier = effective_tx_carrier_hz(&self.connect_gear, active_slot);
                    self.ctrl.connect_peer(
                        self.connect_peer_input.clone(),
                        Some(self.connect_gear.clone()),
                        Some(tx_carrier),
                    );
                }
            } else if is_connected && ui.button("Disconnect").clicked() {
                self.ctrl.disconnect_peer();
            }
            if has_active_tx {
                let abort_btn = egui::Button::new(
                    RichText::new("Abort")
                        .strong()
                        .color(Color32::from_rgb(255, 220, 220)),
                )
                .fill(Color32::from_rgb(145, 36, 36));
                if ui
                    .add(abort_btn)
                    .on_hover_text(
                        "Immediately cancel TX, connect/ARQ retries, or disconnect wait and return to IDLE.",
                    )
                    .clicked()
                {
                    self.ctrl.abort_link();
                }
            }

            ui.separator();
            ui.add(
                egui::TextEdit::singleline(&mut self.cq_input)
                    .desired_width(195.0)
                    .hint_text("CQ message..."),
            );
            if ui.button("Send CQ").clicked() {
                let tx_carrier = effective_tx_carrier_hz(&self.connect_gear, active_slot);
                self.ctrl.send_dgram(
                    "CQ",
                    &self.cq_input,
                    StreamId::RawCq as u8,
                    Some(self.connect_gear.clone()),
                    Some(tx_carrier),
                );
            }

            if auto_cq.active {
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Stop Auto-CQ")
                                .strong()
                                .color(Color32::from_rgb(255, 230, 145)),
                        )
                        .fill(Color32::from_rgb(130, 52, 18)),
                    )
                    .clicked()
                {
                    self.ctrl.stop_auto_cq("Stopped by operator");
                }
            } else if ui
                .add_enabled(
                    daemon_connected && !is_conn,
                    egui::Button::new("Auto-CQ"),
                )
                .on_hover_text(format!(
                    "Periodically transmit CQ every {}s with automatic timeout after {} min",
                    self.auto_cq_interval_sec, self.auto_cq_timeout_min
                ))
                .on_disabled_hover_text(if !daemon_connected {
                    "Start the modem in Setup first"
                } else {
                    "Disconnect from active peer before starting Auto-CQ"
                })
                .clicked()
            {
                let tx_carrier = effective_tx_carrier_hz(&self.connect_gear, active_slot);
                self.ctrl.start_auto_cq(
                    self.cq_input.clone(),
                    StreamId::RawCq as u8,
                    self.connect_gear.clone(),
                    tx_carrier,
                    self.auto_cq_interval_sec,
                    self.auto_cq_timeout_min,
                    self.auto_cq_stop_on_reply,
                );
            }

            let timer_lbl = format!("{}s / {}m", self.auto_cq_interval_sec, self.auto_cq_timeout_min);
            ui.menu_button(timer_lbl, |ui| {
                ui.label(RichText::new("Auto-CQ Timer Settings").strong());
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("Repeat every:");
                    ui.add(
                        egui::DragValue::new(&mut self.auto_cq_interval_sec)
                            .range(15..=600)
                            .suffix(" s"),
                    );
                });
                ui.horizontal(|ui| {
                    for s in [30u32, 45, 60, 90, 120] {
                        if ui.selectable_label(self.auto_cq_interval_sec == s, format!("{s}s")).clicked() {
                            self.auto_cq_interval_sec = s;
                        }
                    }
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Auto-stop timeout:");
                    ui.add(
                        egui::DragValue::new(&mut self.auto_cq_timeout_min)
                            .range(1..=240)
                            .suffix(" min"),
                    );
                });
                ui.horizontal(|ui| {
                    for m in [10u32, 15, 30, 60, 120] {
                        if ui.selectable_label(self.auto_cq_timeout_min == m, format!("{m}m")).clicked() {
                            self.auto_cq_timeout_min = m;
                        }
                    }
                });
                ui.add_space(4.0);
                ui.checkbox(
                    &mut self.auto_cq_stop_on_reply,
                    "Auto-stop on incoming reply or connect",
                );
            });
        });

        // Coordinated CAT QSY strip (shown when CONNECTED with live CAT)
        if is_connected {
            if let Some(ref ls) = link_status_for_chat {
                if ls.cat_live == Some(true) {
                    if let Some(dial_hz) = ls.dial_freq_hz {
                        let qsy_busy = !ls.qsy_state.is_empty() && ls.qsy_state != "idle";
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("Coord QSY:")
                                    .small()
                                    .strong()
                                    .color(Color32::from_rgb(185, 215, 255)),
                            );
                            if ui
                                .add_enabled(!qsy_busy, egui::Button::new("-5 kHz").small())
                                .on_hover_text("Propose same-band coordinated QSY -5 kHz off calling channel")
                                .clicked()
                            {
                                self.ctrl.propose_qsy(
                                    dial_hz - 5_000.0,
                                    None,
                                    None,
                                    Some("off-calling".into()),
                                    false,
                                );
                            }
                            if ui
                                .add_enabled(!qsy_busy, egui::Button::new("+5 kHz").small())
                                .on_hover_text("Propose same-band coordinated QSY +5 kHz off calling channel")
                                .clicked()
                            {
                                self.ctrl.propose_qsy(
                                    dial_hz + 5_000.0,
                                    None,
                                    None,
                                    Some("off-calling".into()),
                                    false,
                                );
                            }
                            ui.add(
                                egui::TextEdit::singleline(&mut self.qsy_peer_input)
                                    .hint_text("-3 / 14.142 / 40m")
                                    .desired_width(110.0),
                            );
                            ui.checkbox(&mut self.qsy_peer_narrow, "500 Hz")
                                .on_hover_text("Request 500 Hz Narrow mode on the target frequency.");
                            if ui
                                .add_enabled(!qsy_busy, egui::Button::new("QSY Peer").small())
                                .on_hover_text(
                                    "Propose fail-safe coordinated CAT QSY (rolls back automatically if the new slot is noisy or dead).",
                                )
                                .clicked()
                            {
                                let raw = self.qsy_peer_input.trim();
                                let resolved: Option<(f64, bool)> = if raw.starts_with('+') || raw.starts_with('-') {
                                    raw.trim_end_matches(|c: char| c.is_ascii_alphabetic())
                                        .trim()
                                        .parse::<f64>()
                                        .ok()
                                        .map(|khz| (dial_hz + khz * 1_000.0, false))
                                } else {
                                    let prof = self.ctrl.state.lock().unwrap().active_bandplan().profile.clone();
                                    ohf_app::parse_qsy_input_for_profile(raw, &prof)
                                        .map(|(f, mode)| (f, mode == Some(ohf_proto::CallingMode::Narrow)))
                                };
                                if let Some((target_hz, preset_narrow)) = resolved {
                                    let req_narrow = preset_narrow || self.qsy_peer_narrow;
                                    let old_b = ohf_app::freq_to_band(dial_hz);
                                    let new_b = ohf_app::freq_to_band(target_hz);
                                    let is_xb = old_b != new_b || old_b.is_empty();
                                    let whitelisted = ls
                                        .qsy_auto_bands
                                        .iter()
                                        .any(|b| b.eq_ignore_ascii_case(new_b));
                                    if is_xb && !whitelisted {
                                        self.qsy_confirm_modal = Some(ohf_app::PendingQsyConfirm {
                                            freq_hz: target_hz,
                                            fallback_sec: None,
                                            narrow: Some(req_narrow),
                                            reason: None,
                                            message: format!(
                                                "Cross-band QSY ({old_b} -> {new_b}, {:.4} MHz): confirm your antenna/ATU is ready for {new_b} (or add '{new_b}' to Setup auto_bands).",
                                                target_hz / 1e6
                                            ),
                                        });
                                    } else {
                                        self.ctrl.propose_qsy(
                                            target_hz,
                                            None,
                                            Some(req_narrow),
                                            None,
                                            false,
                                        );
                                    }
                                } else {
                                    self.ctrl.state.lock().unwrap().set_last_notice(format!(
                                        "Could not parse QSY target {raw:?} (use e.g. +5, 14.120, or 40m)."
                                    ));
                                }
                            }
                        });
                    }
                }
            }
        }

        // Live Auto-CQ status strip
        if auto_cq.active {
            let next_s = auto_cq.remaining_next_tx_sec();
            let rem_s = auto_cq.remaining_timeout_sec();
            egui::Frame::group(ui.style())
                .fill(Color32::from_rgb(56, 36, 12))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        pill(
                            ui,
                            "AUTO-CQ",
                            Color32::from_rgb(165, 92, 16),
                            Color32::WHITE,
                        );
                        ui.label(
                            RichText::new(format!(
                                "Sent: {}  |  Gear: {}  |  Next CQ: {}  |  Auto-stop in: {:02}:{:02}",
                                auto_cq.sent_count,
                                auto_cq.gear,
                                if auto_cq.deferred_busy {
                                    "waiting for clear channel...".to_owned()
                                } else {
                                    format!("{next_s}s")
                                },
                                rem_s / 60,
                                rem_s % 60
                            ))
                            .monospace()
                            .size(11.5)
                            .color(Color32::from_rgb(255, 224, 145)),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Stop").clicked() {
                                self.ctrl.stop_auto_cq("Stopped by operator");
                            }
                        });
                    });
                });
        }

        ui.separator();

        // Split: Left = Chat (65%), Right = Resumable Files & Auto-Inbox (35%)
        let avail = ui.available_width();
        let gap = ui.spacing().item_spacing.x;
        let file_w = (avail * 0.34)
            .clamp(240.0, 380.0)
            .min((avail - gap - 260.0).max(200.0));
        let chat_w = (avail - file_w - gap).max(240.0);
        // TX queue panel goes in first, docked at the bottom, so the columns get only the space left over.
        self.show_tx_queues_bottom(ui, "chat");

        // Lay out the two columns inside a frameless CentralPanel over the exact rect remaining above
        // `txq_bottom` so neither column (nor the Send box) can ever overlap Pending TX / Sent (#46).
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                let body_h = ui.available_height().max(0.0);

                ui.horizontal_top(|ui| {
                    // CHAT COLUMN: dock the Send bar at the bottom of the column first, then give
                    // the framed chat ScrollArea whatever height remains above it.
                    ui.allocate_ui_with_layout(
                        egui::vec2(chat_w, body_h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            egui::Panel::bottom("chat_send_bar")
                                .resizable(false)
                                .show_separator_line(false)
                                .frame(egui::Frame::new().inner_margin(egui::Margin {
                                    top: 4,
                                    ..Default::default()
                                }))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        let can_stream_chat = daemon_connected && is_conn;
                                        let send_reserve = 58.0 + ui.spacing().item_spacing.x;
                                        let resp = ui.add_enabled(
                                            can_stream_chat,
                                            egui::TextEdit::singleline(&mut self.chat_input)
                                                .id(egui::Id::unique("chat_send_input"))
                                                .desired_width((ui.available_width() - send_reserve).max(120.0))
                                                .hint_text(if can_stream_chat {
                                                    "Type UTF-8 / emoji message (URGENT Stream #1)..."
                                                } else {
                                                    "Connect to a peer above for Stream #1 chat (or use Send CQ / Rapid QSO)..."
                                                }),
                                        );
                                        let send_now = ui
                                            .add_enabled(can_stream_chat, egui::Button::new("Send"))
                                            .on_disabled_hover_text(
                                                "Connect to a peer first for reliable Stream #1 chat (or use Send CQ / Rapid QSO for datagrams)",
                                            )
                                            .clicked()
                                            || (can_stream_chat
                                                && resp.lost_focus()
                                                && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                                        if send_now && !self.chat_input.trim().is_empty() {
                                            let msg = std::mem::take(&mut self.chat_input);
                                            self.ctrl.send_chat(&msg);
                                            resp.request_focus();
                                        }
                                    });
                                });

                            let chat_frame = egui::Frame::group(ui.style())
                                .fill(Color32::from_rgb(13, 17, 24));
                            let frame_v = chat_frame.inner_margin.sum().y
                                + chat_frame.outer_margin.sum().y
                                + 2.0 * chat_frame.stroke.width;
                            let scroll_h = (ui.available_height() - frame_v).max(16.0);
                            chat_frame.show(ui, |ui| {
                                egui::ScrollArea::vertical()
                                    .id_salt("chat_scroll")
                                    .stick_to_bottom(true)
                                    .auto_shrink([false, false])
                                    .max_height(scroll_h)
                                    .show(ui, |ui| {
                                        ui.set_min_width((chat_w - 16.0).max(80.0));
                                        for m in &chat_msgs {
                                            ui.horizontal_wrapped(|ui| {
                                                ui.label(
                                                    RichText::new(m.utc.format("%H:%M:%S").to_string())
                                                        .monospace()
                                                        .size(10.5)
                                                        .color(Color32::from_rgb(105, 120, 140)),
                                                );
                                                if let Some(freq_lbl) = format_rf_freq_mhz(m.rf_freq_hz) {
                                                    ui.label(
                                                        RichText::new(freq_lbl)
                                                            .monospace()
                                                            .size(10.5)
                                                            .color(Color32::from_rgb(130, 165, 200)),
                                                    );
                                                }
                                                let from_col = if m.is_system {
                                                    Color32::from_rgb(240, 190, 85)
                                                } else if m.is_local {
                                                    Color32::from_rgb(95, 225, 175)
                                                } else {
                                                    Color32::from_rgb(95, 200, 250)
                                                };
                                                ui.label(
                                                    RichText::new(format!("<{}>", m.from))
                                                        .monospace()
                                                        .strong()
                                                        .color(from_col),
                                                );
                                                ui.label(&m.text);
                                                if !m.is_local && !m.is_system && daemon_connected && !is_conn {
                                                    if let Some(peer_cs) = m.reply_callsign.as_deref() {
                                                        let conn_btn = egui::Button::new(
                                                            RichText::new(format!("Connect {peer_cs}"))
                                                                .small()
                                                                .strong()
                                                                .color(Color32::from_rgb(165, 255, 195)),
                                                        )
                                                        .fill(Color32::from_rgb(22, 86, 52));
                                                        if ui
                                                            .add(conn_btn)
                                                            .on_hover_text(format!(
                                                                "One-click connect to {peer_cs} using {}",
                                                                self.connect_gear
                                                            ))
                                                            .clicked()
                                                        {
                                                            self.connect_peer_input = peer_cs.to_owned();
                                                            let rx_slot = m.reply_carrier_hz.unwrap_or(active_slot);
                                                            let tx_carrier =
                                                                effective_tx_carrier_hz(&self.connect_gear, rx_slot);
                                                            self.ctrl.connect_peer(
                                                                peer_cs.to_owned(),
                                                                Some(self.connect_gear.clone()),
                                                                Some(tx_carrier),
                                                            );
                                                        }
                                                    }
                                                }
                                                if m.is_local {
                                                    if let Some((state, reason, left, hover)) =
                                                        m.tx_badge(link_status_for_chat.as_ref())
                                                    {
                                                        let (txt, col) = tx_state_style(&state, &reason);
                                                        let cd = left.map(|s| format!(" ({s:.0}s)")).unwrap_or_default();
                                                        ui.label(
                                                            RichText::new(format!("[{txt}{cd}]"))
                                                                .small()
                                                                .strong()
                                                                .color(col),
                                                        )
                                                        .on_hover_text(hover);
                                                    }
                                                }
                                            });
                                        }
                                    });
                            });
                        },
                    );

                    // FILES & INBOX COLUMN
                    ui.allocate_ui_with_layout(
                        egui::vec2(file_w, body_h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                let rx_dir = self.ctrl.state.lock().unwrap().config.rx_dir.clone();
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Resumable Files & Inbox").strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .small_button("Open Inbox")
                            .on_hover_text(&rx_dir)
                            .clicked()
                        {
                            let _ = std::fs::create_dir_all(&rx_dir);
                            open_in_file_manager(&rx_dir);
                        }
                    });
                });
                ui.add_space(3.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(
                            is_conn,
                            egui::Button::new(RichText::new("📁 Choose & Send File...").strong()),
                        )
                        .on_disabled_hover_text("Connect to a peer first to send a file")
                        .clicked()
                    {
                        let ctrl_c = Arc::clone(&self.ctrl);
                        std::thread::spawn(move || {
                            if let Some(path) = rfd::FileDialog::new()
                                .set_title("Choose File to Send over HF")
                                .pick_file()
                            {
                                ctrl_c.send_file(&path);
                            }
                        });
                    }
                    if ui
                        .button(RichText::new("Send QSL...").strong())
                        .on_hover_text("Preview, customize, or transmit a template-based ASCII QSL card filled live from the modem")
                        .clicked()
                    {
                        self.refresh_qsl_templates();
                        self.qsl_feedback_msg = None;
                        self.show_qsl_modal = true;
                    }
                });
                ui.add_space(3.0);
                ui.horizontal(|ui| {
                    let send_reserve = 58.0 + ui.spacing().item_spacing.x;
                    ui.add(
                        egui::TextEdit::singleline(&mut self.file_path_input)
                            .desired_width((ui.available_width() - send_reserve).max(90.0))
                            .hint_text("Or paste file path..."),
                    );
                    if ui
                        .add_enabled(is_conn, egui::Button::new("Send"))
                        .clicked()
                        && !self.file_path_input.trim().is_empty()
                    {
                        let raw_p = self.file_path_input.trim().trim_start_matches("file://");
                        let p = PathBuf::from(raw_p);
                        self.ctrl.send_file(&p);
                        self.file_path_input.clear();
                    }
                });
                ui.add_space(4.0);
                egui::ScrollArea::vertical()
                    .id_salt("files_scroll")
                    .max_height(ui.available_height().max(16.0))
                    .show(ui, |ui| {
                        if transfers.is_empty() {
                            ui.label(
                                RichText::new("No file transfers yet.")
                                    .italics()
                                    .color(Color32::from_rgb(115, 130, 145)),
                            );
                        }
                        for t in transfers.iter().rev() {
                            let card_resp = egui::Frame::group(ui.style())
                                .fill(Color32::from_rgb(18, 24, 34))
                                .show(ui, |ui| {
                                    let dir_lbl = match t.dir {
                                        TransferDir::Outgoing => "TX",
                                        TransferDir::Incoming => "RX",
                                    };
                                    ui.horizontal(|ui| {
                                        pill(
                                            ui,
                                            dir_lbl,
                                            if t.dir == TransferDir::Outgoing {
                                                Color32::from_rgb(35, 65, 95)
                                            } else {
                                                Color32::from_rgb(28, 78, 56)
                                            },
                                            Color32::WHITE,
                                        );
                                        let name_resp = ui.add(
                                            egui::Label::new(RichText::new(&t.name).strong())
                                                .sense(egui::Sense::click()),
                                        );
                                        if t.done {
                                            if let Some(p) = &t.path {
                                                if name_resp.double_clicked() {
                                                    open_in_file_manager(p);
                                                }
                                                name_resp
                                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                    .on_hover_text(format!("Double-click to open {p}"));
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(egui::Align::Center),
                                                    |ui| {
                                                        if ui.small_button("Open").clicked() {
                                                            open_in_file_manager(p);
                                                        }
                                                    },
                                                );
                                            }
                                        } else {
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    let abort_btn = egui::Button::new(
                                                        RichText::new("Abort")
                                                            .small()
                                                            .strong()
                                                            .color(Color32::from_rgb(255, 195, 195)),
                                                    )
                                                    .fill(Color32::from_rgb(120, 32, 36));
                                                    if ui
                                                        .add(abort_btn)
                                                        .on_hover_text(
                                                            "Abort this file transfer without disconnecting the QSO",
                                                        )
                                                        .clicked()
                                                    {
                                                        self.ctrl.abort_file_transfer(t.dir.clone());
                                                    }
                                                },
                                            );
                                        }
                                    });
                                    let frac = if t.size == 0 {
                                        1.0
                                    } else {
                                        (t.bytes_done as f32 / t.size as f32).clamp(0.0, 1.0)
                                    };
                                    ui.add(
                                        egui::ProgressBar::new(frac)
                                            .text(format!(
                                                "{} / {} B ({:.0}%)",
                                                t.bytes_done,
                                                t.size,
                                                frac * 100.0
                                            ))
                                            .desired_height(14.0),
                                    );
                                    if let Some(err) = &t.error {
                                        ui.label(
                                            RichText::new(err)
                                                .size(10.5)
                                                .color(Color32::from_rgb(245, 120, 110)),
                                        );
                                    } else if let Some(ok) = t.sha_ok {
                                        let col = if ok {
                                            Color32::from_rgb(115, 240, 165)
                                        } else {
                                            Color32::from_rgb(245, 100, 100)
                                        };
                                        ui.label(
                                            RichText::new(if ok {
                                                "SHA-256 PASS"
                                            } else {
                                                "SHA-256 FAIL"
                                            })
                                            .size(10.5)
                                            .color(col),
                                        );
                                    }
                                })
                                .response;
                            if t.done {
                                if let Some(p) = &t.path {
                                    let click_resp = ui.interact(
                                        card_resp.rect,
                                        ui.scope_id().with(("xfer_card", t.id)),
                                        egui::Sense::click(),
                                    );
                                    if click_resp.double_clicked() {
                                        open_in_file_manager(p);
                                    }
                                    click_resp
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(format!("Double-click to open {p}"));
                                }
                            }
                            ui.add_space(3.0);
                        }
                    });
                        },
                    );
                });
            });
    }

    fn show_rapid_qso_tab(&mut self, ui: &mut egui::Ui) {
        let (
            heard,
            feed,
            qso_log,
            active_slot,
            slots_active,
            cfg_narrow_slots,
            narrow_only_now,
            mycall,
            mygrid,
            dial_hz,
            mut rapid_cq_tmpl,
        ) = {
            let st = self.ctrl.state.lock().unwrap();
            let slots_active = match st.link_status.as_ref() {
                Some(ls) => !ls.narrow_slots_hz.is_empty(),
                None => st.config.narrow_slots_enabled,
            };
            let narrow_only_now = st.effective_narrow_only();
            (
                st.heard.values().cloned().collect::<Vec<_>>(),
                st.qso_feed.clone(),
                st.qso_log.clone(),
                st.active_slot_hz,
                slots_active,
                st.config.narrow_slots_enabled,
                narrow_only_now,
                st.config.callsign.clone(),
                st.config.grid.clone(),
                st.link_status
                    .as_ref()
                    .and_then(|s| s.dial_freq_hz)
                    .or(Some(st.config.manual_freq_hz)),
                st.config.rapid_qso_cq.clone(),
            )
        };

        // 4-Slot Selector + Micro-Beacon button
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Active Slot:").strong());
            for (idx, &hz) in DEFAULT_NARROW_SLOTS_HZ.iter().enumerate() {
                let sel = (active_slot - hz).abs() < 40.0;
                if ui
                    .selectable_label(sel, format!("S{} ({:.0} Hz)", idx + 1, hz))
                    .clicked()
                {
                    self.ctrl.state.lock().unwrap().active_slot_hz = hz;
                }
            }
            let wide_sel = (active_slot - USB_CARRIER_HZ).abs() < 40.0;
            if ui.selectable_label(wide_sel, "Wide (1500 Hz)").clicked() {
                self.ctrl.state.lock().unwrap().active_slot_hz = USB_CARRIER_HZ;
            }
            ui.separator();
            if ui.button("Send Micro-Beacon").clicked() {
                self.ctrl.send_beacon_now();
            }
        });
        if !slots_active {
            ui.horizontal_wrapped(|ui| {
                let msg = if cfg_narrow_slots {
                    "Note: 4-Slot 500 Hz RX is enabled in Setup, but the running modem is monitoring 1500 Hz only \
                     (older daemon or unsupported backend). Click 'Save & Start / Restart Modem' in Setup to apply."
                } else {
                    "Note: 4-Slot 500 Hz RX is off (RX is monitoring 1500 Hz only). \
                     Enable 4-Slot 500 Hz RX to receive replies on S1–S4."
                };
                ui.label(
                    RichText::new(msg)
                        .size(11.0)
                        .color(Color32::from_rgb(240, 200, 110)),
                );
                if !cfg_narrow_slots && ui.small_button("Enable 4-Slot RX").clicked() {
                    self.ctrl.set_narrow_slots_live(true);
                }
            });
        }

        ui.separator();

        // QSO Exchange Macro & ADIF Logging Bar
        let qso_gear_owned = rapid_qso_gear(narrow_only_now, active_slot);
        let qso_gear = qso_gear_owned.as_str();
        ui.horizontal_wrapped(|ui| {
            ui.label("Work:");
            ui.add(
                egui::TextEdit::singleline(&mut self.qso_call)
                    .desired_width(92.0)
                    .hint_text("CALLSIGN"),
            );
            ui.label("Grid:");
            ui.add(
                egui::TextEdit::singleline(&mut self.qso_grid)
                    .desired_width(64.0)
                    .hint_text("CN85"),
            );
            ui.label("S:");
            ui.add(
                egui::TextEdit::singleline(&mut self.qso_rst_sent)
                    .desired_width(42.0)
                    .hint_text("+10"),
            );
            ui.label("R:");
            ui.add(
                egui::TextEdit::singleline(&mut self.qso_rst_rcvd)
                    .desired_width(42.0)
                    .hint_text("+10"),
            );
            if ui
                .button("Clear")
                .on_hover_text("Clear Work, Grid, S, and R fields")
                .clicked()
            {
                self.qso_call.clear();
                self.qso_grid.clear();
                self.qso_rst_sent.clear();
                self.qso_rst_rcvd.clear();
            }

            let cq_preview = format_rapid_qso_cq(&rapid_cq_tmpl, &mycall, &mygrid);
            if ui
                .button("CQ")
                .on_hover_text(format!("Transmit on {qso_gear} @{active_slot:.0} Hz: {cq_preview}"))
                .clicked()
            {
                self.ctrl.send_dgram(
                    "CQ",
                    &cq_preview,
                    StreamId::Qso as u8,
                    Some(qso_gear.into()),
                    Some(active_slot),
                );
            }
            if ui.button("Reply").clicked() && !self.qso_call.trim().is_empty() {
                let txt = format!(
                    "{} DE {mycall} {} {mygrid}",
                    self.qso_call.trim().to_ascii_uppercase(),
                    self.qso_rst_sent
                );
                self.ctrl.send_dgram(
                    &self.qso_call,
                    &txt,
                    StreamId::Qso as u8,
                    Some(qso_gear.into()),
                    Some(active_slot),
                );
            }
            if ui.button("RRR 73").clicked() && !self.qso_call.trim().is_empty() {
                let txt = format!(
                    "{} DE {mycall} RRR {} 73",
                    self.qso_call.trim().to_ascii_uppercase(),
                    self.qso_rst_sent
                );
                self.ctrl.send_dgram(
                    &self.qso_call,
                    &txt,
                    StreamId::Qso as u8,
                    Some(qso_gear.into()),
                    Some(active_slot),
                );
            }
            if ui.button("Log ADIF").clicked() && !self.qso_call.trim().is_empty() {
                self.ctrl.log_qso(QsoLogEntry {
                    call: self.qso_call.trim().to_ascii_uppercase(),
                    utc: Utc::now(),
                    freq_hz: dial_hz,
                    submode: if qso_gear.starts_with('N') {
                        "OHF500".into()
                    } else {
                        "OHF2800".into()
                    },
                    rst_sent: self.qso_rst_sent.clone(),
                    rst_rcvd: self.qso_rst_rcvd.clone(),
                    gridsquare: self.qso_grid.clone(),
                    comment: self.qso_comment.clone(),
                });
            }
        });

        ui.horizontal_wrapped(|ui| {
            ui.label("CQ Msg:");
            let cq_resp = ui
                .add(
                    egui::TextEdit::singleline(&mut rapid_cq_tmpl)
                        .desired_width(240.0)
                        .hint_text(DEFAULT_RAPID_QSO_CQ),
                )
                .on_hover_text(
                    "Editable CQ text for the CQ button (saved automatically). \
                     Use {CALL} and {GRID} for automatic substitution, or enter custom text (e.g. CQ POTA US-1234 DE {CALL} {GRID}).",
                );
            if cq_resp.changed() {
                self.ctrl.state.lock().unwrap().config.rapid_qso_cq = rapid_cq_tmpl.clone();
                self.rapid_cq_dirty = true;
            }
            if cq_resp.lost_focus() && self.rapid_cq_dirty {
                self.rapid_cq_dirty = false;
                self.ctrl.save_config();
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.qso_custom_msg)
                    .desired_width(240.0)
                    .hint_text("Free-text QSO exchange on active slot..."),
            );
            if ui.button("Send QSO Burst").clicked() && !self.qso_custom_msg.trim().is_empty() {
                let dst = if self.qso_call.trim().is_empty() {
                    "CQ"
                } else {
                    self.qso_call.trim()
                };
                let txt = std::mem::take(&mut self.qso_custom_msg);
                self.ctrl.send_dgram(
                    dst,
                    &txt,
                    StreamId::Qso as u8,
                    Some(qso_gear.into()),
                    Some(active_slot),
                );
            }
            ui.label("Note:");
            ui.add(
                egui::TextEdit::singleline(&mut self.qso_comment)
                    .desired_width(120.0)
                    .hint_text("QSO note / ref"),
            );
        });

        ui.separator();

        // Split: Left = Heard Stations (click to work), Right = Live Overheard QSO Feed + ADIF Log
        let avail = ui.available_width();
        let gap = ui.spacing().item_spacing.x;
        let left_w = ((avail - gap) * 0.48).max(240.0);
        let right_w = (avail - left_w - gap).max(200.0);
        self.show_tx_queues_bottom(ui, "rapid");

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                let h = ui.available_height().max(0.0);
                ui.horizontal_top(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(left_w, h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "Heard Stations ({}) — double-click to populate Work & Peer",
                                        heard.len()
                                    ))
                                    .strong(),
                                );
                                if ui
                                    .add_enabled(!heard.is_empty(), egui::Button::new("Clear").small())
                                    .on_hover_text("Clear the Heard Stations list")
                                    .clicked()
                                {
                                    self.ctrl.clear_heard();
                                    self.selected_heard = None;
                                }
                            });
                            egui::ScrollArea::vertical()
                                .id_salt("heard_scroll")
                                .max_height(ui.available_height().max(16.0))
                                .show(ui, |ui| {
                        egui::Grid::new("heard_grid")
                            .striped(true)
                            .min_col_width(48.0)
                            .show(ui, |ui| {
                                ui.strong("Call");
                                ui.strong("Slot");
                                ui.strong("Gear");
                                ui.strong("SNR");
                                ui.strong("Grid");
                                ui.strong("Age");
                                ui.end_row();
                                for hst in &heard {
                                    let age = (Utc::now() - hst.last_seen).num_seconds().max(0);
                                    let is_sel = self
                                        .selected_heard
                                        .as_deref()
                                        .map(|s| s == hst.callsign)
                                        .unwrap_or(false);
                                    let r_call = ui
                                        .selectable_label(is_sel, &hst.callsign)
                                        .on_hover_text("Double-click to set Work & Peer");
                                    let r_slot = ui.selectable_label(is_sel, format!("{:.0}", hst.carrier_hz));
                                    let r_gear = ui.selectable_label(is_sel, &hst.gear);
                                    let r_snr = ui.selectable_label(is_sel, format!("{:+.1}", hst.snr_db));
                                    let r_grid = ui.selectable_label(is_sel, &hst.grid);
                                    let r_age = ui.selectable_label(is_sel, format!("{age}s"));
                                    let clicked = r_call.clicked()
                                        || r_slot.clicked()
                                        || r_gear.clicked()
                                        || r_snr.clicked()
                                        || r_grid.clicked()
                                        || r_age.clicked();
                                    let dbl = r_call.double_clicked()
                                        || r_slot.double_clicked()
                                        || r_gear.double_clicked()
                                        || r_snr.double_clicked()
                                        || r_grid.double_clicked()
                                        || r_age.double_clicked();
                                    if clicked {
                                        self.selected_heard = Some(hst.callsign.clone());
                                    }
                                    if dbl {
                                        self.selected_heard = Some(hst.callsign.clone());
                                        self.qso_call = hst.callsign.clone();
                                        self.qso_grid = hst.grid.clone();
                                        self.qso_rst_sent = format!("{:+.0}", hst.snr_db);
                                        if !self.was_connected {
                                            self.connect_peer_input = hst.callsign.clone();
                                        }
                                        self.ctrl.state.lock().unwrap().active_slot_hz = hst.carrier_hz;
                                    }
                                    ui.end_row();
                                }
                            });
                    });
                        },
                    );

                    ui.allocate_ui_with_layout(
                        egui::vec2(right_w, h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.label(
                                RichText::new(format!("Live 4-Slot Activity & Logged QSOs ({})", qso_log.len()))
                                    .strong(),
                            );
                            egui::ScrollArea::vertical()
                                .id_salt("qso_feed_scroll")
                                .stick_to_bottom(true)
                                .max_height(ui.available_height().max(16.0))
                                .show(ui, |ui| {
                        for item in &feed {
                            ui.horizontal_wrapped(|ui| {
                                let freq_part = format_rf_freq_mhz(item.rf_freq_hz)
                                    .map(|f| format!(" {f}"))
                                    .unwrap_or_default();
                                ui.label(
                                    RichText::new(format!(
                                        "{}{} @{:.0} {} {:+.0}dB",
                                        item.utc.format("%H:%M:%S"),
                                        freq_part,
                                        item.carrier_hz,
                                        item.gear,
                                        item.snr_db.unwrap_or(0.0)
                                    ))
                                    .monospace()
                                    .size(10.5)
                                    .color(Color32::from_rgb(130, 155, 180)),
                                );
                                let src_resp = ui.add(
                                    egui::Label::new(
                                        RichText::new(format!("{} -> {}", item.src, item.dst))
                                            .strong()
                                            .color(if item.addressed_to_us {
                                                Color32::from_rgb(120, 245, 175)
                                            } else {
                                                Color32::from_rgb(120, 200, 245)
                                            }),
                                    )
                                    .sense(egui::Sense::click()),
                                );
                                if src_resp.double_clicked() {
                                    self.qso_call = item.src.clone();
                                    if let Some(s) = item.snr_db {
                                        self.qso_rst_sent = format!("{s:+.0}");
                                    }
                                    if !self.was_connected {
                                        self.connect_peer_input = item.src.clone();
                                    }
                                    self.ctrl.state.lock().unwrap().active_slot_hz = item.carrier_hz;
                                }
                                ui.label(&item.text);
                            });
                        }
                    });
                        },
                    );
                });
            });
    }

    fn show_roundtable_tab(&mut self, ui: &mut egui::Ui) {
        let (
            joined_groups,
            relay_enabled,
            relay_tx_count,
            unattended,
            nav_sec,
            nav_src,
            csma_sec,
            tg_feed,
            bulletins,
        ) = {
            let st = self.ctrl.state.lock().unwrap();
            let ls = st.link_status.as_ref();
            (
                ls.map(|s| s.joined_talkgroups.clone()).unwrap_or_default(),
                ls.map(|s| s.relay_enabled).unwrap_or(false),
                ls.map(|s| s.relay_tx_count).unwrap_or(0),
                ls.map(|s| s.unattended).unwrap_or(false),
                ls.map(|s| s.nav_remaining_sec).unwrap_or(0.0),
                ls.and_then(|s| s.nav_source.clone()),
                ls.map(|s| s.csma_backoff_sec).unwrap_or(0.0),
                st.talkgroup_feed.iter().cloned().collect::<Vec<_>>(),
                st.bulletins.clone(),
            )
        };

        // Shared-channel MAC strip
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Shared-Channel MAC:").strong());
            if nav_sec > 0.05 {
                let src_s = nav_src.as_deref().unwrap_or("third-party");
                pill(
                    ui,
                    &format!("NAV {:.1}s ({src_s})", nav_sec),
                    Color32::from_rgb(130, 74, 16),
                    Color32::from_rgb(255, 224, 150),
                );
            } else if csma_sec > 0.05 {
                pill(
                    ui,
                    &format!("CSMA Backoff {:.1}s", csma_sec),
                    Color32::from_rgb(30, 76, 118),
                    Color32::from_rgb(185, 230, 255),
                );
            } else {
                pill(
                    ui,
                    "Channel Clear (NAV 0.0s)",
                    Color32::from_rgb(22, 68, 56),
                    Color32::from_rgb(130, 240, 200),
                );
            }
            ui.separator();
            let mut rel = relay_enabled;
            let rel_cb = ui
                .add_enabled(
                    !unattended,
                    egui::Checkbox::new(&mut rel, "1-Hop Auto-Relay (Attended)"),
                )
                .on_hover_text(
                    "Attended-only 1-hop skip-zone relay for joined #TALKGROUPs. \
                     Re-transmits under your own callsign (§ 97.119) with randomized backoff \
                     and automatic suppression if another station relays first. Hard-blocked in --unattended mode.",
                );
            if rel_cb.changed() {
                self.ctrl.set_relay_enabled(rel);
            }
            ui.label(
                RichText::new(format!("Relayed: {relay_tx_count}"))
                    .small()
                    .color(Color32::from_rgb(175, 190, 210)),
            );
            if ui
                .add_enabled(!unattended, egui::Button::new("Relay Last").small())
                .on_hover_text("Manually relay the most recent direct #TALKGROUP message (1-hop, attended-only).")
                .clicked()
            {
                let g = if self.tg_active_target.trim().is_empty() {
                    None
                } else {
                    Some(self.tg_active_target.trim().to_owned())
                };
                self.ctrl.relay_last_talkgroup(g);
            }
        });
        ui.separator();

        ui.columns(2, |cols| {
            // ---------------- Left column: #TALKGROUP Roundtable ----------------
            cols[0].heading("#TALKGROUP Roundtable");
            cols[0].horizontal(|ui| {
                ui.label("Join:");
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.tg_join_input)
                        .hint_text("#PNWNET")
                        .desired_width(120.0),
                );
                let submit = ui.button("Join").clicked()
                    || (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                if submit && !self.tg_join_input.trim().is_empty() {
                    let g = self.tg_join_input.trim().to_owned();
                    self.ctrl.join_talkgroup(&g);
                    let norm = if g.starts_with('#') {
                        g.to_ascii_uppercase()
                    } else {
                        format!("#{}", g.to_ascii_uppercase())
                    };
                    self.tg_active_target = norm.clone();
                    self.bul_dst_input = norm;
                    self.tg_join_input.clear();
                }
            });

            cols[0].horizontal_wrapped(|ui| {
                if joined_groups.is_empty() {
                    ui.label(
                        RichText::new("No talkgroups joined yet — join e.g. #PNWNET above.")
                            .small()
                            .color(Color32::from_rgb(160, 170, 185)),
                    );
                } else {
                    for g in &joined_groups {
                        let selected = self.tg_active_target.eq_ignore_ascii_case(g);
                        let btn = egui::Button::new(RichText::new(g).strong().color(if selected {
                            Color32::BLACK
                        } else {
                            Color32::from_rgb(190, 230, 255)
                        }))
                        .fill(if selected {
                            Color32::from_rgb(95, 200, 255)
                        } else {
                            Color32::from_rgb(35, 50, 72)
                        })
                        .small();
                        if ui.add(btn).clicked() {
                            self.tg_active_target = g.clone();
                            self.bul_dst_input = g.clone();
                        }
                        if ui
                            .small_button("×")
                            .on_hover_text(format!("Leave {g}"))
                            .clicked()
                        {
                            self.ctrl.leave_talkgroup(g);
                        }
                    }
                }
            });

            cols[0].add_space(4.0);
            let feed_h = (cols[0].available_height() - 42.0).max(120.0);
            egui::Frame::group(cols[0].style())
                .fill(Color32::from_rgb(14, 18, 26))
                .show(&mut cols[0], |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("roundtable_tg_feed")
                        .max_height(feed_h)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            if tg_feed.is_empty() {
                                ui.label(
                                    RichText::new("Waiting for #TALKGROUP roundtable traffic...")
                                        .italics()
                                        .color(Color32::from_rgb(130, 145, 165)),
                                );
                            }
                            for m in &tg_feed {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(m.ts.format("%H:%M:%S").to_string())
                                            .monospace()
                                            .small()
                                            .color(Color32::from_rgb(120, 132, 150)),
                                    );
                                    ui.label(
                                        RichText::new(&m.group)
                                            .monospace()
                                            .strong()
                                            .color(Color32::from_rgb(110, 210, 255)),
                                    );
                                    let orig_color = if m.outgoing {
                                        Color32::from_rgb(120, 235, 175)
                                    } else {
                                        Color32::from_rgb(245, 215, 130)
                                    };
                                    ui.label(RichText::new(&m.orig).strong().color(orig_color));
                                    if let Some(ref via) = m.via {
                                        ui.label(
                                            RichText::new(format!("(via {via})"))
                                                .small()
                                                .color(Color32::from_rgb(255, 175, 90)),
                                        );
                                    }
                                    if let Some(snr) = m.snr_db {
                                        ui.label(
                                            RichText::new(format!("[{snr:+.1} dB]"))
                                                .small()
                                                .color(Color32::from_rgb(145, 160, 180)),
                                        );
                                    }
                                    ui.label(&m.text);
                                });
                            }
                        });
                });

            cols[0].add_space(4.0);
            cols[0].horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.tg_active_target)
                        .hint_text("#PNWNET")
                        .desired_width(92.0),
                );
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.tg_msg_input)
                        .hint_text("Type roundtable message...")
                        .desired_width((ui.available_width() - 62.0).max(80.0)),
                );
                let send = ui.button("Send").clicked()
                    || (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                if send && !self.tg_msg_input.trim().is_empty() {
                    let target = self.tg_active_target.trim().to_owned();
                    let msg = self.tg_msg_input.trim().to_owned();
                    self.ctrl.send_talkgroup_chat(&target, &msg, None, None);
                    self.tg_msg_input.clear();
                }
            });

            // ---------------- Right column: FLAMP-Style Multicast Bulletins ----------------
            cols[1].heading("FLAMP-Style Multicast Bulletins (<= 64 KiB)");
            egui::Frame::group(cols[1].style()).show(&mut cols[1], |ui| {
                ui.horizontal(|ui| {
                    ui.label("To:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.bul_dst_input)
                            .hint_text("#PNWNET / QST")
                            .desired_width(96.0),
                    );
                    ui.label("Title:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.bul_title_input)
                            .hint_text("net-report.txt")
                            .desired_width(130.0),
                    );
                    ui.checkbox(&mut self.bul_compress, "zstd");
                });
                ui.add(
                    egui::TextEdit::multiline(&mut self.bul_body_input)
                        .hint_text("Enter bulletin text to multicast in numbered blocks...")
                        .desired_rows(3)
                        .desired_width(f32::INFINITY),
                );
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!unattended, egui::Button::new("Send Text Bulletin"))
                        .on_disabled_hover_text("Multicast bulletin TX is attended-only (--unattended mode).")
                        .clicked()
                        && !self.bul_body_input.trim().is_empty()
                    {
                        let dst = if self.bul_dst_input.trim().is_empty() {
                            "QST".to_owned()
                        } else {
                            self.bul_dst_input.trim().to_owned()
                        };
                        let title = if self.bul_title_input.trim().is_empty() {
                            "bulletin.txt".to_owned()
                        } else {
                            self.bul_title_input.trim().to_owned()
                        };
                        let bytes = self.bul_body_input.as_bytes().to_vec();
                        self.ctrl
                            .send_bulletin(&dst, &title, bytes, None, self.bul_compress, None);
                        self.bul_body_input.clear();
                    }
                });
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.bul_file_input)
                            .hint_text("Or file path (<= 64 KiB)")
                            .desired_width((ui.available_width() - 165.0).max(120.0)),
                    );
                    if ui.small_button("Browse…").clicked() {
                        if let Some(p) = rfd::FileDialog::new().pick_file() {
                            self.bul_file_input = p.to_string_lossy().into_owned();
                        }
                    }
                    if ui
                        .add_enabled(!unattended, egui::Button::new("Send File").small())
                        .on_disabled_hover_text("Multicast bulletin TX is attended-only (--unattended mode).")
                        .clicked()
                        && !self.bul_file_input.trim().is_empty()
                    {
                        let dst = if self.bul_dst_input.trim().is_empty() {
                            "QST".to_owned()
                        } else {
                            self.bul_dst_input.trim().to_owned()
                        };
                        let path = PathBuf::from(self.bul_file_input.trim());
                        self.ctrl
                            .send_bulletin_file(&dst, &path, None, self.bul_compress, None);
                    }
                });
            });

            cols[1].add_space(4.0);
            cols[1].label(RichText::new("Active & Received Bulletins").strong());
            egui::ScrollArea::vertical()
                .id_salt("roundtable_bulletins")
                .show(&mut cols[1], |ui| {
                    if bulletins.is_empty() {
                        ui.label(
                            RichText::new("No active bulletins yet.")
                                .italics()
                                .color(Color32::from_rgb(130, 145, 165)),
                        );
                    }
                    for b in bulletins.iter().rev() {
                        egui::Frame::group(ui.style())
                            .fill(Color32::from_rgb(18, 22, 32))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(format!("[#{}]", b.bid))
                                            .monospace()
                                            .strong()
                                            .color(Color32::from_rgb(110, 210, 255)),
                                    );
                                    let title = if b.title.is_empty() {
                                        "(awaiting header)"
                                    } else {
                                        b.title.as_str()
                                    };
                                    ui.label(RichText::new(title).strong());
                                });
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(format!("{} -> {}", b.orig, b.dst))
                                            .small()
                                            .color(Color32::from_rgb(175, 188, 208)),
                                    );
                                    let blk_text = if b.total_blocks > 0 {
                                        format!("{}/{} blks", b.received_blocks, b.total_blocks)
                                    } else {
                                        format!("{} blks", b.received_blocks)
                                    };
                                    ui.label(RichText::new(blk_text).monospace().small());
                                    if b.phase == "complete" {
                                        match b.sha_ok {
                                            Some(true) => {
                                                pill(
                                                    ui,
                                                    "SHA OK",
                                                    Color32::from_rgb(20, 95, 55),
                                                    Color32::from_rgb(165, 250, 195),
                                                );
                                            }
                                            Some(false) => {
                                                pill(
                                                    ui,
                                                    "SHA MISMATCH",
                                                    Color32::from_rgb(145, 30, 30),
                                                    Color32::WHITE,
                                                );
                                            }
                                            None => {}
                                        }
                                    } else if b.phase == "tx_started" {
                                        pill(
                                            ui,
                                            "TX",
                                            Color32::from_rgb(35, 70, 120),
                                            Color32::from_rgb(195, 225, 255),
                                        );
                                    }
                                });

                                if !b.missing_blocks.is_empty() || b.want_header {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "Missing: {:?}{}",
                                                b.missing_blocks,
                                                if b.want_header { " (+ header)" } else { "" }
                                            ))
                                            .small()
                                            .color(Color32::from_rgb(255, 200, 110)),
                                        );
                                        if !b.outgoing
                                            && b.phase != "complete"
                                            && ui
                                                .add_enabled(!unattended, egui::Button::new("Request Fills").small())
                                                .on_disabled_hover_text("Bulletin fill requests are attended-only (--unattended mode).")
                                                .clicked()
                                        {
                                            let dst = if !b.dst.trim().is_empty() {
                                                b.dst.trim().to_owned()
                                            } else if !self.tg_active_target.trim().is_empty() {
                                                self.tg_active_target.trim().to_owned()
                                            } else if !self.bul_dst_input.trim().is_empty() {
                                                self.bul_dst_input.trim().to_owned()
                                            } else {
                                                "QST".to_owned()
                                            };
                                            self.ctrl.request_bulletin_fills(
                                                &b.orig, b.bid, &dst, None, None,
                                            );
                                        }
                                    });
                                }

                                if !b.pending_fill_requesters.is_empty() {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "Fill req from {}: {:?}",
                                                b.pending_fill_requesters.join(", "),
                                                b.pending_fill_blocks
                                            ))
                                            .small()
                                            .color(Color32::from_rgb(255, 175, 95)),
                                        );
                                        if ui
                                            .add_enabled(
                                                !unattended,
                                                egui::Button::new("Send Fills").small(),
                                            )
                                            .clicked()
                                        {
                                            self.ctrl.send_bulletin_fills(
                                                b.bid, Some(b.orig.clone()), None, vec![], false, None, None,
                                            );
                                        }
                                    });
                                } else if b.outgoing || b.phase == "complete" {
                                    ui.horizontal(|ui| {
                                        if ui
                                            .add_enabled(
                                                !unattended,
                                                egui::Button::new("Rebroadcast All").small(),
                                            )
                                            .clicked()
                                        {
                                            let all_blks: Vec<u16> = (0..b.total_blocks).collect();
                                            self.ctrl.send_bulletin_fills(
                                                b.bid, Some(b.orig.clone()), None, all_blks, true, None, None,
                                            );
                                        }
                                    });
                                }

                                if let Some(ref p) = b.saved_path {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new(format!("Saved: {p}"))
                                                .small()
                                                .color(Color32::from_rgb(135, 225, 175)),
                                        );
                                        if ui.small_button("Open").clicked() {
                                            open_in_file_manager(p);
                                        }
                                    });
                                }
                                if let Some(ref prev) = b.preview_text {
                                    ui.label(
                                        RichText::new(prev)
                                            .small()
                                            .color(Color32::from_rgb(210, 220, 235)),
                                    );
                                }
                                if let Some(ref err) = b.error {
                                    ui.label(
                                        RichText::new(format!("Error: {err}"))
                                            .small()
                                            .color(Color32::from_rgb(255, 120, 120)),
                                    );
                                }
                            });
                    }
                });
        });
    }

    fn show_winlink_tab(&mut self, ui: &mut egui::Ui) {
        let (enabled, ctrl_p, data_p, kiss_en, kiss_p, connected, buf_b) = {
            let st = self.ctrl.state.lock().unwrap();
            (
                st.config.winlink_enabled,
                st.config.winlink_ctrl_port,
                st.config.winlink_data_port,
                st.config.kiss_enabled,
                st.config.kiss_port,
                st.winlink_connected,
                st.winlink_buffer_bytes,
            )
        };

        egui::ScrollArea::vertical().id_salt("tnc_scroll").show(ui, |ui| {
            ui.heading("TNC Bridges — Winlink / Pat / BPQ32 (:8300/:8301) & KISS (:8100)");
            ui.add_space(6.0);

            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label(RichText::new("1. VARA-HF Compatible TCP TNC (Pat, Winlink Express, BPQ32, VarAC, RadioMail)").strong());
                let mut en = enabled;
                if ui
                    .checkbox(&mut en, "Enable VARA-HF compatible TCP TNC Shim (applies on daemon restart)")
                    .changed()
                {
                    {
                        let mut st = self.ctrl.state.lock().unwrap();
                        st.config.winlink_enabled = en;
                    }
                    self.ctrl.save_config();
                }

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.strong("Control / Data Ports:");
                    ui.monospace(format!("127.0.0.1:{ctrl_p} / :{data_p}"));
                    ui.separator();
                    ui.strong("Client:");
                    ui.label(if connected { "Connected" } else { "Listening (idle)" });
                    ui.separator();
                    ui.strong("In-Flight Buffer:");
                    ui.monospace(format!("{buf_b} bytes"));
                });
                ui.label(
                    RichText::new(
                        "Supports MYCALL, LISTEN (ON/OFF/CQ), CONNECT, DISCONNECT, ABORT, BW500/2300/2750, \
                         PING/PONG, PENDING/CANCELPENDING, IAMALIVE, SN, BITRATE, BUFFER, BUSY, and PTT ON/OFF. \
                         If your client app controls CAT/PTT directly, pick 'VOX / SignaLink / External App (TCP 8300 PTT)' in Setup.",
                    )
                    .size(11.0)
                    .color(Color32::from_rgb(160, 185, 210)),
                );
                ui.add_space(4.0);
                ui.label("Pat (`pat configure`) snippet under `varahf`:");
                let snippet = format!(
                    "{{\n  \"varahf\": {{\n    \"addr\": \"127.0.0.1:{ctrl_p}\",\n    \"bandwidth\": 2750\n  }}\n}}"
                );
                let mut readonly = snippet.clone();
                ui.add(
                    egui::TextEdit::multiline(&mut readonly)
                        .code_editor()
                        .desired_rows(5)
                        .desired_width(360.0),
                );
            });

            ui.add_space(8.0);

            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label(RichText::new("2. Optional KISS-over-TCP TNC (APRSISCE/32, PinPoint, YAAC, BPQ32 KISS)").strong());
                let mut k_en = kiss_en;
                let mut k_port = kiss_p;
                let mut k_changed = false;
                ui.horizontal(|ui| {
                    k_changed |= ui
                        .checkbox(&mut k_en, "Enable KISS-over-TCP Server (applies on daemon restart)")
                        .changed();
                    ui.separator();
                    ui.label("Port:");
                    k_changed |= ui
                        .add(egui::DragValue::new(&mut k_port).range(1024..=65535))
                        .changed();
                });
                if k_changed {
                    {
                        let mut st = self.ctrl.state.lock().unwrap();
                        st.config.kiss_enabled = k_en;
                        st.config.kiss_port = k_port;
                    }
                    self.ctrl.save_config();
                }
                ui.label(
                    RichText::new(
                        "Maps KISS data frames 1:1 onto open-hf-2800 FEC-only datagrams (Stream #12) with automatic § 97.119 ID and LBT. \
                         Best for APRS / UI / short packet traffic; use TCP :8300/:8301 above for connected Winlink/BBS/bulk sessions to avoid double-ARQ.",
                    )
                    .size(11.0)
                    .color(Color32::from_rgb(160, 185, 210)),
                );
            });
        });
    }

    /// Push live Digital TX Gain updates to the running daemon (throttled while dragging, immediate on release).
    fn push_live_tx_gain(&mut self, gain: f32, is_connected: bool, force: bool) {
        if !is_connected || !gain.is_finite() {
            return;
        }
        let g = gain.clamp(0.05, 5.0);
        let unchanged = self
            .last_live_tx_gain
            .map(|prev| (prev - g).abs() < 0.0005)
            .unwrap_or(false);
        if unchanged {
            return;
        }
        let now = std::time::Instant::now();
        if force || now.duration_since(self.last_live_tx_gain_at).as_millis() >= 50 {
            self.last_live_tx_gain = Some(g);
            self.last_live_tx_gain_at = now;
            self.ctrl.set_tx_gain(g);
        }
    }

    fn show_setup_tab(&mut self, ui: &mut egui::Ui) {
        let (
            audio_in_list,
            audio_out_list,
            serial_list,
            devices_probing,
            device_probe_error,
            tx_check,
            first_run,
            conn_state,
            dial_hz,
            cat_status,
            calibrating_tx,
            tx_hold,
            unattended,
            narrow_only,
            live_tx_gain,
        ) = {
            let st = self.ctrl.state.lock().unwrap();
            (
                st.audio_inputs.clone(),
                st.audio_outputs.clone(),
                st.serial_ports.clone(),
                st.devices_probing,
                st.device_probe_error.clone(),
                st.link_status.as_ref().map(|s| s.tx_check.clone()),
                !st.config.first_run_complete,
                st.conn_state.clone(),
                st.link_status.as_ref().and_then(|s| s.dial_freq_hz),
                st.link_status.as_ref().map(CatStatus::from),
                st.link_status.as_ref().map(|s| s.calibrating_tx).unwrap_or(false),
                st.link_status.as_ref().map(|s| s.tx_hold).unwrap_or(false),
                st.link_status.as_ref().map(|s| s.unattended).unwrap_or(false),
                st.effective_narrow_only(),
                st.link_status.as_ref().and_then(|s| s.tx_gain),
            )
        };
        let is_connected = matches!(conn_state, ConnectionState::Connected { .. });
        if calibrating_tx {
            if self.cal_started_at.is_none() {
                self.cal_started_at = Some(std::time::Instant::now());
            }
        } else if !self.cal_hold_active {
            self.cal_started_at = None;
        }
        let mut live_gain_update: Option<(f32, bool)> = None;
        let mut live_busy_update = false;
        let mut live_expire_update: Option<Option<f32>> = None;
        let mut live_narrow_slots: Option<bool> = None;
        let mut live_monitor: Option<bool> = None;
        let mut live_cw_id: Option<bool> = None;
        let mut live_narrow_only_setup: Option<bool> = None;
        let mut live_profile_select: Option<String> = None;
        let mut live_enforce_bandplan: Option<bool> = None;
        let mut sync_profiles_clicked = false;
        let mut import_profile_clicked = false;
        let mut reload_profiles_clicked = false;
        let mut open_customizer_for: Option<BandplanProfile> = None;

        if first_run {
            egui::Frame::group(ui.style())
                .fill(Color32::from_rgb(20, 46, 68))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("Welcome to open-hf-2800 — Station Setup & Calibration Wizard")
                            .strong()
                            .size(14.0)
                            .color(Color32::from_rgb(130, 230, 255)),
                    );
                    ui.label("Configure your callsign, USB-DATA audio devices, and CAT/PTT driver below, then click Save & Start Modem.");
                });
            ui.add_space(6.0);
        }

        egui::ScrollArea::vertical().id_salt("setup_scroll").show(ui, |ui| {
            let mut refresh_clicked = false;
            let mut open_deep_snr_clicked = false;
            let mut st = self.ctrl.state.lock().unwrap();
            let ohfd_status_snap = st.link_status.as_ref().map(|ls| {
                (
                    ls.ohfd_enabled.unwrap_or(st.config.ohfd_enabled),
                    ls.ohfd_center_hz.unwrap_or(st.config.ohfd_center_hz),
                    ls.ohfd_rx_count,
                    ls.ohfd_tx_count,
                )
            });
            let igate_status_snap = st.link_status.as_ref().map(|ls| {
                (
                    ls.igate_active.unwrap_or(false),
                    ls.igate_aprs_sent,
                    ls.igate_sondehub_sent,
                    ls.igate_psk_forwarded,
                    ls.igate_last_error.clone(),
                )
            });
            let aprs_pass_status = ohf_app::config::aprs_passcode_status(
                st.link_status.as_ref().and_then(|ls| ls.igate_aprs_passcode_set),
                st.config.aprs_igate_enabled,
            );
            // fix11: what the running daemon reports it uses (None = not connected, or a daemon older than fix11).
            let running_busy: Option<(String, f32)> = if is_connected {
                st.link_status.as_ref().and_then(|ls| {
                    ls.busy_sensitivity
                        .as_ref()
                        .map(|p| (p.to_ascii_lowercase(), ls.busy_threshold_offset_db.unwrap_or(0.0) as f32))
                })
            } else {
                None
            };
            let running_tx_expire: Option<Option<f32>> = if is_connected {
                st.link_status.as_ref().map(|ls| ls.tx_expire_sec.map(|v| v as f32))
            } else {
                None
            };
            let running_narrow_slots_active: Option<bool> = if is_connected {
                st.link_status.as_ref().map(|ls| !ls.narrow_slots_hz.is_empty())
            } else {
                None
            };
            let running_pskreporter_active: Option<bool> = if is_connected {
                st.link_status.as_ref().and_then(|ls| ls.pskreporter_active)
            } else {
                None
            };
            let running_narrow_locked: bool = is_connected
                && st
                    .link_status
                    .as_ref()
                    .map(|ls| ls.narrow_locked)
                    .unwrap_or(false);
            // fix11 review: only claim "doesn't report" once a status frame has arrived.
            let have_link_status = is_connected && st.link_status.is_some();
            let profile_list: Vec<(String, String, ProfileSource, String, String, u32, u32)> = st
                .bandplan_registry
                .list()
                .into_iter()
                .map(|e| {
                    (
                        e.profile.id.clone(),
                        e.profile.name.clone(),
                        e.source,
                        e.profile.authority.clone(),
                        e.profile.revision.clone(),
                        e.profile.rules.id_interval_sec,
                        e.profile.rules.wide_max_bw_hz,
                    )
                })
                .collect();
            let active_bp = st.active_bandplan().clone();
            let suggested_bp = st
                .suggested_bandplan_for_callsign()
                .map(|e| (e.profile.id.clone(), e.profile.name.clone()));
            let sync_state = st.profile_sync_state.clone();
            let custom_dir_hint = st
                .bandplan_registry
                .custom_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            let active_band = st
                .link_status
                .as_ref()
                .and_then(|s| s.dial_freq_hz)
                .or_else(|| {
                    if st.config.manual_freq_hz.is_finite() && st.config.manual_freq_hz > 0.0 {
                        Some(st.config.manual_freq_hz)
                    } else {
                        None
                    }
                })
                .and_then(|hz| ohf_app::ClientConfig::normalize_tx_gain_band(freq_to_band(hz)));
            let cfg = &mut st.config;

            // STEP 1: Station Identity & Daemon Mode
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label(RichText::new("1. Station Identity & Daemon Mode").strong());
                egui::Grid::new("setup_step1").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                    ui.label("Callsign (with optional -SSID):");
                    ui.text_edit_singleline(&mut cfg.callsign);
                    ui.end_row();

                    ui.label("Maidenhead Grid (4 or 6 char):");
                    ui.text_edit_singleline(&mut cfg.grid);
                    ui.end_row();

                    ui.label("Rig Max / Nominal Power:")
                        .on_hover_text("Nominal full-drive rig output power (used for beacons, QSL cards, and OHFD estimated output power).");
                    ui.horizontal_wrapped(|ui| {
                        ui.add(
                            egui::DragValue::new(&mut cfg.pwr_dbm)
                                .range(0..=60)
                                .suffix(" dBm"),
                        );
                        ui.label(
                            RichText::new(format!(
                                "≈ {}",
                                ohf_proto::format_power_watts(ohf_proto::dbm_to_watts(
                                    cfg.pwr_dbm as f64
                                ))
                            ))
                            .monospace(),
                        );
                        for &(label, dbm) in &[
                            ("5W", 37u8),
                            ("10W", 40),
                            ("25W", 44),
                            ("50W", 47),
                            ("100W", 50),
                        ] {
                            if ui.selectable_label(cfg.pwr_dbm == dbm, label).clicked() {
                                cfg.pwr_dbm = dbm;
                            }
                        }
                    });
                    ui.end_row();

                    ui.label("Daemon Connection Mode:");
                    ui.horizontal(|ui| {
                        ui.radio_value(&mut cfg.daemon_mode, DaemonMode::ManagedLocal, "Managed Local (Auto-Start)");
                        ui.radio_value(&mut cfg.daemon_mode, DaemonMode::Remote, "Remote Daemon (LAN / Pi)");
                    });
                    ui.end_row();

                    if cfg.daemon_mode == DaemonMode::Remote {
                        ui.label("Remote Host / API / OHFT Ports:");
                        ui.horizontal(|ui| {
                            ui.add(egui::TextEdit::singleline(&mut cfg.remote_host).desired_width(130.0));
                            ui.add(egui::DragValue::new(&mut cfg.remote_api_port));
                            ui.add(egui::DragValue::new(&mut cfg.remote_telemetry_port));
                        });
                        ui.end_row();
                    } else {
                        ui.label("Daemon Binary Override (optional):");
                        ui.add(
                            egui::TextEdit::singleline(&mut cfg.daemon_cmd)
                                .desired_width(260.0)
                                .hint_text("Auto-detect ohf-modemd / ohf-daemon"),
                        );
                        ui.end_row();
                    }

                    ui.label("Mode Options:");
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            if ui
                                .checkbox(&mut cfg.narrow_only, "500 Hz Narrow Only (30m / ACDS)")
                                .on_hover_text(
                                    "Restrict TX to 500 Hz narrowband gears (G0/N1–N3). \
                                     Applies live when possible; clearing a startup --narrow-only lock requires a modem restart.",
                                )
                                .changed()
                            {
                                live_narrow_only_setup = Some(cfg.narrow_only);
                            }
                            if ui
                                .checkbox(&mut cfg.narrow_slots_enabled, "4-Slot 500 Hz RX")
                                .on_hover_text(
                                    "Monitor all four 500 Hz narrowband slots (S1–S4) simultaneously alongside Wide RX. \
                                     Applies immediately to the running modem. Recommended for 2018+ quad-core CPUs; \
                                     leave unchecked on modest/older shack PCs for lower-CPU single-carrier (1500 Hz) Wide + Narrow RX.",
                                )
                                .changed()
                            {
                                live_narrow_slots = Some(cfg.narrow_slots_enabled);
                            }
                        });
                        ui.horizontal(|ui| {
                            if ui.checkbox(&mut cfg.monitor_dgrams, "Monitor All QSOs").changed() {
                                live_monitor = Some(cfg.monitor_dgrams);
                            }
                            if ui
                                .checkbox(&mut cfg.cw_id_enabled, "CW ID (EOT / 10m)")
                                .on_hover_text(
                                    "Transmit a raised-cosine audio CW station ID (DE <CALL>, 18 WPM @ 750 Hz, <=20 WPM) \
                                     after QSO disconnect and when the periodic station ID timer expires.",
                                )
                                .changed()
                            {
                                live_cw_id = Some(cfg.cw_id_enabled);
                            }
                        });
                        if let Some(active) = running_narrow_slots_active {
                            if active != cfg.narrow_slots_enabled {
                                ui.label(
                                    RichText::new(if active {
                                        "Running modem still has 4-Slot 500 Hz RX active — click 'Save & Start / Restart Modem' to disable."
                                    } else {
                                        "Running modem is still monitoring 1500 Hz only — click 'Save & Start / Restart Modem' to apply."
                                    })
                                    .size(11.0)
                                    .color(Color32::from_rgb(245, 200, 100)),
                                );
                            }
                        }
                        if running_narrow_locked && !cfg.narrow_only {
                            ui.label(
                                RichText::new(
                                    "Running modem was started with --narrow-only (locked) — click 'Save & Start / Restart Modem' to unlock Wide mode.",
                                )
                                .size(11.0)
                                .color(Color32::from_rgb(245, 200, 100)),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label("PSKReporter:");
                    ui.vertical(|ui| {
                        let psk_hover =
                            "Off by default. Changes apply on Save & Start / Restart Modem (Managed Local mode).";
                        ui.checkbox(
                            &mut cfg.pskreporter_enabled,
                            "Report decoded stations to PSKReporter",
                        )
                        .on_hover_text(psk_hover);
                        let psk_target_host = cfg.effective_pskreporter_host();
                        ui.label(
                            RichText::new(format!(
                                "Opt-in. When enabled, sends your callsign, grid square, optional antenna/rig, \
                                 and fully decoded spots (callsign, frequency, SNR, mode) to {psk_target_host} via UDP. \
                                 Header-only CRC failures are not spotted by default, and PSKReporter lists your station \
                                 as an active monitor once at least one spot is reported. Nothing is sent while unchecked. \
                                 Changes apply on Save & Start / Restart Modem."
                            ))
                            .size(11.0)
                            .color(Color32::from_rgb(165, 178, 195)),
                        );
                        ui.horizontal(|ui| {
                            ui.label("Antenna (optional):");
                            let ant_hint = if !cfg.qsl_ant.trim().is_empty() {
                                format!("Fallback: {} (from QSL Antenna)", cfg.qsl_ant.trim())
                            } else {
                                "e.g. 40/20m Dipole (falls back to QSL Antenna)".to_owned()
                            };
                            ui.add(
                                egui::TextEdit::singleline(&mut cfg.pskreporter_antenna)
                                    .desired_width(260.0)
                                    .hint_text(ant_hint),
                            )
                            .on_hover_text(psk_hover);
                        });
                        ui.horizontal(|ui| {
                            ui.label("Rig (optional):");
                            let rig_hint = if let Some(label) = cfg.selected_rigctld_preset_label() {
                                format!("Fallback: {label} (radio preset)")
                            } else if !cfg.qsl_rig.trim().is_empty() {
                                format!("Fallback: {} (from QSL Rig)", cfg.qsl_rig.trim())
                            } else {
                                "e.g. IC-7300 (radio preset, else QSL Rig)".to_owned()
                            };
                            ui.add(
                                egui::TextEdit::singleline(&mut cfg.pskreporter_rig)
                                    .desired_width(260.0)
                                    .hint_text(rig_hint),
                            )
                            .on_hover_text(psk_hover);
                        });
                        if let Some(warning) =
                            cfg.pskreporter_running_mismatch_warning(running_pskreporter_active)
                        {
                            ui.label(
                                RichText::new(warning)
                                    .size(11.0)
                                    .color(Color32::from_rgb(245, 200, 100)),
                            );
                        }
                        for warning in cfg.pskreporter_setup_warnings() {
                            ui.label(
                                RichText::new(warning)
                                    .size(11.0)
                                    .color(Color32::from_rgb(245, 200, 100)),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label("Deep-SNR (OHFD):");
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            let en_resp = ui.checkbox(
                                &mut cfg.ohfd_enabled,
                                "Listen on OHFD30/60/120 (200 Hz async sub-band)",
                            );
                            if en_resp.changed() {
                                let hz = self.pending_ohfd_cfg_push.take().and_then(|(_, h)| h);
                                self.pending_ohfd_cfg_push = Some((Some(cfg.ohfd_enabled), hz));
                            }
                            ui.label("Center (Hz):");
                            let hz_resp = ui
                                .add(
                                    egui::TextEdit::singleline(&mut self.ohfd_center_input)
                                        .desired_width(64.0)
                                        .hint_text("2600"),
                                )
                                .on_hover_text(
                                    "Center audio frequency for the 200 Hz OHFD sub-band (default 2600 Hz = 2500–2700 Hz, clear of narrow slots S1–S4).",
                                );
                            if hz_resp.changed() {
                                match self.ohfd_center_input.trim().parse::<f32>() {
                                    Ok(v) if v.is_finite() && (400.0..=3_200.0).contains(&v) => {
                                        cfg.ohfd_center_hz = v;
                                        self.ohfd_center_err = None;
                                    }
                                    _ => {
                                        self.ohfd_center_err =
                                            Some("Enter 400..3200 Hz".to_owned());
                                    }
                                }
                            }
                            if ui
                                .small_button("Apply")
                                .on_hover_text("Push OHFD enabled/center frequency to the running daemon")
                                .clicked()
                                && self.ohfd_center_err.is_none()
                            {
                                self.pending_ohfd_cfg_push =
                                    Some((Some(cfg.ohfd_enabled), Some(cfg.ohfd_center_hz)));
                            }
                        });
                        if let Some(err) = &self.ohfd_center_err {
                            ui.label(
                                RichText::new(err)
                                    .size(11.0)
                                    .color(Color32::from_rgb(255, 130, 120)),
                            );
                        }
                        ui.horizontal(|ui| {
                            if let Some((en, hz, rx, tx)) = &ohfd_status_snap {
                                let state_txt = if *en {
                                    format!("RX {rx} · TX {tx} · {hz:.0} Hz")
                                } else {
                                    format!("OFF · RX {rx} · TX {tx}")
                                };
                                ui.label(
                                    RichText::new(state_txt)
                                        .monospace()
                                        .size(10.5)
                                        .color(Color32::from_rgb(165, 190, 210)),
                                );
                            }
                            if ui.small_button("Open Deep-SNR Tab →").clicked() {
                                open_deep_snr_clicked = true;
                            }
                        });
                    });
                    ui.end_row();

                    ui.label("iGate / Fan-Out (opt-in):");
                    ui.vertical(|ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.checkbox(&mut cfg.aprs_igate_enabled, "APRS-IS iGate")
                                .on_hover_text("Upload OHFD schemas 0..=6 and StreamID.APRS TNC2 packets to APRS-IS (restart modem to apply)");
                            ui.checkbox(&mut cfg.sondehub_enabled, "SondeHub Amateur")
                                .on_hover_text("Upload OHFD schema 1 balloon telemetry via OS curl (restart modem to apply)");
                            ui.checkbox(&mut cfg.pskreporter_ohfd_enabled, "PSKReporter OHFD")
                                .on_hover_text("Forward OHFD30/60/120 spots into the opt-in PSKReporter IPFIX worker (requires PSKReporter enabled + restart)");
                        });
                        ui.horizontal(|ui| {
                            ui.label("APRS Host:");
                            let host_resp = ui.add(
                                egui::TextEdit::singleline(&mut cfg.aprs_host)
                                    .desired_width(150.0)
                                    .hint_text("rotate.aprs2.net"),
                            );
                            if host_resp.changed() {
                                cfg.aprs_host
                                    .retain(|c| !c.is_whitespace() && !c.is_ascii_control());
                            }
                            ui.label("Port:");
                            let port_resp = ui.add(
                                egui::TextEdit::singleline(&mut self.aprs_port_input)
                                    .desired_width(54.0)
                                    .hint_text("14580"),
                            );
                            if port_resp.changed() {
                                match self.aprs_port_input.trim().parse::<u16>() {
                                    Ok(p) if p > 0 => {
                                        cfg.aprs_port = p;
                                        self.aprs_port_err = None;
                                    }
                                    _ => self.aprs_port_err = Some("1..65535".to_owned()),
                                }
                            }
                            if let Some(err) = &self.aprs_port_err {
                                ui.label(
                                    RichText::new(err)
                                        .size(10.5)
                                        .color(Color32::from_rgb(255, 130, 120)),
                                );
                            }
                        });
                        if cfg.aprs_igate_enabled || aprs_pass_status.1 {
                            // Reported by the daemon: its environment, not this GUI's, holds the passcode.
                            let (txt, problem) = aprs_pass_status;
                            ui.label(
                                RichText::new(format!(
                                    "APRS-IS passcode: {txt} (never stored in config.toml or logs)"
                                ))
                                .size(10.5)
                                .color(if problem {
                                    Color32::from_rgb(245, 200, 100)
                                } else {
                                    Color32::from_rgb(155, 180, 205)
                                }),
                            );
                        }
                        if cfg.pskreporter_ohfd_enabled && !cfg.pskreporter_enabled {
                            ui.label(
                                RichText::new("PSKReporter OHFD requires 'Enable PSKReporter Spotting' above to be checked too.")
                                    .size(10.5)
                                    .color(Color32::from_rgb(245, 200, 100)),
                            );
                        }
                        if let Some((active, aprs_n, sh_n, psk_n, last_err)) = &igate_status_snap {
                            let txt = if *active {
                                format!("Running: APRS {aprs_n} · SondeHub {sh_n} · PSK {psk_n} (Save & Restart after edits)")
                            } else {
                                "Stopped (Save & Restart after enabling sinks)".to_owned()
                            };
                            ui.label(
                                RichText::new(txt)
                                    .monospace()
                                    .size(10.0)
                                    .color(Color32::from_rgb(155, 180, 205)),
                            );
                            if let Some(err) = last_err {
                                ui.label(
                                    RichText::new(format!("iGate: {err}"))
                                        .size(10.5)
                                        .color(Color32::from_rgb(245, 180, 100)),
                                );
                            }
                        }
                    });
                    ui.end_row();

                    ui.label("Auto-Join Talkgroups:");
                    ui.vertical(|ui| {
                        let resp = ui
                            .add(
                                egui::TextEdit::singleline(&mut self.default_talkgroups_input)
                                    .desired_width(260.0)
                                    .hint_text("#PNWNET, #ARES (comma-separated, optional)"),
                            )
                            .on_hover_text(
                                "Talkgroups passed as --talkgroup when starting the managed ohf-modemd daemon (up to 8).",
                            );
                        if resp.changed() || self.default_talkgroups_err.is_some() {
                            match ohf_app::config::parse_default_talkgroups_input(
                                &self.default_talkgroups_input,
                            ) {
                                Ok(groups) => {
                                    cfg.default_talkgroups = groups;
                                    self.default_talkgroups_err = None;
                                }
                                Err(e) => self.default_talkgroups_err = Some(e),
                            }
                        }
                        if let Some(err) = &self.default_talkgroups_err {
                            ui.label(
                                RichText::new(err)
                                    .small()
                                    .color(Color32::from_rgb(255, 130, 120)),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label("Coordinated CAT QSY:");
                    ui.vertical(|ui| {
                        let same_resp = ui.checkbox(
                            &mut cfg.qsy_auto_same_band,
                            "Auto-accept clean same-band QSY (<= 25 kHz)",
                        );
                        if same_resp.changed() {
                            let bands = self.pending_qsy_cfg_push.take().and_then(|(_, b)| b);
                            self.pending_qsy_cfg_push = Some((Some(cfg.qsy_auto_same_band), bands));
                        }
                        same_resp.on_hover_text(
                            "Automatically accept peer QSY_REQ moves within 25 kHz on the same band when CAT is live and no bandplan advisory applies.",
                        );
                        ui.horizontal(|ui| {
                            ui.label("Auto-QSY Antenna Bands:");
                            let resp = ui
                                .add(
                                    egui::TextEdit::singleline(&mut self.qsy_auto_bands_input)
                                        .desired_width(180.0)
                                        .hint_text("e.g. 40m, 20m (blank = always confirm)"),
                                )
                                .on_hover_text(
                                    "Pre-configured antenna/ATU band whitelist allowed to auto-accept cross-band QSY requests without prompting.",
                                );
                            if resp.changed() || self.qsy_auto_bands_err.is_some() {
                                match ohf_app::config::parse_auto_bands_input(
                                    &self.qsy_auto_bands_input,
                                ) {
                                    Ok(bands) => {
                                        if resp.changed() && cfg.qsy_auto_bands != bands {
                                            let same =
                                                self.pending_qsy_cfg_push.take().and_then(|(a, _)| a);
                                            self.pending_qsy_cfg_push =
                                                Some((same, Some(bands.clone())));
                                        }
                                        cfg.qsy_auto_bands = bands;
                                        self.qsy_auto_bands_err = None;
                                    }
                                    Err(e) => self.qsy_auto_bands_err = Some(e),
                                }
                            }
                        });
                        if let Some(err) = &self.qsy_auto_bands_err {
                            ui.label(
                                RichText::new(err)
                                    .small()
                                    .color(Color32::from_rgb(255, 130, 120)),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label("Bandplan Profile:");
                    ui.vertical(|ui| {
                        ui.horizontal_wrapped(|ui| {
                            let sel_text = format!(
                                "{} [{}]",
                                active_bp.profile.name,
                                active_bp.source.badge()
                            );
                            egui::ComboBox::from_id_salt("bandplan_profile_pick")
                                .width(270.0)
                                .selected_text(sel_text)
                                .show_ui(ui, |ui| {
                                    for (id, name, src, _auth, rev, id_s, wide_bw) in &profile_list {
                                        let is_sel = *id == cfg.bandplan_profile_id;
                                        let row = format!(
                                            "{name}  [{}]  ({id}, {:.1}k, ID {}m)",
                                            src.badge(),
                                            *wide_bw as f64 / 1000.0,
                                            id_s / 60
                                        );
                                        if ui
                                            .selectable_label(is_sel, row)
                                            .on_hover_text(format!("Revision {rev}"))
                                            .clicked()
                                        {
                                            cfg.bandplan_profile_id = id.clone();
                                            live_profile_select = Some(id.clone());
                                        }
                                    }
                                });
                            if ui
                                .add_enabled(
                                    !matches!(sync_state, ProfileSyncState::Checking),
                                    egui::Button::new("Check Verified Profiles").small(),
                                )
                                .on_hover_text(
                                    "Fetch curated country/regional bandplan profiles from NT7S/open-hf-2800 (main branch over HTTPS; SHA-256 checked against manifest.json for download integrity)",
                                )
                                .clicked()
                            {
                                sync_profiles_clicked = true;
                            }
                            if ui
                                .small_button("Import (.toml)…")
                                .on_hover_text("Validate and import a local .toml bandplan profile into your custom profiles folder")
                                .clicked()
                            {
                                import_profile_clicked = true;
                            }
                            if ui
                                .small_button("Duplicate & Customize…")
                                .on_hover_text("Clone the active profile into your custom folder and edit its calling presets")
                                .clicked()
                            {
                                open_customizer_for = Some(active_bp.profile.clone());
                            }
                            if ui
                                .small_button("Reload")
                                .on_hover_text(format!("Reload profiles from disk ({custom_dir_hint})"))
                                .clicked()
                            {
                                reload_profiles_clicked = true;
                            }
                        });

                        ui.label(
                            RichText::new(format!(
                                "{} · rev {} · wide {:.1} kHz · ID every {} min",
                                active_bp.profile.authority,
                                active_bp.profile.revision,
                                active_bp.profile.rules.wide_max_bw_hz as f64 / 1000.0,
                                active_bp.profile.rules.id_interval_sec / 60
                            ))
                            .size(11.0)
                            .color(Color32::from_rgb(155, 185, 210)),
                        );

                        if let Some((sug_id, sug_name)) = &suggested_bp {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "Callsign {} matches {sug_name} ({sug_id})",
                                        cfg.callsign.trim()
                                    ))
                                    .size(11.5)
                                    .color(Color32::from_rgb(255, 222, 130)),
                                );
                                if ui.small_button(format!("Switch to {sug_id}")).clicked() {
                                    cfg.bandplan_profile_id = sug_id.clone();
                                    live_profile_select = Some(sug_id.clone());
                                }
                            });
                        }

                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .checkbox(
                                    &mut cfg.enforce_bandplan,
                                    "Enforce bandplan bandwidth limits (strict)",
                                )
                                .on_hover_text(
                                    "When unchecked (default), voluntary bandplan limits (e.g. RSGB 80m ≤500 Hz) \
                                     show a non-blocking coaching alert with a 1-click Switch to Narrow button. \
                                     When checked, they hard-block wide TX just like statutory legal limits.",
                                )
                                .changed()
                            {
                                live_enforce_bandplan = Some(cfg.enforce_bandplan);
                            }
                            ui.checkbox(
                                &mut cfg.auto_narrow_on_preset,
                                "Auto-switch Wide/Narrow on presets",
                            )
                            .on_hover_text(
                                "Automatically switch session mode to Wide or 500 Hz Narrow+OHFD when picking a calling preset (never overrides a permanent Setup / --narrow-only lock).",
                            );
                        });

                        let sync_msg = sync_state.summary();
                        if !sync_msg.is_empty() {
                            let col = match &sync_state {
                                ProfileSyncState::Error(_) => Color32::from_rgb(255, 145, 130),
                                ProfileSyncState::Updated { .. } => Color32::from_rgb(125, 240, 170),
                                _ => Color32::from_rgb(155, 200, 235),
                            };
                            ui.label(RichText::new(sync_msg).size(11.0).color(col));
                        }
                    });
                    ui.end_row();
                });
            });

            ui.add_space(6.0);

            // STEP 2: Audio Interfaces
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("2. Audio transport & drive").strong());
                    if cfg.ptt_kind != PttKind::TciAudio {
                    if ui
                        .add_enabled(!devices_probing, egui::Button::new("Refresh Devices").small())
                        .clicked()
                    {
                        refresh_clicked = true;
                    }
                    if devices_probing {
                        ui.label(
                            RichText::new("Probing audio & serial devices...")
                                .size(11.0)
                                .color(Color32::from_rgb(155, 200, 235)),
                        );
                    } else if let Some(err) = &device_probe_error {
                        ui.label(
                            RichText::new(err)
                                .size(11.0)
                                .color(Color32::from_rgb(255, 145, 130)),
                        );
                    } else if audio_in_list.is_empty() && audio_out_list.is_empty() {
                        ui.label(
                            RichText::new("No devices detected — click Refresh Devices, or type a device name below")
                                .size(11.0)
                                .color(Color32::from_rgb(245, 200, 100)),
                        );
                    }
                    }
                });
                egui::Grid::new("setup_step2").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                    if cfg.ptt_kind == PttKind::TciAudio {
                        ui.label("Audio transport:");
                        ui.label(format!("TCI {}:{} / receiver {} — 48 kHz RX + TX", cfg.tci_host, cfg.tci_port, cfg.tci_receiver));
                        ui.end_row();
                    } else {
                    ui.label("RX Audio Input:");
                    audio_device_picker(ui, "ain_pick", &mut cfg.audio_in, &audio_in_list, devices_probing);
                    ui.end_row();

                    ui.label("TX Audio Output:");
                    ui.vertical(|ui| {
                        audio_device_picker(ui, "aout_pick", &mut cfg.audio_out, &audio_out_list, devices_probing);
                        ui.label(RichText::new("Missing DAX TX? Enable the SDR application's TX audio endpoint, then refresh devices. RX and TX may use different device names.")
                            .size(11.0).color(Color32::GRAY));
                    });
                    ui.end_row();

                    }
                    let gain_lbl = match active_band.as_deref() {
                        Some(b) => format!("Digital TX Gain ({b}, remembered per band):"),
                        None => "Digital TX Gain (keep OS mixer ~100%, set power at rig):".to_owned(),
                    };
                    ui.label(gain_lbl);
                    let (gain_resp, gain_changed, gain_force) = tx_gain_slider(ui, &mut cfg.tx_gain);
                    if gain_changed || gain_resp.drag_stopped() {
                        cfg.set_tx_gain_for_band(active_band.as_deref(), cfg.tx_gain);
                        live_gain_update = Some((cfg.tx_gain, gain_force || gain_resp.drag_stopped()));
                    }
                    ui.end_row();
                });
                ui.collapsing("Advanced channel access", |ui| {
                    egui::Grid::new("setup_channel_access").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                    ui.label("BUSY Sensitivity:");
                    ui.horizontal(|ui| {
                        let low = cfg.busy_sensitivity.eq_ignore_ascii_case("low");
                        if ui.selectable_label(!low, "Normal").clicked() && low {
                            cfg.busy_sensitivity = "normal".into();
                            live_busy_update = true;
                        }
                        if ui
                            .selectable_label(low, "Low")
                            .on_hover_text(
                                "Raises the BUSY wideband/tonal/peak thresholds by 3 dB and needs 7 of 9 hops, \
                                 so band-noise swells are less likely to hold TX. Real signals still read busy.",
                            )
                            .clicked()
                            && !low
                        {
                            cfg.busy_sensitivity = "low".into();
                            live_busy_update = true;
                        }
                        ui.label("Extra offset (dB):");
                        let offset_resp = ui
                            .add(egui::DragValue::new(&mut cfg.busy_threshold_offset_db).speed(0.5).range(-6.0..=12.0))
                            .on_hover_text("Advanced: added to the preset's thresholds.");
                        // Apply when the drag ends or the typed value is committed (Enter / leaving the field),
                        // not on every keystroke (fix11 review).
                        if offset_resp.drag_stopped() || offset_resp.lost_focus() {
                            live_busy_update = true;
                        }
                        if let Some((run_preset, run_extra)) = &running_busy {
                            let shown = cfg.busy_sensitivity.trim().to_ascii_lowercase();
                            if shown != *run_preset || (cfg.busy_threshold_offset_db - run_extra).abs() > 0.05 {
                                ui.label(
                                    RichText::new(format!(
                                        "Running modem: {} ({:+.1} dB). Not applied yet; applies when you release the control.",
                                        run_preset, run_extra
                                    ))
                                    .color(Color32::from_rgb(245, 200, 100)),
                                );
                            }
                        } else if have_link_status {
                            ui.label(
                                RichText::new("This modem doesn't report its BUSY settings; changes apply on restart.")
                                    .color(Color32::from_rgb(245, 200, 100)),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label("Auto-expire pending TX (seconds):");
                    ui.horizontal(|ui| {
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut self.tx_expire_input)
                                .desired_width(70.0)
                                .hint_text("never"),
                        );
                        if resp.changed() || self.tx_expire_err.is_some() {
                            match ohf_app::config::parse_tx_expire_input(&self.tx_expire_input) {
                                Ok(v) => {
                                    cfg.tx_expire_sec = v;
                                    self.tx_expire_err = None;
                                }
                                Err(e) => self.tx_expire_err = Some(e),
                            }
                        }
                        if (resp.lost_focus() || resp.drag_stopped())
                            && self.tx_expire_err.is_none()
                            && expire_setting_differs(cfg.effective_tx_expire_sec(), running_tx_expire)
                            && is_connected
                        {
                            live_expire_update = Some(cfg.tx_expire_sec);
                        }
                        if let Some(running) = running_tx_expire {
                            if self.tx_expire_err.is_none() && expire_setting_differs(cfg.effective_tx_expire_sec(), Some(running)) {
                                let shown = match running {
                                    Some(v) => format!("{v:.0} s"),
                                    None => "never".to_string(),
                                };
                                ui.label(
                                    RichText::new(format!("Running modem: {shown}. Not applied yet; press Enter or leave the field."))
                                        .color(Color32::from_rgb(245, 200, 100)),
                                );
                            }
                        }
                        if let Some(err) = &self.tx_expire_err {
                            ui.label(RichText::new(err).color(Color32::from_rgb(255, 120, 110)));
                        } else if cfg.effective_tx_expire_sec().is_none() {
                            ui.label(
                                "Blank = never expire: a waiting message stays queued until the channel clears \
                                 (use Cancel / TX Hold to drop it).",
                            );
                        } else {
                            ui.label("A message held by BUSY or TX Hold is dropped after this long. Blank or 0 = never.");
                        }
                    });
                    ui.end_row();

                    });
                });
            });

            ui.add_space(6.0);

            // STEP 3: CAT & PTT
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label(RichText::new("3. Radio connection (CAT / PTT / TCI)").strong());
                egui::Grid::new("setup_step3").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                    ui.label("PTT Driver:");
                    egui::ComboBox::from_id_salt("ptt_kind")
                        .width(230.0)
                        .selected_text(cfg.ptt_kind.label())
                        .show_ui(ui, |ui| {
                            for k in [
                                PttKind::Vox,
                                PttKind::TciAudio,
                                PttKind::Tci,
                                PttKind::Flrig,
                                PttKind::Rigctld,
                                PttKind::Civ,
                                PttKind::Kenwood,
                                PttKind::Rts,
                                PttKind::Dtr,
                            ] {
                                ui.selectable_value(&mut cfg.ptt_kind, k, k.label());
                            }
                        });
                    ui.end_row();

                    match cfg.ptt_kind {
                        PttKind::Tci | PttKind::TciAudio => {
                            ui.label("TCI Host / Port:");
                            ui.horizontal(|ui| {
                                ui.add(egui::TextEdit::singleline(&mut cfg.tci_host).desired_width(130.0));
                                ui.add(egui::DragValue::new(&mut cfg.tci_port).range(1..=65535));
                            });
                            ui.end_row();
                            ui.label("TCI Receiver:");
                            ui.add(egui::DragValue::new(&mut cfg.tci_receiver).range(0..=1));
                            ui.end_row();
                            ui.label("Audio routing:");
                            ui.label(if cfg.ptt_kind == PttKind::TciAudio {
                                "RX and TX stream over TCI at 48 kHz. No DAX or audio devices required."
                            } else { "Select RX/TX audio devices above. TCI control uses separate audio." });
                            ui.end_row();
                        }
                        PttKind::Flrig => {
                            ui.label("FLRIG Host / Port:");
                            ui.horizontal(|ui| {
                                ui.add(egui::TextEdit::singleline(&mut cfg.flrig_host).desired_width(130.0));
                                ui.add(egui::DragValue::new(&mut cfg.flrig_port));
                            });
                            ui.end_row();
                        }
                        PttKind::Rigctld => {
                            let bundled = bundled_rigctld();
                            ui.label("rigctld:");
                            ui.horizontal(|ui| {
                                let resp = ui.add_enabled(
                                    bundled.is_some(),
                                    egui::Checkbox::new(&mut cfg.rigctld_managed, "Start rigctld for me"),
                                );
                                if bundled.is_none() {
                                    resp.on_disabled_hover_text(
                                        "No hamlib/rigctld next to ohf-gui and none on PATH. Run your own rigctld and enter its port below.",
                                    );
                                } else {
                                    resp.on_hover_text(
                                        "The modem starts Hamlib rigctld with the model and rig path below, restarts it if it \
                                         dies, and stops it when the modem stops. Off = use a rigctld you run yourself \
                                         (WSJT-X, a script, a service).",
                                    );
                                }
                            });
                            ui.end_row();

                            let managed = cfg.rigctld_managed && bundled.is_some();
                            if managed {
                                ui.label("Radio preset:");
                                egui::ComboBox::from_id_salt("rigctld_preset")
                                    .selected_text(
                                        ohf_app::config::RIGCTLD_PRESETS
                                            .iter()
                                            .find(|p| {
                                                p.model == cfg.rigctld_model
                                                    && p.rig_path == cfg.rigctld_rig_path.trim()
                                                    && p.serial_speed == cfg.rigctld_serial_speed
                                            })
                                            .map(|p| p.label)
                                            .unwrap_or("Custom"),
                                    )
                                    .show_ui(ui, |ui| {
                                        for p in ohf_app::config::RIGCTLD_PRESETS {
                                            if ui.selectable_label(false, p.label).clicked() {
                                                cfg.rigctld_model = p.model;
                                                cfg.rigctld_rig_path = p.rig_path.into();
                                                cfg.rigctld_serial_speed = p.serial_speed;
                                            }
                                        }
                                    });
                                ui.end_row();

                                ui.label("Hamlib Model / Rig Path / Baud:");
                                ui.horizontal(|ui| {
                                    ui.add(egui::DragValue::new(&mut cfg.rigctld_model).range(1..=99999))
                                        .on_hover_text("Hamlib model number (rigctl -l lists them). 2036 = FlexRadio SmartSDR.");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut cfg.rigctld_rig_path)
                                            .desired_width(130.0)
                                            .hint_text("COM3 or 127.0.0.1:60000"),
                                    );
                                    ui.add(egui::DragValue::new(&mut cfg.rigctld_serial_speed).range(0..=460800))
                                        .on_hover_text("Serial baud rate; 0 = Hamlib default. Ignored for TCP rigs.");
                                });
                                ui.end_row();
                                if cfg.rigctld_model == 1 || cfg.rigctld_model == 6 {
                                    ui.label("");
                                    ui.label(
                                        RichText::new("Model 1/6 is Hamlib's Dummy rig, not a radio.")
                                            .color(Color32::from_rgb(255, 150, 90)),
                                    );
                                    ui.end_row();
                                }
                                ui.label("rigctld Listen Port:");
                                ui.add(egui::DragValue::new(&mut cfg.rigctld_port));
                                ui.end_row();
                            } else {
                                ui.label("rigctld Host / Port:");
                                ui.horizontal(|ui| {
                                    ui.add(egui::TextEdit::singleline(&mut cfg.rigctld_host).desired_width(130.0));
                                    ui.add(egui::DragValue::new(&mut cfg.rigctld_port));
                                });
                                ui.end_row();
                            }
                        }
                        PttKind::Civ => {
                            ui.label("CI-V Port / Baud / Addr:");
                            ui.horizontal(|ui| {
                                ui.add(egui::TextEdit::singleline(&mut cfg.civ_port).desired_width(130.0));
                                if !serial_list.is_empty() {
                                    egui::ComboBox::from_id_salt("civ_pick")
                                        .selected_text("Detected...")
                                        .show_ui(ui, |ui| {
                                            for p in &serial_list {
                                                if ui
                                                    .selectable_label(false, format!("{} ({})", p.port, p.description))
                                                    .clicked()
                                                {
                                                    cfg.civ_port = p.port.clone();
                                                }
                                            }
                                        });
                                }
                                ui.add(egui::DragValue::new(&mut cfg.civ_baud));
                                ui.add(egui::TextEdit::singleline(&mut cfg.civ_addr).desired_width(54.0));
                            });
                            ui.end_row();
                        }
                        PttKind::Kenwood => {
                            ui.label("CAT Port / Baud:");
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut cfg.kenwood_port)
                                        .desired_width(130.0)
                                        .hint_text(if cfg!(windows) { "COM5" } else { "/dev/ttyUSB0" }),
                                );
                                if !serial_list.is_empty() {
                                    egui::ComboBox::from_id_salt("kw_cat_pick")
                                        .selected_text("Detected...")
                                        .show_ui(ui, |ui| {
                                            for p in &serial_list {
                                                if ui
                                                    .selectable_label(false, format!("{} ({})", p.port, p.description))
                                                    .clicked()
                                                {
                                                    cfg.kenwood_port = p.port.clone();
                                                }
                                            }
                                        });
                                }
                                ui.add(egui::DragValue::new(&mut cfg.kenwood_baud));
                            });
                            ui.end_row();

                            ui.label("PTT Method / Separate Port:");
                            ui.horizontal(|ui| {
                                let mode_lbl = match cfg.kenwood_ptt_mode.as_str() {
                                    "rts" => "Serial RTS",
                                    "dtr" => "Serial DTR",
                                    _ => "CAT (TX;/RX;)",
                                };
                                egui::ComboBox::from_id_salt("kw_ptt_mode")
                                    .width(120.0)
                                    .selected_text(mode_lbl)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut cfg.kenwood_ptt_mode, "cat".into(), "CAT (TX;/RX;)");
                                        ui.selectable_value(&mut cfg.kenwood_ptt_mode, "rts".into(), "Serial RTS");
                                        ui.selectable_value(&mut cfg.kenwood_ptt_mode, "dtr".into(), "Serial DTR");
                                    });
                                if cfg.kenwood_ptt_mode == "rts" || cfg.kenwood_ptt_mode == "dtr" {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut cfg.kenwood_ptt_port)
                                            .desired_width(130.0)
                                            .hint_text("Same as CAT, or COMx"),
                                    );
                                    if !serial_list.is_empty() {
                                        egui::ComboBox::from_id_salt("kw_ptt_pick")
                                            .selected_text("Detected...")
                                            .show_ui(ui, |ui| {
                                                for p in &serial_list {
                                                    if ui
                                                        .selectable_label(false, format!("{} ({})", p.port, p.description))
                                                        .clicked()
                                                    {
                                                        cfg.kenwood_ptt_port = p.port.clone();
                                                    }
                                                }
                                            });
                                    }
                                }
                            });
                            ui.end_row();
                        }
                        PttKind::Rts | PttKind::Dtr => {
                            ui.label("Serial Port:");
                            ui.horizontal(|ui| {
                                ui.add(egui::TextEdit::singleline(&mut cfg.serial_port).desired_width(160.0));
                                if !serial_list.is_empty() {
                                    egui::ComboBox::from_id_salt("ser_pick")
                                        .selected_text("Detected...")
                                        .show_ui(ui, |ui| {
                                            for p in &serial_list {
                                                if ui
                                                    .selectable_label(false, format!("{} ({})", p.port, p.description))
                                                    .clicked()
                                                {
                                                    cfg.serial_port = p.port.clone();
                                                }
                                            }
                                        });
                                }
                            });
                            ui.end_row();
                        }
                        PttKind::Vox => {}
                    }
                });
            });

            let busy_fields = (cfg.busy_sensitivity.clone(), cfg.busy_threshold_offset_db);
            drop(st);
            if let Some((g, force)) = live_gain_update.take() {
                self.push_live_tx_gain(g, is_connected, force);
            }
            // fix11: BUSY sensitivity / offset and pending-TX auto-expire go to the running daemon right away.
            if live_busy_update {
                self.ctrl.set_busy_settings_live(busy_fields.0, busy_fields.1);
            }
            if let Some(expire) = live_expire_update {
                self.ctrl.set_tx_expire_live(expire);
            }
            if let Some((same, bands)) = self.pending_qsy_cfg_push.take() {
                self.ctrl.set_qsy_config_live(same, bands);
            }
            if let Some((en, hz)) = self.pending_ohfd_cfg_push.take() {
                self.ctrl.set_ohfd_config_live(en, hz, None);
            }
            if open_deep_snr_clicked {
                self.tab = ActiveTab::DeepSnr;
            }
            if refresh_clicked {
                self.ctrl.refresh_devices();
            }
            if let Some(en) = live_narrow_slots {
                self.ctrl.set_narrow_slots_live(en);
            }
            if let Some(en) = live_monitor {
                self.ctrl.set_monitor_dgrams_live(en);
            }
            if let Some(en) = live_cw_id {
                self.ctrl.set_cw_id_live(en);
            }
            if let Some(en) = live_narrow_only_setup {
                self.ctrl.set_narrow_only_setup(en);
            }
            if let Some(pid) = live_profile_select {
                let _ = self.ctrl.set_bandplan_profile(&pid);
            }
            if let Some(enf) = live_enforce_bandplan {
                self.ctrl.set_enforce_bandplan(enf);
            }
            if sync_profiles_clicked {
                self.ctrl.check_verified_profiles();
            }
            if reload_profiles_clicked {
                self.ctrl.reload_bandplan_profiles();
            }
            if import_profile_clicked {
                let ctrl_c = Arc::clone(&self.ctrl);
                let out_slot = Arc::clone(&self.profile_import_result);
                let ctx_c = ui.ctx().clone();
                std::thread::spawn(move || {
                    if let Some(src) = rfd::FileDialog::new()
                        .set_title("Import Bandplan Profile (.toml)")
                        .add_filter("TOML Bandplan Profile", &["toml"])
                        .pick_file()
                    {
                        let outcome = match ctrl_c.import_profile_file(&src, false) {
                            Ok((p, dest)) => ProfileImportOutcome::Imported(format!(
                                "Imported {} ({}) -> {}",
                                p.name,
                                p.id,
                                dest.display()
                            )),
                            Err(BandplanError::AlreadyExists(id)) => {
                                ProfileImportOutcome::ConfirmOverwrite { id, src }
                            }
                            Err(e) => ProfileImportOutcome::Error(e.to_string()),
                        };
                        if let Ok(mut s) = out_slot.lock() {
                            *s = Some(outcome);
                        }
                        ctx_c.request_repaint();
                    }
                });
            }
            if let Some(draft) = open_customizer_for {
                let base_id = draft.id.clone();
                let new_id = if base_id.ends_with("-custom") {
                    base_id
                } else {
                    format!("{base_id}-custom")
                };
                self.profile_edit_id = new_id;
                self.profile_edit_name = format!("{} (Custom)", draft.name);
                self.profile_edit_new_band = draft
                    .bands
                    .first()
                    .map(|b| b.band.clone())
                    .unwrap_or_else(|| "80m".into());
                self.profile_edit_new_label.clear();
                self.profile_edit_new_mhz.clear();
                self.profile_edit_new_note.clear();
                self.profile_edit_new_narrow = false;
                self.profile_edit_feedback = None;
                self.profile_edit_draft = Some(draft);
                self.show_profile_modal = true;
            }
            ui.add_space(8.0);

            // APPLY / START MODEM BUTTON (right after Steps 1-3 so Step 4 tests live hardware!)
            ui.horizontal(|ui| {
                let lifecycle_busy = self.ctrl.is_lifecycle_busy();
                let setup_valid = self.tx_expire_err.is_none()
                    && self.default_talkgroups_err.is_none()
                    && self.qsy_auto_bands_err.is_none()
                    && self.aprs_port_err.is_none();
                let start_label = if lifecycle_busy {
                    "Starting / Stopping Modem..."
                } else {
                    "Save & Start / Restart Modem"
                };
                if ui
                    .add_enabled(
                        setup_valid && !lifecycle_busy,
                        egui::Button::new(RichText::new(start_label).strong().size(13.0)),
                    )
                    .on_disabled_hover_text(if lifecycle_busy {
                        "Modem start/stop transition is already in progress."
                    } else {
                        "Fix highlighted validation errors in Setup before saving."
                    })
                    .clicked()
                {
                    {
                        let mut st = self.ctrl.state.lock().unwrap();
                        st.config.first_run_complete = true;
                    }
                    self.ctrl.save_config();
                    let c = Arc::clone(&self.ctrl);
                    std::thread::spawn(move || c.start_or_connect());
                }
                if ui
                    .add_enabled(setup_valid, egui::Button::new("Save Only"))
                    .on_disabled_hover_text("Fix highlighted validation errors in Setup before saving.")
                    .clicked()
                {
                    self.ctrl.save_config();
                }
                match &conn_state {
                    ConnectionState::Connected { .. } => {
                        if let Some((text, color)) = cat_problem(cat_status.as_ref()) {
                            ui.label(RichText::new(format!("Modem live · {text}")).strong().color(color))
                                .on_hover_text(cat_problem_help(cat_status.as_ref()));
                        } else if let Some(f) = dial_hz {
                            ui.label(
                                RichText::new(format!("Modem live · CAT {:.4} MHz", f / 1e6))
                                    .monospace()
                                    .color(Color32::from_rgb(125, 240, 170)),
                            );
                        } else {
                            ui.label(
                                RichText::new("Modem live")
                                    .color(Color32::from_rgb(125, 240, 170)),
                            );
                        }
                    }
                    ConnectionState::Connecting => {
                        ui.label(
                            RichText::new("Starting modem...")
                                .color(Color32::from_rgb(245, 210, 110)),
                        );
                    }
                    ConnectionState::Error(msg) => {
                        ui.label(
                            RichText::new(format!("Start failed: {msg}"))
                                .color(Color32::from_rgb(255, 130, 120)),
                        );
                        if ui.small_button("Show Logs").clicked() {
                            self.show_logs_drawer = true;
                        }
                    }
                    ConnectionState::Disconnected => {
                        ui.label(
                            RichText::new("Click Save & Start Modem to apply settings before testing PTT")
                                .color(Color32::from_rgb(245, 200, 100)),
                        );
                    }
                }
            });

            ui.add_space(8.0);

            // STEP 4: Calibration & Live Hardware Verification
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label(RichText::new("4. Hardware Verification & Zero-ALC Calibration").strong());
                ui.label("Set rig to USB-DATA, 2.8-3.0 kHz filter, NB/NR/COMP OFF, AGC-Slow. Transmit into a dummy load and adjust Digital TX Gain / USB MOD for 0-1 bar ALC.");
                ui.add_space(4.0);

                // Live Digital TX Gain slider right inside Step 4 so the operator can tune ALC smoothly while transmitting.
                let mut step4_gain_update: Option<(f32, bool)> = None;
                let mut save_gain_clicked = false;
                ui.horizontal_wrapped(|ui| {
                    let active_band = self.ctrl.active_band_key();
                    let live_lbl = match active_band.as_deref() {
                        Some(b) => format!("Live Digital TX Gain ({b}):"),
                        None => "Live Digital TX Gain:".to_owned(),
                    };
                    ui.label(RichText::new(live_lbl).strong());
                    let mut cur_gain = self.ctrl.state.lock().unwrap().config.tx_gain;
                    let (resp, gain_changed, gain_force) = tx_gain_slider(ui, &mut cur_gain);
                    if gain_changed || resp.drag_stopped() {
                        self.ctrl
                            .state
                            .lock()
                            .unwrap()
                            .config
                            .set_tx_gain_for_band(active_band.as_deref(), cur_gain);
                        step4_gain_update = Some((cur_gain, gain_force || resp.drag_stopped()));
                    }
                    if ui
                        .small_button("Save Gain")
                        .on_hover_text("Persist the current Digital TX Gain for this band to client.toml without restarting the modem")
                        .clicked()
                    {
                        save_gain_clicked = true;
                    }
                    if let Some(g_live) = live_tx_gain {
                        ui.label(
                            RichText::new(format!("(daemon live: {:.2})", g_live))
                                .monospace()
                                .size(11.0)
                                .color(Color32::from_rgb(135, 195, 165)),
                        );
                    }
                });
                if let Some((g, force)) = step4_gain_update {
                    self.push_live_tx_gain(g, is_connected, force);
                }
                if save_gain_clicked {
                    let saved = self.ctrl.save_active_band_tx_gain();
                    let msg = match saved {
                        Some((b, g)) => format!("Saved Digital TX Gain {g:.2} for {b} to config."),
                        None => "Saved Digital TX Gain to config.".to_owned(),
                    };
                    self.ctrl.state.lock().unwrap().set_last_notice(msg);
                }

                ui.add_space(4.0);
                let can_cal_start = is_connected && !tx_hold && !unattended;
                let disabled_tip = if !is_connected {
                    "Click 'Save & Start / Restart Modem' above first"
                } else if unattended {
                    "TX calibration is disabled in --unattended mode"
                } else {
                    "Turn TX Hold OFF in the top bar before calibrating"
                };

                // Waveform picker (G4/N1 OFDM with real PAPR vs clean 1500 Hz tone)
                ui.horizontal_wrapped(|ui| {
                    ui.label("Calibration signal:");
                    let ofdm_lbl = if narrow_only { "N1 Narrow OFDM" } else { "G4 OFDM (real PAPR)" };
                    ui.add_enabled_ui(!calibrating_tx, |ui| {
                        ui.radio_value(&mut self.cal_mode, CalibrateMode::BurstG4, ofdm_lbl);
                        ui.radio_value(&mut self.cal_mode, CalibrateMode::Tone, "1500 Hz Tone");
                    });
                });

                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(can_cal_start && !calibrating_tx, egui::Button::new("Test PTT (0.5 s)"))
                        .on_disabled_hover_text(disabled_tip)
                        .clicked()
                    {
                        self.ctrl.ptt_test(500);
                    }

                    // Momentary click-and-hold calibration TX button (K5CG request)
                    let hold_lbl = if self.cal_hold_active {
                        RichText::new("📡 CALIBRATING — RELEASE TO STOP").strong().color(Color32::WHITE)
                    } else {
                        RichText::new("Hold to Calibrate TX").strong()
                    };
                    let mut hold_btn = egui::Button::new(hold_lbl).sense(egui::Sense::click_and_drag());
                    if self.cal_hold_active {
                        hold_btn = hold_btn.fill(Color32::from_rgb(190, 42, 42));
                    }
                    let hold_enabled = can_cal_start && (!calibrating_tx || self.cal_hold_active);
                    let hold_resp = ui
                        .add_enabled(hold_enabled, hold_btn)
                        .on_hover_text("Press and hold mouse button to transmit continuously; release to drop PTT immediately (15 s watchdog limit).")
                        .on_disabled_hover_text(disabled_tip);
                    let pointer_down = ui.ctx().input(|i| i.pointer.primary_down());
                    let held_now = hold_enabled && hold_resp.is_pointer_button_down_on() && pointer_down;
                    if held_now && !self.cal_hold_active {
                        self.cal_hold_active = true;
                        self.cal_started_at = Some(std::time::Instant::now());
                        self.ctrl.calibrate_tx_with_duration(self.cal_mode, 15.0);
                    } else if !held_now && self.cal_hold_active {
                        self.cal_hold_active = false;
                        self.cal_started_at = None;
                        self.ctrl.stop_calibrate_tx();
                    }

                    // Toggle Start / Stop calibration TX button (hands-free so operator can drag the Live TX Gain slider)
                    let rem_sec = self
                        .cal_started_at
                        .map(|t| (15.0_f32 - t.elapsed().as_secs_f32()).max(0.0))
                        .unwrap_or(15.0);
                    if calibrating_tx && !self.cal_hold_active {
                        let stop_btn = egui::Button::new(
                            RichText::new(format!("■ STOP CALIBRATION TX ({:.0}s)", rem_sec.ceil()))
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(Color32::from_rgb(195, 38, 38));
                        if ui
                            .add(stop_btn)
                            .on_hover_text("Immediately stops calibration TX and drops PTT (or press Esc).")
                            .clicked()
                        {
                            self.cal_started_at = None;
                            self.ctrl.stop_calibrate_tx();
                        }
                    } else if ui
                        .add_enabled(
                            can_cal_start && !self.cal_hold_active,
                            egui::Button::new("Start Calibration TX (15s)"),
                        )
                        .on_hover_text(
                            "Click once to transmit continuously for up to 15 s (PttWatchdog limit) while you drag Live Digital TX Gain. Click STOP or press Esc anytime.",
                        )
                        .on_disabled_hover_text(disabled_tip)
                        .clicked()
                    {
                        self.cal_started_at = Some(std::time::Instant::now());
                        self.ctrl.calibrate_tx_with_duration(self.cal_mode, 15.0);
                    }

                    if calibrating_tx {
                        ui.label(
                            RichText::new("TX LIVE · Esc to stop")
                                .strong()
                                .color(Color32::from_rgb(255, 115, 95)),
                        );
                    }

                    if let Some(tc) = &tx_check {
                        ui.label(
                            RichText::new(format!(
                                "Peer tx_check: {} (best EVM: {:?})",
                                tc.state, tc.best_evm_db
                            ))
                            .monospace()
                            .size(11.0),
                        );
                    }
                });
            });

            ui.add_space(8.0);

            // STEP 5: Software Updates (GitHub Releases)
            let (update_state, mut auto_upd, mut include_pre, gpu_info, gpu_sw) = {
                let st = self.ctrl.state.lock().unwrap();
                (
                    st.update_state.clone(),
                    st.config.auto_check_updates,
                    st.config.update_include_prereleases,
                    st.gpu_adapter_info.clone(),
                    st.gpu_is_software,
                )
            };
            let install_kind = detect_install_kind();
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("5. Software Updates").strong());
                    ui.label(
                        RichText::new(format!("v{CURRENT_VERSION} · {}", install_kind.label()))
                            .monospace()
                            .size(10.5)
                            .color(Color32::from_rgb(150, 175, 200)),
                    );
                });
                if let Some(gpu) = &gpu_info {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("Graphics: {gpu}"))
                                .monospace()
                                .size(10.0)
                                .color(if gpu_sw {
                                    Color32::from_rgb(245, 200, 95)
                                } else {
                                    Color32::from_rgb(130, 155, 180)
                                }),
                        );
                        if gpu_sw {
                            ui.label(
                                RichText::new(format!(
                                    "(software fallback — waterfall UI capped to {} Hz to save CPU)",
                                    ohf_app::SOFTWARE_RENDERER_MAX_WAKE_FPS
                                ))
                                .size(10.0)
                                .color(Color32::from_rgb(245, 200, 95)),
                            );
                        }
                    });
                }
                ui.horizontal_wrapped(|ui| {
                    let mut pref_changed = false;
                    pref_changed |= ui
                        .checkbox(&mut auto_upd, "Check for updates on startup")
                        .changed();
                    pref_changed |= ui
                        .checkbox(&mut include_pre, "Include beta / pre-release updates")
                        .changed();
                    if pref_changed {
                        {
                            let mut st = self.ctrl.state.lock().unwrap();
                            st.config.auto_check_updates = auto_upd;
                            st.config.update_include_prereleases = include_pre;
                        }
                        self.ctrl.save_config();
                    }
                });
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    let busy = matches!(
                        update_state,
                        UpdateState::Checking
                            | UpdateState::Downloading { .. }
                            | UpdateState::LaunchingInstaller { .. }
                    );
                    if ui
                        .add_enabled(!busy, egui::Button::new("Check for Updates"))
                        .clicked()
                    {
                        self.ctrl.check_for_updates(true);
                    }
                    match &update_state {
                        UpdateState::Idle => {}
                        UpdateState::Checking => {
                            ui.label(
                                RichText::new("Checking GitHub Releases...")
                                    .color(Color32::from_rgb(165, 200, 235)),
                            );
                        }
                        UpdateState::UpToDate { latest_tag } => {
                            let msg = match latest_tag {
                                Some(t) => format!("Up to date (latest: {t})."),
                                None => "Up to date.".into(),
                            };
                            ui.label(RichText::new(msg).color(Color32::from_rgb(130, 240, 175)));
                        }
                        UpdateState::Available(rel) => {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(format!("View & Install v{}", rel.version))
                                            .strong()
                                            .color(Color32::WHITE),
                                    )
                                    .fill(Color32::from_rgb(24, 108, 66)),
                                )
                                .clicked()
                            {
                                self.show_update_modal = true;
                            }
                        }
                        UpdateState::Downloading { version, stage } => {
                            ui.label(
                                RichText::new(format!("v{version}: {stage}"))
                                    .color(Color32::from_rgb(245, 210, 110)),
                            );
                        }
                        UpdateState::ManualInstallReady {
                            version, file_path, ..
                        } => {
                            ui.label(
                                RichText::new(format!(
                                    "Verified v{version} package saved to {}",
                                    file_path.display()
                                ))
                                .color(Color32::from_rgb(130, 240, 175)),
                            );
                            if ui.small_button("View Instructions").clicked() {
                                self.show_update_modal = true;
                            }
                            if ui.small_button("Open Folder").clicked() {
                                if let Some(p) = file_path.parent() {
                                    open_in_file_manager(&p.to_string_lossy());
                                }
                            }
                        }
                        UpdateState::LaunchingInstaller { detail, .. } => {
                            ui.label(
                                RichText::new(detail).color(Color32::from_rgb(130, 240, 175)),
                            );
                        }
                        UpdateState::Error(err) => {
                            ui.label(
                                RichText::new(format!("Update error: {err}"))
                                    .color(Color32::from_rgb(255, 130, 120)),
                            );
                        }
                    }
                });
            });
        });
    }
}

impl OhfGuiApp {
    /// Keep Tab 1's `cq_input` synchronized with `config.rapid_qso_cq`, `callsign`, and `grid`
    /// whenever the operator hasn't typed a custom override into Tab 1 (prevents first-run
    /// `"CQ DE N0CALL"` from sticking after the First-Run Wizard or Setup edits).
    fn sync_auto_cq_input(&mut self) {
        let expanded = {
            let st = self.ctrl.state.lock().unwrap();
            format_rapid_qso_cq(
                &st.config.rapid_qso_cq,
                &st.config.callsign,
                &st.config.grid,
            )
        };
        sync_auto_cq_text(&mut self.cq_input, &mut self.cq_input_auto, expanded);
    }
}

impl eframe::App for OhfGuiApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.sync_auto_cq_input();
        if self.log_render_stats {
            self.stats_window_frames += 1;
            let elapsed = self.stats_window_start.elapsed().as_secs_f64();
            if elapsed >= 1.0 {
                let fps = self.stats_window_frames as f64 / elapsed;
                eprintln!(
                    "[ohf-gui] render_stats: frames={} elapsed_sec={:.2} fps={:.1}",
                    self.stats_window_frames, elapsed, fps
                );
                self.stats_window_frames = 0;
                self.stats_window_start = std::time::Instant::now();
            }
        }
        let ctx = &ui.ctx().clone();
        if self.ctrl.state.lock().unwrap().update_restart_requested {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        // Automated docs screenshot capture state machine (`--capture-docs <dir>`)
        if let Some(dir) = self.capture_dir.clone() {
            const STEPS: [(ActiveTab, &str); 5] = [
                (ActiveTab::ChatFiles, "01_chat_files"),
                (ActiveTab::RapidQso, "02_rapid_qso"),
                (ActiveTab::Winlink, "03_winlink"),
                (ActiveTab::Setup, "04_setup"),
                (ActiveTab::Roundtable, "05_roundtable"),
            ];
            let shot = self.capture_shot.lock().unwrap().take();
            if let Some(img) = shot {
                if self.capture_step < STEPS.len() {
                    let name = STEPS[self.capture_step].1;
                    let _ = std::fs::create_dir_all(&dir);
                    let w = img.width();
                    let h = img.height();
                    let mut rgb = Vec::with_capacity(w * h * 3);
                    for px in img.pixels() {
                        rgb.push(px.r());
                        rgb.push(px.g());
                        rgb.push(px.b());
                    }
                    let hdr = format!("P6\n{w} {h}\n255\n");
                    let mut ppm = Vec::with_capacity(hdr.len() + rgb.len());
                    ppm.extend_from_slice(hdr.as_bytes());
                    ppm.extend_from_slice(&rgb);
                    let _ = std::fs::write(dir.join(format!("{name}.ppm")), ppm);
                    self.capture_step += 1;
                    self.capture_requested = false;
                    self.capture_wait_frames = 3;
                }
            }
            if self.capture_step >= STEPS.len() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                self.tab = STEPS[self.capture_step].0;
                if self.capture_wait_frames > 0 {
                    self.capture_wait_frames -= 1;
                } else if !self.capture_requested {
                    self.capture_requested = true;
                    let slot = Arc::clone(&self.capture_shot);
                    let ctx_c = ctx.clone();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
                        egui::ScreenshotCallback::new(move |img| {
                            *slot.lock().unwrap() = Some(img);
                            ctx_c.request_repaint();
                        }),
                    ));
                }
                ctx.request_repaint();
            }
        }

        // Handle OS drag-and-drop files onto the window -> send via Stream #2!
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        for f in dropped {
            self.ctrl.send_file(f.path());
            self.tab = ActiveTab::ChatFiles;
        }

        // Visual drag-hover overlay when OS/WM sends hovered_files
        let hovering_file = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if hovering_file {
            let screen = ctx.content_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("file_drop_overlay"),
            ));
            painter.rect_filled(screen, 0.0, Color32::from_rgba_unmultiplied(12, 24, 38, 185));
            painter.text(
                screen.center(),
                egui::Align2::CENTER_CENTER,
                "Drop file to transmit over HF (Stream #2)",
                egui::FontId::proportional(22.0),
                Color32::from_rgb(120, 235, 255),
            );
        }

        // Top HUD
        self.show_top_hud(ui);

        // Optional Daemon Diagnostics Log Drawer
        if self.show_logs_drawer {
            egui::Panel::bottom("logs_drawer")
                .resizable(true)
                .default_size(130.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong("Daemon Log");
                        if ui.small_button("Close").clicked() {
                            self.show_logs_drawer = false;
                        }
                    });
                    let logs = self.ctrl.daemon_logs.lock().unwrap().clone();
                    egui::ScrollArea::vertical()
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for line in &logs {
                                ui.label(RichText::new(line).monospace().size(10.5));
                            }
                        });
                });
        }

        // Central Panel: High-Refresh RF Deck + Workspace Tabs
        egui::CentralPanel::default().show(ui, |ui| {
            // Notice banner if present
            let notice = self.ctrl.state.lock().unwrap().last_notice.clone();
            if let Some(msg) = notice {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(msg).color(Color32::from_rgb(250, 200, 95)));
                    if ui.small_button("×").clicked() {
                        self.ctrl.state.lock().unwrap().last_notice = None;
                    }
                });
            }

            // Resizable RF Deck (Spectrum + 60-144+ Hz GPU Waterfall + Constellation + Audio Meters)
            show_rf_deck(ui, &self.ctrl, self.deck_height);

            // Draggable splitter handle between RF deck and workspace tabs
            let (sep_rect, sep_resp) = ui.allocate_exact_size(
                egui::Vec2::new(ui.available_width(), 6.0),
                egui::Sense::drag(),
            );
            if sep_resp.dragged() {
                self.deck_height = (self.deck_height + sep_resp.drag_delta().y).clamp(185.0, 520.0);
            }
            let sep_col = if sep_resp.hovered() || sep_resp.dragged() {
                Color32::from_rgb(85, 195, 235)
            } else {
                Color32::from_rgb(42, 52, 68)
            };
            ui.painter().line_segment(
                [
                    egui::Pos2::new(sep_rect.left(), sep_rect.center().y),
                    egui::Pos2::new(sep_rect.right(), sep_rect.center().y),
                ],
                egui::Stroke::new(2.0_f32, sep_col),
            );

            if self.show_report_modal {
                self.show_report_dialog(ctx);
            }
            if self.show_qsl_modal {
                self.show_qsl_dialog(ctx);
            }
            if self.show_update_modal {
                self.show_update_dialog(ctx);
            }
            // Drain any background local-file profile import result regardless of active tab
            if let Ok(mut slot) = self.profile_import_result.lock() {
                if let Some(res) = slot.take() {
                    match res {
                        ProfileImportOutcome::Imported(msg) => {
                            self.ctrl.state.lock().unwrap().set_last_notice(msg);
                        }
                        ProfileImportOutcome::ConfirmOverwrite { id, src } => {
                            self.pending_profile_overwrite = Some((id, src));
                        }
                        ProfileImportOutcome::Error(err) => {
                            self.ctrl.state.lock().unwrap().last_notice =
                                Some(format!("Profile import failed: {err}"));
                        }
                    }
                }
            }
            if self.show_profile_modal {
                self.show_profile_customizer_dialog(ctx);
            }
            if self.pending_profile_overwrite.is_some() {
                self.show_profile_overwrite_confirm(ctx);
            }
            self.show_incoming_qsy_dialog(ctx);
            if let Some((same, bands)) = self.pending_qsy_cfg_push.take() {
                self.ctrl.set_qsy_config_live(same, bands);
            }
            if let Some((en, hz)) = self.pending_ohfd_cfg_push.take() {
                self.ctrl.set_ohfd_config_live(en, hz, None);
            }
            let session_connected_now = {
                let st = self.ctrl.state.lock().unwrap();
                matches!(st.conn_state, ConnectionState::Connected { .. })
                    && st
                        .link_status
                        .as_ref()
                        .is_some_and(|ls| ls.state == "CONNECTED")
            };
            if !session_connected_now {
                self.qsy_confirm_modal = None;
            }
            if self.qsy_confirm_modal.is_none() && session_connected_now {
                // The daemon refused a proposal that only needs the operator's confirmation
                // (cross-band or bandplan advisory): ask, instead of leaving a dead-end error.
                let pending = self.ctrl.state.lock().unwrap().pending_qsy_confirm.take();
                if let Some(p) = pending {
                    self.qsy_confirm_modal = Some(p);
                }
            }
            if self.qsy_confirm_modal.is_some() {
                self.show_outbound_qsy_confirm_dialog(ctx);
            }

            // Tab Bar
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, ActiveTab::ChatFiles, "💬 Chat & Files");
                ui.selectable_value(&mut self.tab, ActiveTab::RapidQso, "⚡ Rapid QSO (4-Slot)");
                ui.selectable_value(&mut self.tab, ActiveTab::Roundtable, "🌐 Roundtable");
                ui.selectable_value(&mut self.tab, ActiveTab::DeepSnr, "📡 Deep-SNR (OHFD)");
                ui.selectable_value(&mut self.tab, ActiveTab::Winlink, "✉ Winlink / Pat");
                ui.selectable_value(&mut self.tab, ActiveTab::Setup, "⚙ Setup & Calibration");
            });
            ui.separator();

            match self.tab {
                ActiveTab::ChatFiles => self.show_chat_files_tab(ui),
                ActiveTab::RapidQso => self.show_rapid_qso_tab(ui),
                ActiveTab::Roundtable => self.show_roundtable_tab(ui),
                ActiveTab::DeepSnr => {
                    let is_conn = matches!(
                        self.ctrl.state.lock().unwrap().conn_state,
                        ConnectionState::Connected { .. }
                    );
                    show_deep_snr_tab(
                        ui,
                        &self.ctrl,
                        &mut self.deep_snr_tab,
                        &mut self.ohfd_center_input,
                        &mut self.ohfd_center_err,
                        is_conn,
                    );
                }
                ActiveTab::Winlink => self.show_winlink_tab(ui),
                ActiveTab::Setup => self.show_setup_tab(ui),
            }
        });

        // Safety interlocks for momentary / toggled calibration TX:
        // - Drop momentary hold if operator leaves Setup tab, window loses focus, or primary mouse button is released.
        // - Pressing Escape anywhere immediately stops any active calibration TX.
        let cal_active_now = self
            .ctrl
            .state
            .lock()
            .ok()
            .and_then(|s| s.link_status.as_ref().map(|ls| ls.calibrating_tx))
            .unwrap_or(false);
        let (focused, primary_down, esc_pressed) = ctx.input(|i| {
            (
                i.focused,
                i.pointer.primary_down(),
                i.key_pressed(egui::Key::Escape),
            )
        });
        if (self.cal_hold_active && (self.tab != ActiveTab::Setup || !focused || !primary_down))
            || ((cal_active_now || self.cal_started_at.is_some()) && esc_pressed)
        {
            self.cal_hold_active = false;
            self.cal_started_at = None;
            self.ctrl.stop_calibrate_tx();
        }
        if cal_active_now {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
    }

    fn on_exit(&mut self) {
        if self.rapid_cq_dirty {
            self.rapid_cq_dirty = false;
            self.ctrl.save_config();
        }
        let cal_active = self.cal_hold_active
            || self
                .ctrl
                .state
                .lock()
                .ok()
                .and_then(|s| s.link_status.as_ref().map(|ls| ls.calibrating_tx))
                .unwrap_or(false);
        if cal_active {
            self.cal_hold_active = false;
            self.ctrl.stop_calibrate_tx_sync();
        }
        self.ctrl.shutdown_managed_daemon_on_exit();
    }
}

impl OhfGuiApp {
    fn show_report_dialog(&mut self, ctx: &egui::Context) {
        let mut open = self.show_report_modal;
        egui::Window::new("Report Issue / Export Diagnostics")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(500.0)
            .show(ctx, |ui| {
                ui.label("Create a privacy-safe .zip bundle containing your session JSONL logs, daemon output, rig/mode settings, tx_check EVM, and optional failed-burst WAVs.");
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.strong("Type:");
                    ui.radio_value(&mut self.report_input.kind, ReportKind::Bug, "Bug Report");
                    ui.radio_value(
                        &mut self.report_input.kind,
                        ReportKind::Enhancement,
                        "Enhancement",
                    );
                    ui.radio_value(
                        &mut self.report_input.kind,
                        ReportKind::TrialReport,
                        "On-Air Trial",
                    );
                });

                ui.add_space(4.0);
                egui::Grid::new("report_grid")
                    .num_columns(2)
                    .spacing([10.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("Transceiver Model:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.report_input.rig_model)
                                .desired_width(310.0)
                                .hint_text("e.g., Icom IC-7300 / Yaesu FT-710 / Elecraft K3S"),
                        );
                        ui.end_row();

                        ui.label("Band / Power / Ant:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.report_input.band_power)
                                .desired_width(310.0)
                                .hint_text("e.g., 20m 14.145 MHz, 25W, dipole"),
                        );
                        ui.end_row();
                    });

                ui.add_space(4.0);
                ui.label("What happened or what would you like improved?");
                ui.add(
                    egui::TextEdit::multiline(&mut self.report_input.summary)
                        .desired_rows(4)
                        .desired_width(470.0)
                        .hint_text("Describe the issue, trial result, or suggestion..."),
                );

                ui.checkbox(
                    &mut self.report_input.include_failed_wavs,
                    "Include up to 5 recent failed-burst WAV files (helpful for RF/decode bugs)",
                );

                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button(RichText::new("📦 Export Diagnostics .zip").strong())
                        .clicked()
                    {
                        let res = {
                            let st = self.ctrl.state.lock().unwrap();
                            let dlogs = self.ctrl.daemon_logs.lock().unwrap();
                            export_diagnostics_bundle(&st, &dlogs, &self.report_input)
                        };
                        match res {
                            Ok(bundle) => {
                                let msg = format!(
                                    "Saved {} ({} KB: report.json, {} JSONL, {} WAV)",
                                    bundle.zip_path.display(),
                                    (bundle.zip_bytes / 1024).max(1),
                                    bundle.jsonl_count,
                                    bundle.wav_count
                                );
                                if let Some(parent) = bundle.zip_path.parent() {
                                    open_in_file_manager(&parent.to_string_lossy());
                                }
                                self.last_exported_bundle = Some(bundle);
                                self.report_feedback_msg = Some(msg);
                            }
                            Err(e) => {
                                self.report_feedback_msg = Some(format!("Export failed: {e}"));
                            }
                        }
                    }

                    if ui.button("🌐 Open GitHub Issue").clicked() {
                        let url = {
                            let st = self.ctrl.state.lock().unwrap();
                            build_github_issue_url(&st, &self.report_input)
                        };
                        ctx.open_url(egui::OpenUrl::new_tab(url));
                    }

                    if ui
                        .button("✉ Email Report")
                        .on_hover_text(format!(
                            "Opens your mail app addressed to {DEFAULT_REPORT_EMAIL} with [open-hf-2800] subject tag (attach the exported .zip)"
                        ))
                        .clicked()
                    {
                        let url = {
                            let st = self.ctrl.state.lock().unwrap();
                            let zp = self.last_exported_bundle.as_ref().map(|b| b.zip_path.as_path());
                            build_mailto_url(DEFAULT_REPORT_EMAIL, &st, &self.report_input, zp)
                        };
                        ctx.open_url(egui::OpenUrl::same_tab(url));
                    }

                    if ui.button("📋 Copy Summary").clicked() {
                        let txt = {
                            let st = self.ctrl.state.lock().unwrap();
                            let zp = self.last_exported_bundle.as_ref().map(|b| b.zip_path.as_path());
                            format_plain_summary(&st, &self.report_input, zp)
                        };
                        ctx.copy_text(txt);
                        self.report_feedback_msg = Some("Copied report summary to clipboard.".into());
                    }
                });

                if let Some(msg) = &self.report_feedback_msg {
                    ui.add_space(6.0);
                    ui.label(RichText::new(msg).color(Color32::from_rgb(130, 240, 175)).size(11.5));
                }
            });
        self.show_report_modal = open;
    }

    fn refresh_qsl_templates(&mut self) {
        let dir = PathBuf::from(&self.ctrl.state.lock().unwrap().config.qsl_templates_dir);
        let _ = ensure_qsl_templates_seeded(&dir);
        self.qsl_templates = list_qsl_templates(&dir);
        if !self
            .qsl_templates
            .iter()
            .any(|t| t.filename == self.qsl_selected_template)
        {
            self.qsl_selected_template = self
                .qsl_templates
                .first()
                .map(|t| t.filename.clone())
                .unwrap_or_else(|| DEFAULT_TEMPLATE_FILENAME.to_owned());
        }
    }

    fn show_qsl_dialog(&mut self, ctx: &egui::Context) {
        // Consume any completed async template import
        let imported = self.qsl_import_result.lock().unwrap().take();
        if let Some(res) = imported {
            match res {
                Ok(entry) => {
                    self.refresh_qsl_templates();
                    self.qsl_selected_template = entry.filename.clone();
                    {
                        let mut st = self.ctrl.state.lock().unwrap();
                        st.config.qsl_selected_template = entry.filename.clone();
                    }
                    self.ctrl.save_config();
                    self.qsl_feedback_msg = Some(format!(
                        "Imported template '{}' into qsl_templates.",
                        entry.filename
                    ));
                }
                Err(e) => {
                    self.qsl_feedback_msg = Some(format!("Import failed: {e}"));
                }
            }
        }

        let mut open = self.show_qsl_modal;
        egui::Window::new("QSL Card Studio — Live Template & HF Transfer")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(720.0)
            .default_height(610.0)
            .show(ctx, |ui| {
                let (templates_dir, is_connected) = {
                    let st = self.ctrl.state.lock().unwrap();
                    (
                        st.config.qsl_templates_dir.clone(),
                        st.link_status
                            .as_ref()
                            .map(|s| s.state == "CONNECTED")
                            .unwrap_or(false),
                    )
                };

                // Template selector + import/folder buttons
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Template:").strong());
                    egui::ComboBox::from_id_salt("qsl_tmpl_pick")
                        .width(230.0)
                        .selected_text(&self.qsl_selected_template)
                        .show_ui(ui, |ui| {
                            for t in &self.qsl_templates {
                                if ui
                                    .selectable_value(
                                        &mut self.qsl_selected_template,
                                        t.filename.clone(),
                                        &t.filename,
                                    )
                                    .clicked()
                                {
                                    self.ctrl.state.lock().unwrap().config.qsl_selected_template =
                                        t.filename.clone();
                                    self.ctrl.save_config();
                                }
                            }
                        });
                    if ui.small_button("↻ Refresh").clicked() {
                        self.refresh_qsl_templates();
                    }
                    if ui
                        .small_button("Import Template...")
                        .on_hover_text("Copy a custom .txt or .qsl template into your QSL templates folder")
                        .clicked()
                    {
                        let tdir = PathBuf::from(&templates_dir);
                        let slot = Arc::clone(&self.qsl_import_result);
                        let ctx_c = ctx.clone();
                        std::thread::spawn(move || {
                            if let Some(src) = rfd::FileDialog::new()
                                .set_title("Import QSL Card Template (.txt / .qsl)")
                                .add_filter("QSL Templates", &["txt", "qsl"])
                                .pick_file()
                            {
                                let r = import_qsl_template(&src, &tdir)
                                    .map_err(|e| e.to_string());
                                *slot.lock().unwrap() = Some(r);
                                ctx_c.request_repaint();
                            }
                        });
                    }
                    if ui
                        .small_button("Templates Folder")
                        .on_hover_text(&templates_dir)
                        .clicked()
                    {
                        let _ = ensure_qsl_templates_seeded(std::path::Path::new(&templates_dir));
                        open_in_file_manager(&templates_dir);
                    }
                    if ui
                        .small_button("Agent Guide")
                        .on_hover_text("Open AGENT_INSTRUCTIONS.md (tag reference & AI QSL design guide)")
                        .clicked()
                    {
                        let dir = PathBuf::from(&templates_dir);
                        let _ = ensure_qsl_templates_seeded(&dir);
                        let guide = dir.join(AGENT_INSTRUCTIONS_FILENAME);
                        open_in_file_manager(&guide.to_string_lossy());
                    }
                });

                ui.add_space(4.0);

                // Editable station & card fields (persisted in client.toml)
                let mut cfg_changed = false;
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    let mut st = self.ctrl.state.lock().unwrap();
                    let cfg = &mut st.config;
                    egui::Grid::new("qsl_fields_grid")
                        .num_columns(6)
                        .spacing([8.0, 4.0])
                        .show(ui, |ui| {
                            ui.label("Op:");
                            cfg_changed |= ui
                                .add(egui::TextEdit::singleline(&mut cfg.qsl_operator).desired_width(105.0).hint_text("JASON"))
                                .changed();
                            ui.label("QTH:");
                            cfg_changed |= ui
                                .add(egui::TextEdit::singleline(&mut cfg.qsl_qth).desired_width(120.0).hint_text("AMITY, OR"))
                                .changed();
                            ui.label("URL:");
                            cfg_changed |= ui
                                .add(egui::TextEdit::singleline(&mut cfg.qsl_url).desired_width(125.0).hint_text("nt7s.com"))
                                .changed();
                            ui.end_row();

                            ui.label("Rig:");
                            cfg_changed |= ui
                                .add(egui::TextEdit::singleline(&mut cfg.qsl_rig).desired_width(105.0).hint_text("IC-7300"))
                                .changed();
                            ui.label("Power:");
                            cfg_changed |= ui
                                .add(egui::TextEdit::singleline(&mut cfg.qsl_pwr).desired_width(120.0).hint_text("45 W"))
                                .changed();
                            ui.label("Ant:");
                            cfg_changed |= ui
                                .add(egui::TextEdit::singleline(&mut cfg.qsl_ant).desired_width(125.0).hint_text("Dipole"))
                                .changed();
                            ui.end_row();
                        });

                    ui.add_space(3.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Card ID:");
                        cfg_changed |= ui
                            .add(egui::TextEdit::singleline(&mut cfg.qsl_card_prefix).desired_width(58.0).hint_text("BETA"))
                            .changed();
                        ui.label("#");
                        cfg_changed |= ui
                            .add(egui::DragValue::new(&mut cfg.qsl_card_counter).range(1..=99999))
                            .changed();
                        ui.separator();
                        ui.label("Peer override:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.qsl_peer_override)
                                .desired_width(88.0)
                                .hint_text("auto"),
                        );
                        ui.separator();
                        cfg_changed |= ui.radio_value(&mut cfg.qsl_tnx, false, "PSE QSL").changed();
                        cfg_changed |= ui.radio_value(&mut cfg.qsl_tnx, true, "TNX QSL").changed();
                    });
                    ui.add_space(3.0);
                    ui.horizontal(|ui| {
                        ui.label("Remarks:");
                        cfg_changed |= ui
                            .add(
                                egui::TextEdit::singleline(&mut cfg.qsl_remarks)
                                    .desired_width(ui.available_width() - 8.0)
                                    .hint_text("Thanks for beta testing open-hf-2800! 73!"),
                            )
                            .changed();
                    });
                });
                if cfg_changed {
                    self.ctrl.save_config();
                }

                ui.add_space(4.0);

                // Live rendered preview
                let peer_ov = (!self.qsl_peer_override.trim().is_empty())
                    .then_some(self.qsl_peer_override.trim());
                let preview = {
                    let st = self.ctrl.state.lock().unwrap();
                    render_qsl_for_state(&st, &self.qsl_selected_template, peer_ov)
                };

                egui::Frame::group(ui.style())
                    .fill(Color32::from_rgb(11, 15, 22))
                    .show(ui, |ui| {
                        egui::ScrollArea::both()
                            .id_salt("qsl_preview_scroll")
                            .max_height(315.0)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&preview.text)
                                            .monospace()
                                            .size(11.5)
                                            .color(Color32::from_rgb(185, 240, 210)),
                                    )
                                    .extend(),
                                );
                            });
                    });

                // Diagnostics / size strip
                ui.horizontal_wrapped(|ui| {
                    let col_warn = preview.max_cols > 80 || preview.non_ascii_chars > 0;
                    let status_col = if col_warn {
                        Color32::from_rgb(250, 195, 90)
                    } else {
                        Color32::from_rgb(135, 160, 185)
                    };
                    let ascii_note = if preview.non_ascii_chars == 0 {
                        "7-bit ASCII OK".to_owned()
                    } else {
                        format!("{} non-ASCII chars", preview.non_ascii_chars)
                    };
                    ui.label(
                        RichText::new(format!(
                            "File: {}  |  {} lines  |  {} cols max  |  {} B raw  |  {}",
                            preview.filename,
                            preview.lines,
                            preview.max_cols,
                            preview.bytes_raw,
                            ascii_note
                        ))
                        .monospace()
                        .size(10.5)
                        .color(status_col),
                    );
                });

                ui.add_space(4.0);

                // Action buttons
                ui.horizontal_wrapped(|ui| {
                    let send_btn = ui
                        .add_enabled(
                            is_connected,
                            egui::Button::new(
                                RichText::new("Send QSL Over HF (Stream #2)")
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(24, 108, 66)),
                        )
                        .on_disabled_hover_text(
                            "Connect to a peer first to transmit over HF — or use Save .txt Copy",
                        );
                    if send_btn.clicked() {
                        match self.ctrl.send_qsl_card(&self.qsl_selected_template, peer_ov) {
                            Ok((path, res)) => {
                                self.qsl_feedback_msg = Some(format!(
                                    "Queued '{}' ({} B) on Stream #2! Archived copy -> {}",
                                    res.filename,
                                    res.bytes_raw,
                                    path.display()
                                ));
                            }
                            Err(e) => {
                                self.qsl_feedback_msg = Some(format!("Send failed: {e}"));
                            }
                        }
                    }

                    if ui.button("Save .txt Copy").clicked() {
                        match self.ctrl.save_qsl_card_copy(&self.qsl_selected_template, peer_ov, None) {
                            Ok((path, res)) => {
                                self.qsl_feedback_msg = Some(format!(
                                    "Saved '{}' ({} B) -> {}",
                                    res.filename,
                                    res.bytes_raw,
                                    path.display()
                                ));
                            }
                            Err(e) => {
                                self.qsl_feedback_msg = Some(format!("Save failed: {e}"));
                            }
                        }
                    }

                    if ui.button("Copy Text").clicked() {
                        ctx.copy_text(preview.text.clone());
                        self.qsl_feedback_msg = Some("Copied rendered QSL card to clipboard.".into());
                    }
                });

                if let Some(msg) = &self.qsl_feedback_msg {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(msg)
                            .color(Color32::from_rgb(130, 240, 175))
                            .size(11.5),
                    );
                }
            });
        self.show_qsl_modal = open;
    }

    fn show_update_dialog(&mut self, ctx: &egui::Context) {
        let mut open = self.show_update_modal;
        let mut close_clicked = false;
        let update_state = self.ctrl.state.lock().unwrap().update_state.clone();
        let install_kind = detect_install_kind();
        egui::Window::new("Software Update — open-hf-2800")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(520.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("Current version:");
                    ui.monospace(format!("v{CURRENT_VERSION}"));
                    ui.separator();
                    ui.label(
                        RichText::new(install_kind.label())
                            .size(11.0)
                            .color(Color32::from_rgb(155, 180, 205)),
                    );
                });
                ui.add_space(6.0);

                match &update_state {
                    UpdateState::Available(rel) => {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("New version available: {}", rel.tag_name))
                                    .strong()
                                    .size(14.0)
                                    .color(Color32::from_rgb(120, 240, 175)),
                            );
                            if rel.prerelease {
                                pill(
                                    ui,
                                    "BETA",
                                    Color32::from_rgb(85, 62, 18),
                                    Color32::from_rgb(255, 225, 130),
                                );
                            }
                        });
                        if !rel.published_at.is_empty() {
                            ui.label(
                                RichText::new(format!("Published: {}", rel.published_at))
                                    .monospace()
                                    .size(10.5)
                                    .color(Color32::from_rgb(145, 165, 185)),
                            );
                        }
                        ui.add_space(6.0);

                        if !rel.body.trim().is_empty() {
                            ui.strong("Release Notes:");
                            egui::Frame::group(ui.style())
                                .fill(Color32::from_rgb(11, 15, 22))
                                .show(ui, |ui| {
                                    egui::ScrollArea::vertical()
                                        .id_salt("update_notes_scroll")
                                        .max_height(220.0)
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(rel.body.trim())
                                                    .monospace()
                                                    .size(11.0),
                                            );
                                        });
                                });
                            ui.add_space(6.0);
                        }

                        ui.label(
                            RichText::new(
                                "Downloads are verified against SHA256SUMS.txt before applying. \
                                 The modem will unkey and stop cleanly before upgrading.",
                            )
                            .size(11.0)
                            .color(Color32::from_rgb(165, 185, 205)),
                        );
                        ui.add_space(8.0);

                        ui.horizontal_wrapped(|ui| {
                            if let Some(btn_label) = install_kind.action_button_label() {
                                let matched_asset = rel.asset_for(&install_kind);
                                let can_install = matched_asset.is_some()
                                    && rel.checksums_url_for(&install_kind).is_some();
                                let btn = egui::Button::new(
                                    RichText::new(btn_label).strong().color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgb(24, 108, 66));
                                let resp = ui.add_enabled(can_install, btn);
                                let resp = if let Some(asset) = &matched_asset {
                                    resp.on_hover_text(format!("Package: {}", asset.name))
                                } else {
                                    resp.on_disabled_hover_text(
                                        "Release does not include a matching package or SHA256SUMS file for this platform yet",
                                    )
                                };
                                if resp.clicked() {
                                    self.ctrl.install_available_update((**rel).clone());
                                }
                            }
                            if ui.button("Open Release Page").clicked() {
                                ctx.open_url(egui::OpenUrl::new_tab(&rel.html_url));
                            }
                            if ui.button("Later").clicked() {
                                close_clicked = true;
                            }
                        });
                    }
                    UpdateState::Downloading { version, stage } => {
                        ui.label(
                            RichText::new(format!("Updating to v{version}..."))
                                .strong()
                                .color(Color32::from_rgb(245, 210, 110)),
                        );
                        ui.label(stage);
                    }
                    UpdateState::LaunchingInstaller { detail, .. } => {
                        ui.label(
                            RichText::new(detail)
                                .strong()
                                .color(Color32::from_rgb(120, 240, 175)),
                        );
                    }
                    UpdateState::ManualInstallReady {
                        version,
                        file_path,
                        command_hint,
                        guidance,
                    } => {
                        ui.label(
                            RichText::new(format!("SHA-256 verified! Package for v{version} saved to:"))
                                .strong()
                                .color(Color32::from_rgb(120, 240, 175)),
                        );
                        ui.monospace(file_path.display().to_string());
                        ui.add_space(4.0);
                        ui.label(guidance);
                        if let Some(cmd) = command_hint {
                            ui.add_space(4.0);
                            egui::Frame::group(ui.style())
                                .fill(Color32::from_rgb(11, 15, 22))
                                .show(ui, |ui| {
                                    ui.monospace(cmd);
                                });
                        }
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            if let Some(cmd) = command_hint {
                                if ui.button("Copy Command").clicked() {
                                    ctx.copy_text(cmd.clone());
                                }
                            }
                            if ui.button("Open Download Folder").clicked() {
                                if let Some(parent) = file_path.parent() {
                                    open_in_file_manager(&parent.to_string_lossy());
                                }
                            }
                            if ui.button("Close").clicked() {
                                close_clicked = true;
                            }
                        });
                    }
                    UpdateState::Checking => {
                        ui.label("Checking GitHub Releases...");
                    }
                    UpdateState::UpToDate { latest_tag } => {
                        let msg = match latest_tag {
                            Some(t) => format!("You are running the latest version (latest: {t})."),
                            None => "You are running the latest version.".into(),
                        };
                        ui.label(RichText::new(msg).color(Color32::from_rgb(130, 240, 175)));
                        if ui.button("Open Releases Page").clicked() {
                            ctx.open_url(egui::OpenUrl::new_tab(GITHUB_RELEASES_PAGE));
                        }
                    }
                    UpdateState::Error(err) => {
                        ui.label(
                            RichText::new(format!("Update failed: {err}"))
                                .color(Color32::from_rgb(255, 130, 120)),
                        );
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("Retry Check").clicked() {
                                self.ctrl.check_for_updates(true);
                            }
                            if ui.button("Open Releases Page").clicked() {
                                ctx.open_url(egui::OpenUrl::new_tab(GITHUB_RELEASES_PAGE));
                            }
                        });
                    }
                    UpdateState::Idle => {
                        if ui.button("Check for Updates Now").clicked() {
                            self.ctrl.check_for_updates(true);
                        }
                    }
                }
            });
        self.show_update_modal = open && !close_clicked;
    }

    fn show_profile_customizer_dialog(&mut self, ctx: &egui::Context) {
        let mut open = self.show_profile_modal;
        let mut save_and_close = false;
        let custom_dir = self
            .ctrl
            .state
            .lock()
            .unwrap()
            .bandplan_registry
            .custom_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "profiles/custom".into());

        egui::Window::new("Duplicate & Customize Bandplan Profile")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(560.0)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!(
                        "Saves an editable TOML profile into {custom_dir} (never overwritten by updates)."
                    ))
                    .size(11.0)
                    .color(Color32::from_rgb(155, 185, 210)),
                );
                ui.add_space(4.0);

                egui::Grid::new("profile_custom_meta")
                    .num_columns(2)
                    .spacing([10.0, 4.0])
                    .show(ui, |ui| {
                        ui.label("Profile ID (slug):");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.profile_edit_id)
                                .desired_width(220.0)
                                .hint_text("e.g. uk-rsgb-custom"),
                        );
                        ui.end_row();
                        ui.label("Display Name:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.profile_edit_name)
                                .desired_width(300.0)
                                .hint_text("e.g. UK RSGB (My Shack)"),
                        );
                        ui.end_row();
                    });

                ui.separator();
                ui.label(RichText::new("Calling Frequency Presets").strong());

                let mut to_remove: Option<(usize, usize)> = None;
                let mut band_names: Vec<String> = Vec::new();
                if let Some(draft) = &self.profile_edit_draft {
                    band_names = draft.bands.iter().map(|b| b.band.clone()).collect();
                    egui::ScrollArea::vertical()
                        .id_salt("profile_custom_presets")
                        .max_height(210.0)
                        .show(ui, |ui| {
                            egui::Grid::new("profile_presets_tbl")
                                .striped(true)
                                .num_columns(5)
                                .spacing([10.0, 3.0])
                                .show(ui, |ui| {
                                    ui.strong("Band");
                                    ui.strong("Label");
                                    ui.strong("Dial (MHz)");
                                    ui.strong("Mode");
                                    ui.strong("");
                                    ui.end_row();
                                    for (bi, b) in draft.bands.iter().enumerate() {
                                        for (pi, c) in b.calling.iter().enumerate() {
                                            ui.monospace(&b.band);
                                            ui.monospace(&c.label);
                                            ui.monospace(format!("{:.4}", c.dial_hz as f64 / 1e6));
                                            ui.label(if c.mode.is_narrow() {
                                                "500 Hz"
                                            } else {
                                                "Wide"
                                            });
                                            if ui.small_button("Remove").clicked() {
                                                to_remove = Some((bi, pi));
                                            }
                                            ui.end_row();
                                        }
                                    }
                                });
                        });
                }
                if let (Some((bi, pi)), Some(draft)) = (to_remove, self.profile_edit_draft.as_mut()) {
                    if let Some(band) = draft.bands.get_mut(bi) {
                        if pi < band.calling.len() {
                            band.calling.remove(pi);
                        }
                    }
                }

                ui.add_space(4.0);
                ui.label(RichText::new("Add Calling Preset").strong().size(12.0));
                ui.horizontal_wrapped(|ui| {
                    egui::ComboBox::from_id_salt("profile_add_band")
                        .width(64.0)
                        .selected_text(&self.profile_edit_new_band)
                        .show_ui(ui, |ui| {
                            for b in &band_names {
                                ui.selectable_value(&mut self.profile_edit_new_band, b.clone(), b);
                            }
                        });
                    ui.add(
                        egui::TextEdit::singleline(&mut self.profile_edit_new_label)
                            .desired_width(90.0)
                            .hint_text("Label (80m Net)"),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.profile_edit_new_mhz)
                            .desired_width(78.0)
                            .hint_text("MHz (3.608)"),
                    );
                    ui.checkbox(&mut self.profile_edit_new_narrow, "500 Hz");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.profile_edit_new_note)
                            .desired_width(110.0)
                            .hint_text("Note (optional)"),
                    );
                    if ui.small_button("+ Add").clicked() {
                        match self.profile_edit_new_mhz.trim().parse::<f64>() {
                            Ok(mhz) if mhz.is_finite() && mhz > 0.1 && mhz < 1500.0 => {
                                let hz = (mhz * 1e6).round() as u64;
                                let lbl = if self.profile_edit_new_label.trim().is_empty() {
                                    format!(
                                        "{}{}",
                                        self.profile_edit_new_band,
                                        if self.profile_edit_new_narrow { " N" } else { "" }
                                    )
                                } else {
                                    self.profile_edit_new_label.trim().to_owned()
                                };
                                if let Some(draft) = self.profile_edit_draft.as_mut() {
                                    if let Some(band) = draft
                                        .bands
                                        .iter_mut()
                                        .find(|b| b.band == self.profile_edit_new_band)
                                    {
                                        band.calling.push(CallingPreset {
                                            label: lbl,
                                            dial_hz: hz,
                                            mode: if self.profile_edit_new_narrow {
                                                CallingMode::Narrow
                                            } else {
                                                CallingMode::Wide
                                            },
                                            carrier_hz: None,
                                            note: self.profile_edit_new_note.trim().to_owned(),
                                        });
                                        self.profile_edit_new_label.clear();
                                        self.profile_edit_new_mhz.clear();
                                        self.profile_edit_new_note.clear();
                                        self.profile_edit_feedback = None;
                                    } else {
                                        self.profile_edit_feedback = Some(format!(
                                            "Band {} not found in profile",
                                            self.profile_edit_new_band
                                        ));
                                    }
                                }
                            }
                            _ => {
                                self.profile_edit_feedback =
                                    Some("Enter a valid dial frequency in MHz (e.g. 3.608).".into());
                            }
                        }
                    }
                });

                if let Some(msg) = &self.profile_edit_feedback {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(msg)
                            .size(11.5)
                            .color(Color32::from_rgb(255, 145, 130)),
                    );
                }

                ui.separator();
                ui.horizontal(|ui| {
                    if ui
                        .button(RichText::new("Save & Activate Custom Profile").strong())
                        .clicked()
                    {
                        if let Some(base) = &self.profile_edit_draft {
                            match base.clone_as_custom(&self.profile_edit_id, &self.profile_edit_name)
                            {
                                Ok(custom_prof) => match self.ctrl.save_custom_profile(custom_prof.clone()) {
                                    Ok(_) => {
                                        let _ = self.ctrl.set_bandplan_profile(&custom_prof.id);
                                        save_and_close = true;
                                    }
                                    Err(e) => {
                                        self.profile_edit_feedback = Some(e);
                                    }
                                },
                                Err(e) => {
                                    self.profile_edit_feedback = Some(e.to_string());
                                }
                            }
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        save_and_close = true;
                    }
                });
            });
        self.show_profile_modal = open && !save_and_close;
    }

    fn show_incoming_qsy_dialog(&mut self, ctx: &egui::Context) {
        let prompt = self.ctrl.state.lock().unwrap().pending_qsy.clone();
        let Some(p) = prompt else {
            return;
        };
        let mut decided = false;
        egui::Window::new("Incoming Coordinated CAT QSY Request")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                let fb = p.from_band.as_deref().unwrap_or("?");
                let tb = p.to_band.as_deref().unwrap_or("?");
                ui.label(
                    RichText::new(format!(
                        "{} proposes coordinated QSY: {:.4} MHz ({fb}) -> {:.4} MHz ({tb})",
                        p.peer,
                        p.from_hz / 1e6,
                        p.to_hz / 1e6
                    ))
                    .strong(),
                );
                ui.label(format!(
                    "Mode: {}  |  Atomic fallback rollback: {} s",
                    if p.narrow { "500 Hz Narrow" } else { "Wide" },
                    p.fallback_sec
                ));
                if let Some(ref r) = p.reason {
                    if !r.is_empty() {
                        ui.label(format!("Reason: {r}"));
                    }
                }
                if p.is_cross_band {
                    ui.colored_label(
                        Color32::from_rgb(255, 200, 90),
                        format!(
                            "Cross-band QSY ({fb} -> {tb}): verify your antenna/ATU supports {tb} before accepting."
                        ),
                    );
                }
                if let Some(ref adv) = p.advisory {
                    ui.colored_label(
                        Color32::from_rgb(255, 165, 95),
                        format!("Bandplan advisory: {adv}"),
                    );
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .button(RichText::new("Accept QSY").strong().color(Color32::from_rgb(120, 240, 160)))
                        .clicked()
                    {
                        self.ctrl.respond_qsy(true, Some(p.qid));
                        decided = true;
                    }
                    if ui.button("Decline").clicked() {
                        self.ctrl.respond_qsy(false, Some(p.qid));
                        decided = true;
                    }
                });
            });
        if decided {
            self.ctrl.state.lock().unwrap().pending_qsy = None;
        }
    }

    fn show_outbound_qsy_confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(p) = self.qsy_confirm_modal.clone() else {
            return;
        };
        let mut close = false;
        egui::Window::new("Confirm Cross-Band / Advisory Coordinated QSY")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(RichText::new(&p.message).color(Color32::from_rgb(255, 210, 110)));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .button(RichText::new("Confirm & Propose QSY").strong())
                        .clicked()
                    {
                        self.ctrl.propose_qsy(
                            p.freq_hz,
                            p.fallback_sec,
                            p.narrow,
                            p.reason.clone(),
                            true,
                        );
                        close = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if close {
            self.qsy_confirm_modal = None;
        }
    }

    fn show_profile_overwrite_confirm(&mut self, ctx: &egui::Context) {
        let Some((id, src)) = self.pending_profile_overwrite.clone() else {
            return;
        };
        let mut open = true;
        let mut done = false;
        egui::Window::new("Overwrite Existing Custom Profile?")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(420.0)
            .show(ctx, |ui| {
                ui.label(format!(
                    "A custom bandplan profile with ID '{id}' already exists."
                ));
                ui.label(
                    RichText::new(format!("Source file: {}", src.display()))
                        .size(11.0)
                        .color(Color32::from_rgb(165, 190, 215)),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .button(RichText::new("Overwrite Custom Profile").strong())
                        .clicked()
                    {
                        match self.ctrl.import_profile_file(&src, true) {
                            Ok((p, dest)) => {
                                self.ctrl.state.lock().unwrap().set_last_notice(format!(
                                    "Overwrote custom profile {} ({}) -> {}",
                                    p.name,
                                    p.id,
                                    dest.display()
                                ));
                            }
                            Err(e) => {
                                self.ctrl.state.lock().unwrap().last_notice =
                                    Some(format!("Profile import failed: {e}"));
                            }
                        }
                        done = true;
                    }
                    if ui.button("Cancel").clicked() {
                        done = true;
                    }
                });
            });
        if !open || done {
            self.pending_profile_overwrite = None;
        }
    }

    /// Dock the TX queue panel at the bottom of `ui`; the caller lays out its columns in what remains.
    fn show_tx_queues_bottom(&mut self, ui: &mut egui::Ui, id_salt: &str) {
        let scroll_max_h = txq_scroll_max_height(ui.available_height());
        let _resp = egui::Panel::bottom(("txq_bottom", id_salt))
            .resizable(false)
            .show_separator_line(true)
            .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(0, 4)))
            .show(ui, |ui| self.show_tx_queues_panel(ui, id_salt, scroll_max_h));
        #[cfg(test)]
        ui.ctx().data_mut(|d| {
            d.insert_temp(egui::Id::unique(("txq_rect", id_salt)), _resp.response.rect);
        });
    }

    /// Pending TX queue and Sent TX list, shown in both Chat & Files and Rapid QSO.
    fn show_tx_queues_panel(&mut self, ui: &mut egui::Ui, id_salt: &str, scroll_max_h: f32) {
        let (pending, history, tx_hold, timeout) = {
            let st = self.ctrl.state.lock().unwrap();
            match st.link_status.as_ref() {
                Some(ls) => (
                    ls.tx_pending.clone(),
                    ls.tx_history.clone(),
                    ls.tx_hold,
                    ls.tx_expire_sec.unwrap_or(0.0),
                ),
                None => (Vec::new(), Vec::new(), false, 0.0),
            }
        };
        let active = !pending.is_empty() || tx_hold;
        let was_active = self.txq_was_active.insert(id_salt.to_owned(), active).unwrap_or(false);
        let sent_count = history.iter().filter(|h| h.state == "sent").count();
        let dropped_count = history
            .iter()
            .filter(|h| matches!(h.state.as_str(), "expired" | "canceled" | "failed"))
            .count();
        let hist_summary = if dropped_count > 0 {
            format!("Sent ({sent_count})   ·   Dropped/Failed ({dropped_count})")
        } else {
            format!("Sent ({sent_count})")
        };
        egui::CollapsingHeader::new(
            RichText::new(format!(
                "Pending TX ({}){}   ·   {}",
                pending.len(),
                if tx_hold { "   ⏸ TX HOLD" } else { "" },
                hist_summary,
            ))
            .strong(),
        )
        .id_salt(("tx_queues", id_salt))
        .default_open(active)
        .open(txq_force_open(was_active, active))
        .show(ui, |ui| {
            ui.columns(2, |cols| {
                cols[0].horizontal(|ui| {
                    ui.label(RichText::new("Pending TX").strong());
                    if pending.iter().any(|p| p.state != "sending") && ui.small_button("Cancel All").clicked() {
                        self.ctrl.cancel_pending_tx(None, None);
                    }
                    if timeout <= 0.0 {
                        ui.label(
                            RichText::new("no auto-expire: waiting messages stay until the channel clears or you Cancel")
                                .small()
                                .color(Color32::from_rgb(140, 150, 165)),
                        );
                    } else {
                        ui.label(RichText::new(format!("held items auto-expire after {timeout:.0} s")).small());
                    }
                });
                egui::ScrollArea::vertical()
                    .id_salt(("tx_pending", id_salt))
                    .max_height(scroll_max_h)
                    .show(&mut cols[0], |ui| {
                        if pending.is_empty() {
                            ui.label(RichText::new("Nothing pending.").color(Color32::from_rgb(140, 150, 165)));
                        }
                        for item in &pending {
                            ui.horizontal_wrapped(|ui| {
                                let (txt, col) = pending_state_style(item);
                                ui.label(RichText::new(txt).strong().color(col));
                                let cd = pending_wait_note(item);
                                ui.label(
                                    RichText::new(format!(
                                        "{} seq={} {} {} B{}",
                                        item.kind, item.seq, item.gear, item.bytes, cd
                                    ))
                                    .monospace(),
                                );
                                if item.state != "sending" && ui.small_button("Cancel").clicked() {
                                    self.ctrl.cancel_pending_tx(Some(item.seq), Some(item.kind.clone()));
                                }
                            });
                        }
                    });

                cols[1].label(RichText::new("Recent TX log").strong());
                egui::ScrollArea::vertical()
                    .id_salt(("tx_history", id_salt))
                    .max_height(scroll_max_h)
                    .stick_to_bottom(true)
                    .show(&mut cols[1], |ui| {
                        let rows: Vec<_> = history
                            .iter()
                            .filter(|h| matches!(h.state.as_str(), "sent" | "expired" | "canceled" | "failed"))
                            .collect();
                        if rows.is_empty() {
                            ui.label(RichText::new("Nothing sent yet.").color(Color32::from_rgb(140, 150, 165)));
                        }
                        for h in rows {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(&h.utc).monospace().size(10.5).color(Color32::from_rgb(105, 120, 140)));
                                let (txt, col) = tx_state_style(&h.state, &h.reason);
                                ui.label(RichText::new(txt).strong().color(col));
                                let dur = h.dur_sec.map(|d| format!(" {d:.2}s")).unwrap_or_default();
                                let why = if h.reason.is_empty() { String::new() } else { format!(" — {}", h.reason) };
                                ui.label(RichText::new(format!("{} seq={} {} {} B{}{}", h.kind, h.seq, h.gear, h.bytes, dur, why)).monospace());
                            });
                        }
                    });
            });
        });
    }

}

/// Open the TX queue panel once when something becomes pending (or TX Hold turns on), then leave it
/// to the operator. egui's `default_open` alone only applies before the header's state is first saved.
fn txq_force_open(was_active: bool, active: bool) -> Option<bool> {
    (active && !was_active).then_some(true)
}

fn is_narrow_gear_id(gear: &str) -> bool {
    matches!(gear.trim(), "G0" | "N1" | "N2" | "N3")
}

/// Issue #70: keep Chat & Files' gear selector aligned with live `narrow_only` mode so switching
/// to a 500 Hz calling preset (with Auto-narrow enabled) or clicking "Switch to 500 Hz Narrow"
/// immediately switches `G1`–`G7` -> `N1` instead of letting Send CQ / Connect fail a regulatory
/// check, and restores the previous wide gear when switching back to Wide mode.
fn sync_connect_gear_for_mode(
    connect_gear: &mut String,
    last_wide_gear: &mut String,
    last_narrow_only: &mut bool,
    narrow_only: bool,
) {
    if narrow_only {
        if !*last_narrow_only {
            // Remember the Wide-mode pick, even a manual narrow one (e.g. N2), for the way back.
            *last_wide_gear = connect_gear.clone();
        }
        if !is_narrow_gear_id(connect_gear) {
            *connect_gear = "N1".to_owned();
        }
    } else if *last_narrow_only && is_narrow_gear_id(connect_gear) {
        *connect_gear = last_wide_gear.clone();
    }
    *last_narrow_only = narrow_only;
}

/// Rapid QSO bar gear: the shared `ohf_app::rapid_qso_gear` rule with the GUI's Wide default `G2`.
fn rapid_qso_gear(narrow_only: bool, active_slot_hz: f32) -> String {
    ohf_app::rapid_qso_gear(narrow_only, active_slot_hz, "G2")
}

fn effective_tx_carrier_hz(gear: &str, active_slot: f32) -> f32 {
    match gear.trim().to_ascii_uppercase().as_str() {
        "G0" | "N1" | "N2" | "N3" => active_slot,
        _ => USB_CARRIER_HZ,
    }
}

/// Audio device row for Setup: a drop-down of detected devices plus a free-text field.
///
/// The drop-down stores the stable `"<name>, <host API>"` id. The text field accepts any part of
/// a device name (case-insensitive, every word must match, as python-sounddevice does), which Linux
/// ALSA users need because the `(hw:N,M)` part of the full name changes on replug or reboot.
fn audio_device_picker(
    ui: &mut egui::Ui,
    salt: &str,
    value: &mut String,
    list: &[ohf_proto::AudioDeviceInfo],
    probing: bool,
) {
    use ohf_app::audio_select::{self as asel, AudioSelection};
    let sel = asel::resolve_audio_selection(value, list);
    // While probing, or when nothing was listed, we can't tell whether the device exists:
    // show what's saved without claiming "(not found)".
    let unknown = probing || list.is_empty();
    let missing = !unknown && matches!(sel, AudioSelection::Missing { .. });
    let text = if unknown && !value.trim().is_empty() {
        if probing {
            format!("{} (checking...)", value.trim())
        } else {
            value.trim().to_string()
        }
    } else {
        asel::audio_selection_text(value, list)
    };
    let warn = Color32::from_rgb(255, 170, 80);
    ui.vertical(|ui| {
        egui::ComboBox::from_id_salt(salt)
            .width(420.0)
            .selected_text(if missing { RichText::new(text).color(warn) } else { RichText::new(text) })
            .show_ui(ui, |ui| {
                if ui.selectable_label(value.trim().is_empty(), "Default device").clicked() {
                    value.clear();
                }
                for d in list {
                    let id = asel::stable_id_in(d, list);
                    let selected = matches!(&sel, AudioSelection::Found { id: sid, .. } if *sid == id);
                    if ui.selectable_label(selected, asel::device_label_in(d, list)).clicked() {
                        *value = id;
                    }
                }
            });
        egui::CollapsingHeader::new("Enter a device name manually")
            .id_salt((salt, "manual"))
            .default_open(missing)
            .show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Device name:").size(11.0));
            ui.add(
                egui::TextEdit::singleline(value)
                    .desired_width(300.0)
                    .hint_text("e.g. USB Audio CODEC"),
            )
            .on_hover_text(
                "Any part of the device name; case doesn't matter and every word must match. \
                 On Linux PipeWire you can pick a WirePlumber device above or type its name \
                 (e.g. \"FTdx10\"). On Linux ALSA use the stable part (\"USB Audio CODEC\"), \
                 not the (hw:N,M) card number, which changes after a replug or reboot.",
            );
        });
            });
        if missing {
            ui.label(
                RichText::new(asel::missing_hint(value, list))
                    .size(11.0)
                    .color(warn),
            );
        }
    });
}

fn open_in_file_manager(path: &str) {
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(path).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("explorer").arg(path).spawn();
}

fn pill(ui: &mut egui::Ui, text: &str, bg: Color32, fg: Color32) -> egui::Response {
    egui::Frame::new()
        .fill(bg)
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(RichText::new(text).monospace().strong().size(11.0).color(fg))
                    .extend(),
            );
        })
        .response
}

/// CAT health fields copied out of `LinkStatus` for display.
#[derive(Debug, Clone, PartialEq)]
struct CatStatus {
    live: Option<bool>,
    model: Option<i64>,
    name: Option<String>,
}

impl From<&ohf_proto::LinkStatus> for CatStatus {
    fn from(s: &ohf_proto::LinkStatus) -> Self {
        Self {
            live: s.cat_live,
            model: s.cat_rig_model,
            name: s.cat_rig_name.clone(),
        }
    }
}

/// A short warning when CAT is down or rigctld is driving Hamlib's Dummy rig; `None` when fine.
fn cat_problem(cat: Option<&CatStatus>) -> Option<(String, Color32)> {
    let cat = cat?;
    if cat.live == Some(false) {
        return Some(("CAT disconnected".into(), Color32::from_rgb(255, 120, 110)));
    }
    if cat.model.is_some_and(ohf_app::config::is_hamlib_dummy_model) {
        return Some((
            "CAT: Dummy rig".into(),
            Color32::from_rgb(255, 170, 80),
        ));
    }
    None
}

fn cat_problem_help(cat: Option<&CatStatus>) -> String {
    match cat {
        Some(c) if c.live == Some(false) => "The modem can't read the dial over CAT. Check that rigctld (or FLRIG) \
             is running and the host/port in Setup match. The frequency is hidden rather than shown stale."
            .into(),
        Some(c) if c.model.is_some_and(ohf_app::config::is_hamlib_dummy_model) => format!(
            "rigctld is running Hamlib's Dummy rig, not your radio: model {} ({}). Start rigctld with your radio's model, \
             e.g. -m 2036 -r 127.0.0.1:60000 for FlexRadio SmartSDR CAT, or tick 'Start rigctld for me' in Setup.",
            c.model.unwrap_or_default(),
            c.name.as_deref().unwrap_or("Dummy")
        ),
        _ => String::new(),
    }
}

/// Bundled or PATH rigctld, looked up once per GUI run.
fn bundled_rigctld() -> Option<&'static std::path::Path> {
    static FOUND: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    FOUND.get_or_init(ohf_app::supervisor::find_rigctld_exe).as_deref()
}

#[cfg(test)]
mod pending_tx_ui_tests {
    use super::*;
    use ohf_proto::TxQueueItem;

    fn item(state: &str, reason: &str, held: f64, left: Option<f64>) -> TxQueueItem {
        TxQueueItem {
            kind: "DGRAM/CHAT".into(),
            seq: 7,
            gear: "G4".into(),
            bytes: 12,
            state: state.into(),
            reason: reason.into(),
            held_sec: held,
            expires_in_sec: left,
        }
    }

    #[test]
    fn no_expiry_waiting_item_shows_no_countdown_but_elapsed_wait() {
        let it = item("waiting", "channel busy", 125.0, None);
        assert_eq!(pending_state_style(&it).0, "⏸ Waiting for clear channel (no expiry)");
        assert_eq!(pending_wait_note(&it), "  waited 2m 05s");
        assert!(!pending_wait_note(&it).contains("expires"));
    }

    #[test]
    fn tx_hold_item_without_expiry_says_so() {
        let it = item("waiting", "TX Hold", 8.0, None);
        assert_eq!(pending_state_style(&it).0, "⏸ Held by TX Hold (no expiry)");
        assert_eq!(pending_wait_note(&it), "  waited 8s");
    }

    #[test]
    fn countdown_shown_only_when_an_expiry_is_set() {
        let it = item("waiting", "channel busy", 4.0, Some(26.0));
        assert_eq!(pending_state_style(&it).0, "⏸ Waiting (channel busy)");
        assert_eq!(pending_wait_note(&it), "  expires in 26s");
    }

    #[test]
    fn queued_and_sending_rows_have_no_wait_note() {
        assert_eq!(pending_wait_note(&item("queued", "", 0.0, None)), "");
        assert_eq!(pending_wait_note(&item("sending", "", 0.0, None)), "");
    }

    #[test]
    fn elapsed_formatting() {
        assert_eq!(fmt_elapsed(0.0), "0s");
        assert_eq!(fmt_elapsed(59.4), "59s");
        assert_eq!(fmt_elapsed(60.0), "1m 00s");
        assert_eq!(fmt_elapsed(3725.0), "62m 05s");
    }

    #[test]
    fn chat_send_box_never_overlaps_pending_tx_panel() {
        // Regression test for #46: with a full chat log and Pending TX/Sent either
        // collapsed or expanded across compact and normal heights, the Send TextEdit
        // must stay strictly above the bottom Pending TX / Sent panel.
        for expanded in [false, true] {
            for tab_height in [220.0_f32, 300.0, 450.0] {
                let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
                let ctrl = Arc::new(AppController::with_profile(
                    ohf_app::ClientConfig::default(),
                    None,
                    wake,
                ));
                {
                    let mut st = ctrl.state.lock().unwrap();
                    crate::demo_seed::seed_demo_state(&mut st);
                    for i in 0..40_u64 {
                        st.chat.push_back(ohf_app::ChatMessage {
                            id: 1000 + i,
                            utc: Utc::now(),
                            from: "W7AW".into(),
                            text: format!("Test chat line #{i} filling the scrollback buffer"),
                            is_local: i % 2 == 0,
                            is_system: false,
                            tx_seq: None,
                            tx_status: None,
                            reply_callsign: None,
                            reply_carrier_hz: None,
                            rf_freq_hz: Some(14_146_500.0),
                        });
                    }
                    if let Some(ls) = st.link_status.as_mut() {
                        if expanded {
                            ls.tx_pending = vec![item("waiting", "channel busy", 12.0, None)];
                        } else {
                            ls.tx_pending.clear();
                        }
                        ls.tx_history = vec![ohf_proto::TxHistoryItem {
                            utc: "2026-12-12T21:00:00Z".into(),
                            state: "sent".into(),
                            kind: "DGRAM/CHAT".into(),
                            seq: 1,
                            gear: "G4".into(),
                            bytes: 24,
                            held_sec: 0.0,
                            dur_sec: Some(0.85),
                            reason: String::new(),
                        }];
                    }
                }
                let mut app = OhfGuiApp::new(ctrl, Some(PathBuf::from("/tmp/ohf-test-capture")));
                let ctx = egui::Context::default();
                for _ in 0..3 {
                    let input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(1240.0, tab_height),
                        )),
                        ..Default::default()
                    };
                    let mut out = ctx.run_ui(input, |ui| {
                        egui::CentralPanel::default().show(ui, |ui| {
                            app.show_chat_files_tab(ui);
                        });
                    });
                    out.textures_delta.clear();
                }
                let send_rect = ctx
                    .read_response(egui::Id::unique("chat_send_input"))
                    .expect("chat_send_input should have a layout rect")
                    .rect;
                let txq_rect: egui::Rect = ctx
                    .data(|d| d.get_temp(egui::Id::unique(("txq_rect", "chat"))))
                    .expect("txq_bottom should record its layout rect");
                assert!(
                    txq_rect.height() >= 18.0,
                    "expanded={expanded} tab_height={tab_height}: txq_bottom panel should be visible ({txq_rect:?})"
                );
                assert!(
                    send_rect.top() >= 0.0 && send_rect.height() >= 16.0,
                    "expanded={expanded} tab_height={tab_height}: send box rect invalid ({send_rect:?})"
                );
                assert!(
                    send_rect.bottom() <= txq_rect.top() + 0.5,
                    "expanded={expanded} tab_height={tab_height}: Send box ({send_rect:?}) overlaps Pending TX/Sent panel ({txq_rect:?})"
                );
            }
        }
    }

    #[test]
    fn right_edge_controls_fit_inside_window_at_min_and_default_widths() {
        for win_w in [920.0_f32, 1240.0] {
            let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
            let ctrl = Arc::new(AppController::with_profile(
                ohf_app::ClientConfig::default(),
                None,
                wake,
            ));
            {
                let mut st = ctrl.state.lock().unwrap();
                crate::demo_seed::seed_demo_state(&mut st);
            }
            let mut app = OhfGuiApp::new(ctrl, Some(PathBuf::from("/tmp/ohf-test-capture")));
            let ctx = egui::Context::default();
            for tab in [ActiveTab::ChatFiles, ActiveTab::RapidQso] {
                app.tab = tab;
                let mut max_right = 0.0_f32;
                let mut panel_right = win_w;
                for _ in 0..3 {
                    let input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(win_w, 820.0),
                        )),
                        ..Default::default()
                    };
                    let mut out = ctx.run_ui(input, |ui| {
                        app.show_top_hud(ui);
                        let resp = egui::CentralPanel::default().show(ui, |ui| {
                            let avail_right = ui.max_rect().right();
                            crate::rf_deck::show_rf_deck(ui, &app.ctrl, app.deck_height);
                            ui.separator();
                            match app.tab {
                                ActiveTab::ChatFiles => app.show_chat_files_tab(ui),
                                ActiveTab::RapidQso => app.show_rapid_qso_tab(ui),
                                _ => {}
                            }
                            (ui.min_rect().right(), avail_right)
                        });
                        max_right = resp.inner.0;
                        panel_right = resp.inner.1;
                    });
                    out.textures_delta.clear();
                }
                assert!(
                    max_right <= panel_right + 0.5,
                    "tab={tab:?} win_w={win_w}: content right edge {max_right:.1} overflows inner right margin {panel_right:.1}"
                );
            }
        }
    }
}

#[cfg(test)]
mod cat_ui_tests {
    use super::*;

    #[test]
    fn txq_panel_opens_once_when_work_appears() {
        assert_eq!(txq_force_open(false, true), Some(true));
        assert_eq!(txq_force_open(true, true), None, "operator may collapse it while items stay pending");
        assert_eq!(txq_force_open(true, false), None);
        assert_eq!(txq_force_open(false, false), None);
    }

    #[test]
    fn cat_problem_flags_disconnect_and_dummy_only() {
        let ok = CatStatus { live: Some(true), model: Some(2036), name: None };
        assert!(cat_problem(Some(&ok)).is_none());
        let none = CatStatus { live: None, model: None, name: None };
        assert!(cat_problem(Some(&none)).is_none());
        let down = CatStatus { live: Some(false), model: None, name: None };
        assert_eq!(cat_problem(Some(&down)).unwrap().0, "CAT disconnected");
        let dummy = CatStatus { live: Some(true), model: Some(1), name: Some("Hamlib Dummy".into()) };
        let (short, _) = cat_problem(Some(&dummy)).unwrap();
        assert!(short.contains("Dummy"));
        assert!(short.len() <= 20, "top-bar label must stay short: {short}");
        assert!(cat_problem_help(Some(&dummy)).contains("not your radio"));
    }

    #[test]
    fn tx_gain_stepping_rounds_and_clamps_cleanly() {
        assert_eq!(step_tx_gain(0.80, 1), 0.81);
        assert_eq!(step_tx_gain(0.80, -1), 0.79);
        assert_eq!(step_tx_gain(0.05, -1), 0.05);
        assert_eq!(step_tx_gain(1.00, 1), 1.01);
        assert_eq!(step_tx_gain(5.00, 1), 5.00);
        // Guard against binary floating-point drift over repeated 0.01 steps.
        let mut g = 0.05f32;
        for _ in 0..95 {
            g = step_tx_gain(g, 1);
        }
        assert_eq!(g, 1.00);
    }

    #[test]
    fn parse_qsy_input_handles_mhz_khz_hz_and_bands() {
        use ohf_app::parse_qsy_input_hz;
        assert_eq!(parse_qsy_input_hz("14.115"), Some(14_115_000.0));
        assert_eq!(parse_qsy_input_hz("14.115 MHz"), Some(14_115_000.0));
        assert_eq!(parse_qsy_input_hz("7088"), Some(7_088_000.0));
        assert_eq!(parse_qsy_input_hz("7088 kHz"), Some(7_088_000.0));
        assert_eq!(parse_qsy_input_hz("14115000"), Some(14_115_000.0));
        assert_eq!(parse_qsy_input_hz("14115000Hz"), Some(14_115_000.0));
        assert_eq!(parse_qsy_input_hz("20m"), Some(14_145_000.0));
        assert_eq!(parse_qsy_input_hz("40M"), Some(7_088_000.0));
        assert_eq!(parse_qsy_input_hz("160m"), Some(1_845_000.0));
        assert_eq!(parse_qsy_input_hz("80m"), Some(3_581_000.0));
        assert_eq!(parse_qsy_input_hz("60m"), Some(5_357_000.0));
        assert_eq!(parse_qsy_input_hz("60m ch1"), Some(5_330_500.0));
        assert_eq!(parse_qsy_input_hz("60m5"), Some(5_403_500.0));
        assert_eq!(parse_qsy_input_hz("17m"), Some(18_095_000.0));
        assert_eq!(parse_qsy_input_hz("15m"), Some(21_165_000.0));
        assert_eq!(parse_qsy_input_hz("12m"), Some(24_908_000.0));
        assert_eq!(parse_qsy_input_hz("6m"), Some(50_330_000.0));
        assert_eq!(parse_qsy_input_hz(""), None);
        assert_eq!(parse_qsy_input_hz("abc"), None);
        assert_eq!(parse_qsy_input_hz("-7.088"), None);
        assert_eq!(parse_qsy_input_hz("2000 MHz"), None);
    }

    #[test]
    fn gui_parity_contract_supports_every_ui_feature() {
        let (supported, adapted, gui_only) = ohf_app::verify_frontend_parity::<GuiParity>();
        assert_eq!(supported, UiFeature::ALL.len());
        assert_eq!(adapted, 0);
        assert_eq!(gui_only, 0);
    }

    #[test]
    fn qsy_bar_has_80m_preset_at_3581_matching_typed_preset() {
        use ohf_app::parse_qsy_input_hz;
        let us = ohf_proto::builtin_profile("us-fcc").unwrap();
        let b80 = us
            .all_calling_presets()
            .into_iter()
            .find(|(_, c)| c.label == "80m")
            .map(|(_, c)| c.dial_hz as f64);
        assert_eq!(b80, Some(3_581_000.0));
        // Preset and typed band name agree.
        assert_eq!(parse_qsy_input_hz("80m"), b80);
        assert_eq!(
            parse_qsy_input_for_profile("80m", &us),
            Some((3_581_000.0, Some(CallingMode::Wide)))
        );
        // 3.585-3.600 MHz is the 80 m Winlink ACDS segment; the calling dial must be below it.
        assert!(b80.unwrap() < 3_585_000.0);

        // UK/RSGB splits 80m Wide (3.635 MHz, above 3.600-3.620 ACDS & 3.630 DV) and 80m Narrow+OHFD (3.585 MHz).
        let uk = ohf_proto::builtin_profile("uk-rsgb").unwrap();
        assert_eq!(
            parse_qsy_input_for_profile("80m", &uk),
            Some((3_635_000.0, Some(CallingMode::Wide)))
        );
        assert_eq!(
            parse_qsy_input_for_profile("80m n", &uk),
            Some((3_585_000.0, Some(CallingMode::Narrow)))
        );
    }

    #[test]
    fn sync_connect_gear_switches_between_wide_and_narrow_on_preset_mode_change_issue_70() {
        let mut gear = "G2".to_owned();
        let mut last_wide = "G2".to_owned();
        let mut was_narrow = false;

        // Switching to a 500 Hz preset flips narrow_only -> true: wide G2 snaps to N1.
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, true);
        assert_eq!(gear, "N1");
        assert_eq!(last_wide, "G2");
        assert!(was_narrow);

        // Operator chooses N2 while narrow: must stay N2 across frames.
        gear = "N2".to_owned();
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, true);
        assert_eq!(gear, "N2");

        // Switching back to a Wide preset flips narrow_only -> false: restores saved wide G2.
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, false);
        assert_eq!(gear, "G2");
        assert!(!was_narrow);

        // Manual narrow pick while in Wide mode is preserved (not overridden).
        gear = "N2".to_owned();
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, false);
        assert_eq!(gear, "N2");

        // ...including across a Wide -> Narrow -> Wide round trip: N2 comes back, not G2.
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, true);
        assert_eq!(gear, "N2");
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, false);
        assert_eq!(gear, "N2");

        // A wide pick made after that round trip is again restored after the next one.
        gear = "G5".to_owned();
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, false);
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, true);
        assert_eq!(gear, "N1");
        sync_connect_gear_for_mode(&mut gear, &mut last_wide, &mut was_narrow, false);
        assert_eq!(gear, "G5");
    }

    #[test]
    fn rapid_qso_gear_defaults_to_rugged_n1_on_narrow_mode_or_narrow_slots() {
        assert_eq!(rapid_qso_gear(false, USB_CARRIER_HZ), "G2");
        assert_eq!(rapid_qso_gear(true, USB_CARRIER_HZ), "N1");
        for slot in [600.0_f32, 1150.0, 1700.0, 2250.0] {
            assert_eq!(rapid_qso_gear(false, slot), "N1", "slot {slot} Hz must use N1");
            assert_eq!(rapid_qso_gear(true, slot), "N1", "narrow slot {slot} Hz must use N1");
        }
    }

    #[test]
    fn session_banner_spec_only_shows_for_active_sessions() {
        assert!(session_banner_spec("IDLE", None, "G2", 1800, Some(10.0)).is_none());
        assert!(session_banner_spec("DISCONNECTING", Some("K5MMI"), "G2", 1800, None).is_none());

        let (badge_c, detail_c, conn_c) =
            session_banner_spec("CONNECTING", Some("K5MMI"), "G2", 1800, None).unwrap();
        assert_eq!(badge_c, "CONNECTING");
        assert!(!conn_c);
        assert!(detail_c.contains("K5MMI"));

        let (badge_ok, detail_ok, conn_ok) =
            session_banner_spec("CONNECTED", Some("K5MMI"), "G4", 5400, Some(14.2)).unwrap();
        assert_eq!(badge_ok, "CONNECTED");
        assert!(conn_ok);
        assert!(detail_ok.contains("K5MMI") && detail_ok.contains("TX G4") && detail_ok.contains("+14.2 dB"));
    }
}

/// Build the global Top HUD session banner `(badge, detail_text, is_connected)` when in a session (#36).
fn session_banner_spec(
    state: &str,
    peer: Option<&str>,
    gear: &str,
    bps: u32,
    snr_db: Option<f32>,
) -> Option<(&'static str, String, bool)> {
    let p = peer.unwrap_or("PEER");
    match state {
        "CONNECTED" => {
            let mut detail = format!("In session with {p}  |  TX {gear} ({bps} bps)");
            if let Some(snr) = snr_db {
                detail.push_str(&format!("  |  RX SNR {snr:+.1} dB"));
            }
            Some(("CONNECTED", detail, true))
        }
        "CONNECTING" => Some((
            "CONNECTING",
            format!("Calling {p} ({gear}) — waiting for CONN_ACK..."),
            false,
        )),
        _ => None,
    }
}

/// Compiler-enforced parity contract for `ohf-gui`.
///
/// Must match every [`UiFeature`] exhaustively (no `_ =>` wildcard) so adding any
/// new operator feature to `ohf-app` forces both `ohf-gui` and `ohf-tui` to update.
#[allow(dead_code)]
pub struct GuiParity;

impl FrontendParity for GuiParity {
    fn frontend_name() -> &'static str {
        "ohf-gui"
    }

    fn support_for(feature: UiFeature) -> FeatureSupport {
        match feature {
            UiFeature::ConnectAndLinkControl => FeatureSupport::Supported("Chat & Files connect bar + Rapid QSO"),
            UiFeature::ChatAndDgrams => FeatureSupport::Supported("Chat & Files Stream #1 / DGRAM panel"),
            UiFeature::FileTransfer => FeatureSupport::Supported("Chat & Files Send / Inbox panel"),
            UiFeature::RapidQsoAndAutoCq => FeatureSupport::Supported("Rapid QSO (4-Slot) tab + Auto-CQ"),
            UiFeature::HeardListAndSpots => FeatureSupport::Supported("Rapid QSO Heard table + spot badges"),
            UiFeature::WinlinkTncMonitor => FeatureSupport::Supported("Winlink / Pat tab + KISS status"),
            UiFeature::CatQsyAndBandPresets => FeatureSupport::Supported("Top HUD QSY input + band presets"),
            UiFeature::RfSpectrumAndMeters => FeatureSupport::Supported("GPU spectrum, waterfall & audio meters"),
            UiFeature::IqConstellationPlot => FeatureSupport::Supported("RF Deck equalized IQ constellation plot"),
            UiFeature::CoachingAndChannelHealth => FeatureSupport::Supported("Top HUD pills + Channel Health card"),
            UiFeature::BeaconAndCwId => FeatureSupport::Supported("Setup/HUD Beacon TX & Part 97 CW ID"),
            UiFeature::PendingTxQueueControl => FeatureSupport::Supported("Chat & Files Pending TX / Sent panel"),
            UiFeature::SetupAndRigConfig => FeatureSupport::Supported("Setup & Calibration tab"),
            UiFeature::AdifQsoLogging => FeatureSupport::Supported("Rapid QSO Log QSO + ADIF 3.1.4 export"),
            UiFeature::QslCardVisualPreview => FeatureSupport::Supported("QSL Card template visual PNG preview"),
            UiFeature::DiagnosticsBundleExport => FeatureSupport::Supported("Report Issue / Diagnostics .zip modal"),
            UiFeature::AutoUpdater => FeatureSupport::Supported("Top HUD Update pill + one-click modal"),
            UiFeature::SafetyHotkeysAbortHoldId => FeatureSupport::Supported("Top HUD Abort, TX Hold & ID Now buttons"),
            UiFeature::BandplanProfiles => FeatureSupport::Supported(
                "Setup regional profile picker, verified catalog sync, TOML import, Duplicate & Customize, and HUD bandplan coaching",
            ),
            UiFeature::RoundtableAndBulletins => FeatureSupport::Supported(
                "Roundtable tab (#TALKGROUP join/chat, attended 1-hop relay, FLAMP multicast bulletins & fills) + HUD NAV/CSMA pills",
            ),
            UiFeature::CoordinatedCatQsy => FeatureSupport::Supported(
                "Chat & Files Coord QSY bar (+5/-5/target + cross-band confirm modal), incoming QSY approval dialog, HUD QSY pill, and Setup auto_bands whitelist",
            ),
            UiFeature::PskReporterSpotting => FeatureSupport::Supported(
                "Setup & Calibration opt-in PSKReporter checkbox plus optional Antenna and Rig fields",
            ),
            UiFeature::DeepSnrOhfd => FeatureSupport::Supported(
                "Dedicated Deep-SNR (OHFD) tab with zoomed slow waterfall (0.78 Hz/bin, 1s/2s scroll), OHFD30/60/120 TX controls, heard table, IQ dump, Setup shortcut, and D waterfall overlay",
            ),
            UiFeature::IgateFanout => FeatureSupport::Supported(
                "Setup opt-in APRS-IS iGate, SondeHub Amateur & PSKReporter OHFD toggles + host/port, env-only passcode status badge, and live counters in Setup & Deep-SNR tab",
            ),
            UiFeature::PerBandTxGain => FeatureSupport::Supported(
                "Setup and Step 4 Digital TX Gain sliders save the gain for the active band; the saved gain is applied automatically on band change",
            ),
            UiFeature::OhfdTxDriveAndPower => FeatureSupport::Supported(
                "Deep-SNR tab OHFD Drive slider (0 to -30 dB) with Est. out readout and Payload Pwr dropdown (Auto / N/A / 28 table steps)",
            ),
            UiFeature::OhfdTxAbort => FeatureSupport::Supported(
                "Deep-SNR tab TX ACTIVE badge and red Stop TX button while an OHFD beacon is on air",
            ),
            UiFeature::RigNominalPower => FeatureSupport::Supported(
                "Setup Step 1 Rig Max / Nominal Power (dBm with watts readout and 5/10/25/50/100 W quick picks)",
            ),
        }
    }
}

/// Step Digital TX Gain in exact 0.01 increments clamped to `[0.05, 5.00]`.
fn step_tx_gain(cur: f32, steps: i32) -> f32 {
    let cents = ((cur * 100.0).round() as i32 + steps).clamp(5, 500);
    cents as f32 / 100.0
}

/// Digital TX Gain slider that retains keyboard focus after mouse adjustment so
/// Left/Right arrows (native `egui::Slider` step) and mouse scroll wheel (up/down)
/// make exact `0.01` fine adjustments without scrolling the enclosing Setup view.
/// Returns `(response, changed, force_immediate_send)`.
fn tx_gain_slider(ui: &mut egui::Ui, gain: &mut f32) -> (egui::Response, bool, bool) {
    let resp = ui
        .add(egui::Slider::new(gain, 0.05..=5.00).step_by(0.01))
        .on_hover_text("Linear amplitude multiplier: 1.00 = unity, maximum 5.00. Drag, or use Left/Right arrows or mouse wheel for 0.01 fine steps");

    // Keep keyboard focus on the slider after clicking or dragging it with the mouse.
    if resp.dragged() || resp.drag_stopped() || resp.clicked() {
        resp.request_focus();
    }

    let mut changed = resp.changed();
    // Keyboard arrow steps and drag releases should send immediately; continuous drags throttle.
    let mut force = changed && !resp.dragged();

    // Mouse scroll wheel (up/down) steps by exact +/-0.01 per detent while hovered or focused,
    // consuming vertical scroll so the Setup ScrollArea does not jump while tuning ALC.
    if resp.hovered() || resp.has_focus() {
        let mut wheel_steps: i32 = 0;
        ui.input_mut(|i| {
            i.events.retain(|ev| {
                if let egui::Event::MouseWheel { delta, .. } = ev {
                    if delta.y > 0.0 {
                        wheel_steps += 1;
                        return false;
                    } else if delta.y < 0.0 {
                        wheel_steps -= 1;
                        return false;
                    }
                }
                true
            });
            if wheel_steps != 0 {
                i.smooth_scroll_delta.y = 0.0;
            }
        });
        if wheel_steps != 0 {
            let next = step_tx_gain(*gain, wheel_steps);
            if (next - *gain).abs() > 1e-6 {
                *gain = next;
                changed = true;
                force = true;
            }
            resp.request_focus();
        }
    }

    (resp, changed, force)
}

/// `45s`, or `2m 05s` once it passes a minute.
fn fmt_elapsed(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s < 60 {
        format!("{s}s")
    } else {
        format!("{}m {:02}s", s / 60, s % 60)
    }
}

/// Label and color for a row in the Pending TX list. A waiting item with no expiry says so.
fn pending_state_style(item: &ohf_proto::TxQueueItem) -> (String, Color32) {
    if item.state == "waiting" && item.expires_in_sec.is_none() {
        let txt = if item.reason == "TX Hold" {
            "⏸ Held by TX Hold (no expiry)"
        } else {
            "⏸ Waiting for clear channel (no expiry)"
        };
        return (txt.into(), Color32::from_rgb(255, 200, 90));
    }
    tx_state_style(&item.state, &item.reason)
}

/// Trailing text for a Pending TX row: the expiry countdown when one is set, else the time waited so far.
fn pending_wait_note(item: &ohf_proto::TxQueueItem) -> String {
    match (item.expires_in_sec, item.state.as_str()) {
        (Some(left), _) => format!("  expires in {left:.0}s"),
        (None, "waiting") => format!("  waited {}", fmt_elapsed(item.held_sec)),
        _ => String::new(),
    }
}

/// Cap the Pending TX / Sent scroll areas proportionally on compact windows so expanding
/// the TX queue drawer never starves the Chat & Files / Rapid QSO columns above it.
fn txq_scroll_max_height(avail_h: f32) -> f32 {
    (avail_h * 0.28).clamp(48.0, 140.0)
}

/// Label and color for a TX item state.
fn tx_state_style(state: &str, reason: &str) -> (String, Color32) {
    match state {
        "queued" => ("⏳ Queued".into(), Color32::from_rgb(170, 185, 205)),
        "waiting" => (
            if reason == "TX Hold" { "⏸ Waiting (TX Hold)".into() } else { "⏸ Waiting (channel busy)".into() },
            Color32::from_rgb(255, 200, 90),
        ),
        "sending" => ("📡 Sending".into(), Color32::from_rgb(255, 120, 90)),
        "sent" => ("✔ Sent".into(), Color32::from_rgb(110, 230, 150)),
        "expired" => ("⌛ Expired".into(), Color32::from_rgb(255, 140, 80)),
        "canceled" => ("✖ Canceled".into(), Color32::from_rgb(190, 190, 200)),
        "failed" => ("⚠ Failed".into(), Color32::from_rgb(255, 100, 100)),
        other => (other.to_string(), Color32::GRAY),
    }
}
