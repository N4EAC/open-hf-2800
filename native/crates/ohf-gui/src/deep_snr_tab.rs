//! Dedicated Deep-SNR (`OHFD30` / `OHFD60` / `OHFD120`) operator tab:
//! zoomed slow-scrolling sub-band waterfall (`±100 Hz`, `0.78 Hz/bin`, `1 s` or `2 s/row`),
//! beacon/short-text TX controls, and scrollable OHFD heard/decodes table.

use std::sync::Arc;

use eframe::egui::{self, Align2, Color32, ColorImage, FontId, Pos2, Rect, RichText, Sense, Stroke, TextureHandle, TextureOptions, Vec2};
use ohf_app::{colormap_rgb, AppController, ColormapKind, OhfdRxRecord, OhfdTxPowerMode};
use ohf_proto::{
    dbm_to_watts, format_ohfd_drive_db, format_ohfd_power_dbm, format_power_watts,
    quantize_ohfd_power_dbm, u8_to_dbfs, OHFD_MAX_TX_BACKOFF_DB, OHFD_POWER_TABLE_DBM,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OhfdTxSchema {
    Beacon,
    ShortText,
}

pub struct DeepSnrTabState {
    pub tx_tier: String,
    pub tx_schema: OhfdTxSchema,
    pub tx_text: String,
    pub tx_offset_input: String,
    pub tx_offset_err: Option<String>,
    pub wf_tex: Option<TextureHandle>,
    last_uploaded_seq: u64,
    last_colormap: Option<ColormapKind>,
    last_ref_bits: u32,
    last_dyn_bits: u32,
    last_bins: usize,
    last_rows: usize,
    last_center_bits: u32,
    last_span_bits: u32,
}

impl Default for DeepSnrTabState {
    fn default() -> Self {
        Self {
            tx_tier: "OHFD30".to_owned(),
            tx_schema: OhfdTxSchema::Beacon,
            tx_text: String::new(),
            tx_offset_input: String::new(),
            tx_offset_err: None,
            wf_tex: None,
            last_uploaded_seq: u64::MAX,
            last_colormap: None,
            last_ref_bits: 0,
            last_dyn_bits: 0,
            last_bins: 0,
            last_rows: 0,
            last_center_bits: 0,
            last_span_bits: 0,
        }
    }
}

pub fn show_deep_snr_tab(
    ui: &mut egui::Ui,
    ctrl: &Arc<AppController>,
    tab: &mut DeepSnrTabState,
    center_input: &mut String,
    center_err: &mut Option<String>,
    is_connected: bool,
) {
    let mut deferred_cfg: Option<(Option<bool>, Option<f32>)> = None;
    let mut deferred_tx: Option<(String, bool, String, Option<f32>)> = None;
    let mut abort_tx_clicked = false;
    let mut deferred_backoff: Option<(f32, bool)> = None;
    let mut deferred_pwr_setting: Option<(OhfdTxPowerMode, Option<i8>)> = None;
    let mut dump_clicked = false;
    let mut clear_log_clicked = false;
    let mut clear_wf_clicked = false;
    let mut set_slow_factor: Option<usize> = None;

    let (
        mut enabled,
        cfg_center_hz,
        rx_count,
        tx_count,
        tx_active,
        scan_ms,
        last_err,
        log_path,
        spec_db,
        peak_db,
        wf_center_hz,
        wf_span_hz,
        wf_bins,
        wf_hist_rows,
        wf_total_rows,
        wf_row_sec,
        wf_slow_factor,
        wf_hz_per_bin,
        wf_tags,
        ref_db,
        dyn_db,
        colormap,
        peak_hold,
        records,
        igate_snap,
        rig_pwr_dbm,
        cfg_backoff_db,
        cfg_pwr_mode,
        cfg_fixed_pwr_dbm,
        auto_pwr_dbm,
        est_tx_watts,
    ) = {
        let st = ctrl.state.lock().unwrap();
        let ls = st.link_status.as_ref();
        let en = ls
            .and_then(|l| l.ohfd_enabled)
            .unwrap_or(st.config.ohfd_enabled);
        let chz = ls
            .and_then(|l| l.ohfd_center_hz)
            .unwrap_or(st.config.ohfd_center_hz);
        let recs: Vec<OhfdRxRecord> = st.ohfd_rx_log.iter().rev().cloned().collect();
        let wf = &st.ohfd_waterfall;
        (
            en,
            chz,
            ls.map(|l| l.ohfd_rx_count).unwrap_or(0),
            ls.map(|l| l.ohfd_tx_count).unwrap_or(0),
            ls.map(|l| l.ohfd_tx_active).unwrap_or(false),
            ls.and_then(|l| l.ohfd_last_scan_ms).unwrap_or(0.0),
            ls.and_then(|l| l.ohfd_last_error.clone()),
            ls.and_then(|l| l.ohfd_log_path.clone()),
            wf.spectrum_db.clone(),
            wf.peak_hold_db.clone(),
            wf.center_hz,
            wf.span_hz,
            wf.n_bins,
            wf.history_rows,
            wf.total_rows,
            wf.effective_row_sec(),
            wf.slow_factor,
            wf.hz_per_bin(),
            wf.tags.clone(),
            st.config.ref_level_db,
            st.config.dyn_range_db,
            st.config.colormap,
            st.config.peak_hold,
            recs,
            ls.map(|l| {
                (
                    l.igate_active.unwrap_or(false),
                    l.igate_aprs_sent,
                    l.igate_sondehub_sent,
                    l.igate_psk_forwarded,
                    l.igate_last_error.clone(),
                )
            }),
            st.config.pwr_dbm.min(60),
            st.config.ohfd_tx_backoff_db_clamped(),
            st.config.ohfd_tx_power_mode,
            quantize_ohfd_power_dbm(st.config.ohfd_tx_power_dbm.clamp(-30, 60)),
            st.config.auto_ohfd_tx_power_dbm(),
            st.config.estimated_ohfd_tx_watts(),
        )
    };

    // 1. Top Status & Sub-band Controls Strip
    ui.horizontal_wrapped(|ui| {
        if ui
            .checkbox(&mut enabled, "RX Listening")
            .on_hover_text("Enable or disable the parallel Deep-SNR OHFD30/60/120 background decoder")
            .changed()
        {
            deferred_cfg = Some((Some(enabled), None));
        }

        ui.separator();
        ui.label("Center (Hz):");
        let hz_resp = ui
            .add(
                egui::TextEdit::singleline(center_input)
                    .desired_width(60.0)
                    .hint_text("2600"),
            )
            .on_hover_text("Sub-band center audio frequency (default 2600 Hz = 2500–2700 Hz, clear of S1–S4)");
        if hz_resp.changed() {
            match center_input.trim().parse::<f32>() {
                Ok(v) if v.is_finite() && (400.0..=3_200.0).contains(&v) => {
                    *center_err = None;
                }
                _ => {
                    *center_err = Some("400..3200 Hz".to_owned());
                }
            }
        }
        if ui
            .small_button("Apply")
            .on_hover_text("Apply center frequency live")
            .clicked()
        {
            if let Ok(v) = center_input.trim().parse::<f32>() {
                if v.is_finite() && (400.0..=3_200.0).contains(&v) {
                    *center_err = None;
                    deferred_cfg = Some((deferred_cfg.and_then(|(e, _)| e), Some(v)));
                } else {
                    *center_err = Some("400..3200 Hz".to_owned());
                }
            }
        }
        if let Some(err) = center_err.as_deref() {
            ui.label(RichText::new(err).small().color(Color32::from_rgb(255, 130, 120)));
        }

        ui.separator();
        ui.label("Scroll:");
        for &(fac, lbl) in &[(1usize, "1s/row (4m)"), (2usize, "2s/row (8m)")] {
            if ui.selectable_label(wf_slow_factor == fac, lbl).clicked() && wf_slow_factor != fac {
                set_slow_factor = Some(fac);
            }
        }
        if ui.small_button("Clear WF").clicked() {
            clear_wf_clicked = true;
        }
        if ui
            .add_enabled(is_connected, egui::Button::new("Dump IQ").small())
            .on_hover_text("Save the rolling 800 Hz OHFD IQ buffer into <log_dir>/ohfd_debug/")
            .clicked()
        {
            dump_clicked = true;
        }

        ui.separator();
        if tx_active {
            ui.label(
                RichText::new("● TX ACTIVE")
                    .strong()
                    .monospace()
                    .size(10.5)
                    .color(Color32::from_rgb(255, 95, 85)),
            );
            ui.separator();
        }
        ui.label(
            RichText::new(format!(
                "Span {wf_span_hz:.0} Hz ({wf_hz_per_bin:.2} Hz/bin) · RX {rx_count} · TX {tx_count} · {cfg_center_hz:.0} Hz · scan {scan_ms:.0} ms"
            ))
            .monospace()
            .size(10.5)
            .color(Color32::from_rgb(175, 200, 220)),
        );
    });

    if let Some(err) = last_err {
        ui.label(
            RichText::new(format!("OHFD status: {err}"))
                .size(10.5)
                .color(Color32::from_rgb(245, 180, 100)),
        );
    }
    if let Some((true, aprs_n, sh_n, psk_n, ig_err)) = igate_snap {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "iGate ON · APRS {aprs_n} · SondeHub {sh_n} · PSK {psk_n}"
                ))
                .monospace()
                .size(10.0)
                .color(Color32::from_rgb(130, 225, 155)),
            );
            if let Some(err) = ig_err {
                ui.label(
                    RichText::new(format!("({err})"))
                        .size(10.0)
                        .color(Color32::from_rgb(245, 180, 100)),
                );
            }
        });
    }

    // 2. Zoomed Slow-Scroll OHFD Waterfall & Fine Spectrum Scope
    let avail_w = ui.available_width().max(320.0);
    let spec_h = 68.0;
    let wf_h = (ui.available_height() * 0.42).clamp(120.0, 240.0);

    // Fine Spectrum
    let (spec_rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, spec_h), Sense::hover());
    let sp = ui.painter_at(spec_rect);
    sp.rect_filled(spec_rect, 2.0, Color32::from_rgb(10, 14, 20));
    let floor_db = ref_db - dyn_db.max(10.0);
    let min_hz = wf_center_hz - 0.5 * wf_span_hz;
    let max_hz = wf_center_hz + 0.5 * wf_span_hz;
    let hz_to_x = |r: Rect, hz: f32| -> f32 {
        r.left() + ((hz - min_hz) / wf_span_hz.max(1.0)).clamp(0.0, 1.0) * r.width()
    };
    let db_to_y = |db: f32| -> f32 {
        let norm = ((db - floor_db) / dyn_db.max(10.0)).clamp(0.0, 1.0);
        spec_rect.bottom() - norm * (spec_rect.height() - 14.0) - 2.0
    };

    // Vertical grid lines every 25 Hz (plus center marker)
    let first_tick = ((min_hz / 25.0).ceil() * 25.0) as i32;
    let last_tick = max_hz.floor() as i32;
    for hz in (first_tick..=last_tick).step_by(25) {
        let x = hz_to_x(spec_rect, hz as f32);
        let is_center = (hz as f32 - wf_center_hz).abs() < 1.0;
        sp.line_segment(
            [Pos2::new(x, spec_rect.top()), Pos2::new(x, spec_rect.bottom())],
            Stroke::new(
                if is_center { 1.2 } else { 0.7 },
                if is_center {
                    Color32::from_rgba_unmultiplied(245, 195, 85, 120)
                } else {
                    Color32::from_rgba_unmultiplied(120, 145, 175, 42)
                },
            ),
        );
        let rel = hz as f32 - wf_center_hz;
        sp.text(
            Pos2::new(x + 2.0, spec_rect.top() + 2.0),
            Align2::LEFT_TOP,
            format!("{hz} ({rel:+.0})"),
            FontId::monospace(9.0),
            if is_center {
                Color32::from_rgb(245, 195, 85)
            } else {
                Color32::from_rgb(125, 145, 168)
            },
        );
    }

    if spec_db.len() >= 2 {
        let n = spec_db.len();
        if peak_hold && peak_db.len() == n {
            let pts: Vec<Pos2> = peak_db
                .iter()
                .enumerate()
                .map(|(i, &db)| {
                    let x = spec_rect.left() + (i as f32 / (n - 1) as f32) * spec_rect.width();
                    Pos2::new(x, db_to_y(db))
                })
                .collect();
            sp.add(egui::Shape::line(
                pts,
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(245, 190, 75, 140)),
            ));
        }
        let pts: Vec<Pos2> = spec_db
            .iter()
            .enumerate()
            .map(|(i, &db)| {
                let x = spec_rect.left() + (i as f32 / (n - 1) as f32) * spec_rect.width();
                Pos2::new(x, db_to_y(db))
            })
            .collect();
        sp.add(egui::Shape::line(
            pts,
            Stroke::new(1.4, Color32::from_rgb(245, 195, 85)),
        ));
    }
    sp.rect_stroke(
        spec_rect,
        2.0,
        Stroke::new(1.0, Color32::from_rgb(45, 58, 76)),
        egui::StrokeKind::Inside,
    );

    // Slow zoomed waterfall image (only re-uploaded when a new slow row or setting changes)
    let needs_upload = tab.wf_tex.is_none()
        || tab.last_uploaded_seq != wf_total_rows
        || tab.last_colormap != Some(colormap)
        || tab.last_ref_bits != ref_db.to_bits()
        || tab.last_dyn_bits != dyn_db.to_bits()
        || tab.last_bins != wf_bins
        || tab.last_rows != wf_hist_rows
        || tab.last_center_bits != wf_center_hz.to_bits()
        || tab.last_span_bits != wf_span_hz.to_bits();
    if needs_upload && wf_bins > 0 && wf_hist_rows > 0 {
        let mut rgba = vec![0u8; wf_bins * wf_hist_rows * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px[0] = 6;
            px[1] = 10;
            px[2] = 18;
            px[3] = 255;
        }
        {
            let st = ctrl.state.lock().unwrap();
            let wf = &st.ohfd_waterfall;
            let span_db = dyn_db.max(10.0);
            for age in 0..wf_hist_rows {
                let Some(row) = wf.row_by_age(age) else {
                    break;
                };
                let dst_off = age * wf_bins * 4;
                for (c, &b) in row.iter().enumerate() {
                    let db = u8_to_dbfs(b);
                    let norm = ((db - floor_db) / span_db).clamp(0.0, 1.0);
                    let [r, g, bl] = colormap_rgb(norm, colormap);
                    let o = dst_off + c * 4;
                    rgba[o] = r;
                    rgba[o + 1] = g;
                    rgba[o + 2] = bl;
                    rgba[o + 3] = 255;
                }
            }
        }
        let img = ColorImage::from_rgba_unmultiplied([wf_bins, wf_hist_rows], &rgba);
        match &mut tab.wf_tex {
            Some(tex) => tex.set(img, TextureOptions::LINEAR),
            None => {
                tab.wf_tex = Some(ui.ctx().load_texture(
                    "ohfd_slow_waterfall",
                    img,
                    TextureOptions::LINEAR,
                ));
            }
        }
        tab.last_uploaded_seq = wf_total_rows;
        tab.last_colormap = Some(colormap);
        tab.last_ref_bits = ref_db.to_bits();
        tab.last_dyn_bits = dyn_db.to_bits();
        tab.last_bins = wf_bins;
        tab.last_rows = wf_hist_rows;
        tab.last_center_bits = wf_center_hz.to_bits();
        tab.last_span_bits = wf_span_hz.to_bits();
    }

    ui.add_space(2.0);
    let (wf_rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, wf_h), Sense::hover());
    let wp = ui.painter_at(wf_rect);
    if let Some(tex) = &tab.wf_tex {
        wp.image(
            tex.id(),
            wf_rect,
            Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        wp.rect_filled(wf_rect, 2.0, Color32::from_rgb(6, 10, 18));
    }

    // Center guide + time tick labels on the zoomed slow waterfall
    let cx = hz_to_x(wf_rect, wf_center_hz);
    wp.line_segment(
        [Pos2::new(cx, wf_rect.top()), Pos2::new(cx, wf_rect.bottom())],
        Stroke::new(0.8, Color32::from_rgba_unmultiplied(245, 195, 85, 80)),
    );
    let total_vis_sec = wf_hist_rows as f32 * wf_row_sec;
    for frac in [0.25_f32, 0.5, 0.75] {
        let y = wf_rect.top() + frac * wf_rect.height();
        let secs_ago = total_vis_sec * frac;
        wp.text(
            Pos2::new(wf_rect.left() + 4.0, y),
            Align2::LEFT_CENTER,
            format!("-{secs_ago:.0}s"),
            FontId::monospace(9.0),
            Color32::from_rgba_unmultiplied(200, 215, 230, 150),
        );
    }

    // Decoded callsign markers anchored to slow-waterfall row age
    let px_per_row = wf_rect.height() / (wf_hist_rows.max(1) as f32);
    for t in &wf_tags {
        let age = wf_total_rows.saturating_sub(t.row_seq) as f32;
        if age >= wf_hist_rows as f32 {
            continue;
        }
        let y = wf_rect.top() + age * px_per_row;
        let x0 = hz_to_x(wf_rect, t.carrier_hz);
        let x1 = hz_to_x(wf_rect, t.carrier_hz + t.bandwidth_hz);
        wp.line_segment(
            [Pos2::new(x0, y), Pos2::new(x1.max(x0 + 6.0), y)],
            Stroke::new(1.5, Color32::from_rgb(100, 245, 170)),
        );
        wp.text(
            Pos2::new((x0 + 2.0).clamp(wf_rect.left() + 2.0, wf_rect.right() - 120.0), y + 2.0),
            Align2::LEFT_TOP,
            &t.label,
            FontId::monospace(9.5),
            Color32::from_rgb(130, 255, 190),
        );
    }
    if wf_total_rows == 0 {
        wp.text(
            wf_rect.center(),
            Align2::CENTER_CENTER,
            "Waiting for OHFD 800 Hz sub-band stream (updates every 1 s)...",
            FontId::monospace(11.0),
            Color32::from_rgba_unmultiplied(180, 195, 215, 180),
        );
    }
    wp.rect_stroke(
        wf_rect,
        2.0,
        Stroke::new(1.0, Color32::from_rgb(45, 58, 76)),
        egui::StrokeKind::Inside,
    );

    ui.add_space(6.0);

    // 3. TX Controls Bar
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("TX:").strong());
            egui::ComboBox::from_id_salt("ohfd_tx_tier")
                .width(160.0)
                .selected_text(match tab.tx_tier.as_str() {
                    "OHFD60" => "OHFD60 (55s · 25Hz)",
                    "OHFD120" => "OHFD120 (110s · 12.5Hz)",
                    _ => "OHFD30 (27.5s · 50Hz)",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut tab.tx_tier, "OHFD30".into(), "OHFD30 (27.5s · 50Hz)");
                    ui.selectable_value(&mut tab.tx_tier, "OHFD60".into(), "OHFD60 (55s · 25Hz)");
                    ui.selectable_value(&mut tab.tx_tier, "OHFD120".into(), "OHFD120 (110s · 12.5Hz)");
                });

            ui.selectable_value(&mut tab.tx_schema, OhfdTxSchema::Beacon, "Beacon");
            ui.selectable_value(&mut tab.tx_schema, OhfdTxSchema::ShortText, "Short Text");

            let hint = match tab.tx_schema {
                OhfdTxSchema::Beacon => "tag (opt, max 5 chars)",
                OhfdTxSchema::ShortText => "short text (max 6 chars)",
            };
            ui.add(
                egui::TextEdit::singleline(&mut tab.tx_text)
                    .desired_width(160.0)
                    .hint_text(hint),
            );

            ui.label("Offset Hz:");
            let max_off = match tab.tx_tier.as_str() {
                "OHFD60" => 65.0_f32,
                "OHFD120" => 77.5_f32,
                _ => 40.0_f32,
            };
            let off_resp = ui
                .add(
                    egui::TextEdit::singleline(&mut tab.tx_offset_input)
                        .desired_width(58.0)
                        .hint_text("auto"),
                )
                .on_hover_text(format!(
                    "Optional tone-0 offset from center (-90..+{max_off:.1} Hz for {}). Leave blank for random ±80 Hz spread.",
                    tab.tx_tier
                ));
            if off_resp.changed() {
                let s = tab.tx_offset_input.trim();
                if s.is_empty() {
                    tab.tx_offset_err = None;
                } else {
                    match s.parse::<f32>() {
                        Ok(v) if v.is_finite() && (-90.0..=max_off).contains(&v) => {
                            tab.tx_offset_err = None;
                        }
                        _ => {
                            tab.tx_offset_err = Some(format!("-90..+{max_off:.1} Hz"));
                        }
                    }
                }
            }
            if let Some(err) = &tab.tx_offset_err {
                ui.label(RichText::new(err).small().color(Color32::from_rgb(255, 130, 120)));
            }

            let can_tx = is_connected && !tx_active && tab.tx_offset_err.is_none();
            if ui
                .add_enabled(can_tx, egui::Button::new("Transmit"))
                .on_hover_text("Transmit a single asynchronous Deep-SNR frame on the configured sub-band")
                .clicked()
            {
                let off = {
                    let s = tab.tx_offset_input.trim();
                    if s.is_empty() {
                        None
                    } else {
                        s.parse::<f32>().ok().filter(|v| v.is_finite())
                    }
                };
                let is_short_text = tab.tx_schema == OhfdTxSchema::ShortText;
                deferred_tx = Some((tab.tx_tier.clone(), is_short_text, tab.tx_text.clone(), off));
            }

            if tx_active {
                let stop_btn = egui::Button::new(
                    RichText::new("Stop TX").strong().color(Color32::WHITE),
                )
                .fill(Color32::from_rgb(185, 45, 45));
                if ui
                    .add(stop_btn)
                    .on_hover_text("Immediately abort the active OHFD transmission and unkey PTT (without latching TX Hold)")
                    .clicked()
                {
                    abort_tx_clicked = true;
                }
            }
        });

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("OHFD Drive:").strong())
                .on_hover_text(
                    "OHFD-only audio drive attenuation (0 to -30 dB). Does not change your normal OFDM Digital TX Gain. Constant-envelope OHFD runs at 100% duty cycle for 27.5–110 s, so dialing back -6 to -15 dB protects your PA.",
                );
            let mut drive_db = if cfg_backoff_db < 0.05 {
                0.0_f32
            } else {
                -cfg_backoff_db
            };
            let slider_resp = ui.add(
                egui::Slider::new(&mut drive_db, -(OHFD_MAX_TX_BACKOFF_DB)..=0.0)
                    .step_by(1.0)
                    .fixed_decimals(0)
                    .suffix(" dB"),
            );
            if slider_resp.changed() {
                let raw = (-drive_db).clamp(0.0, OHFD_MAX_TX_BACKOFF_DB);
                let new_backoff = if raw == 0.0 { 0.0 } else { raw };
                let persist = !slider_resp.dragged();
                deferred_backoff = Some((new_backoff, persist));
            } else if slider_resp.drag_stopped() {
                deferred_backoff = Some((cfg_backoff_db, true));
            }

            let rig_watts_str = format_power_watts(dbm_to_watts(rig_pwr_dbm as f64));
            let est_watts_str = format_power_watts(est_tx_watts);
            let drive_str = format_ohfd_drive_db(cfg_backoff_db);
            let est_color = if est_tx_watts >= 25.0 {
                Color32::from_rgb(245, 175, 85)
            } else {
                Color32::from_rgb(130, 225, 165)
            };
            ui.label(
                RichText::new(format!("Est. out: ~{est_watts_str}"))
                    .monospace()
                    .strong()
                    .color(est_color),
            )
            .on_hover_text(format!(
                "Estimated RF output assuming your Station Setup power ({rig_pwr_dbm} dBm / {rig_watts_str}) at 0 dB drive and linear SSB-DATA audio scaling ({drive_str} drive). Always verify actual output and ALC on your rig's meter."
            ));
            ui.label(
                RichText::new(format!("(from {rig_watts_str} rig)"))
                    .small()
                    .color(Color32::from_rgb(145, 165, 185)),
            );

            ui.separator();
            ui.label(RichText::new("Payload Pwr:").strong())
                .on_hover_text(
                    "TX power encoded into the outgoing OHFD frame header (quantized to the 5-bit OHFD power table). Choose Auto to follow Est. out, or pick an explicit value if you turned down your rig's RF Power knob.",
                );
            let pwr_selected_label = match cfg_pwr_mode {
                OhfdTxPowerMode::Auto => format!("Auto ({})", format_ohfd_power_dbm(auto_pwr_dbm)),
                OhfdTxPowerMode::Fixed => format_ohfd_power_dbm(cfg_fixed_pwr_dbm),
                OhfdTxPowerMode::Omit => "N/A (omit)".to_owned(),
            };
            egui::ComboBox::from_id_salt("ohfd_tx_power_dbm")
                .width(175.0)
                .selected_text(pwr_selected_label)
                .show_ui(ui, |ui| {
                    let auto_lbl = format!("Auto ({})", format_ohfd_power_dbm(auto_pwr_dbm));
                    if ui
                        .selectable_label(cfg_pwr_mode == OhfdTxPowerMode::Auto, auto_lbl)
                        .clicked()
                    {
                        deferred_pwr_setting = Some((OhfdTxPowerMode::Auto, None));
                    }
                    if ui
                        .selectable_label(cfg_pwr_mode == OhfdTxPowerMode::Omit, "N/A (omit)")
                        .clicked()
                    {
                        deferred_pwr_setting = Some((OhfdTxPowerMode::Omit, None));
                    }
                    ui.separator();
                    for &dbm in OHFD_POWER_TABLE_DBM.iter().rev() {
                        let sel = cfg_pwr_mode == OhfdTxPowerMode::Fixed && cfg_fixed_pwr_dbm == dbm;
                        if ui
                            .selectable_label(sel, format_ohfd_power_dbm(dbm))
                            .clicked()
                        {
                            deferred_pwr_setting = Some((OhfdTxPowerMode::Fixed, Some(dbm)));
                        }
                    }
                });
        });
    });

    ui.add_space(4.0);

    // 4. OHFD Heard / Decodes Table
    ui.horizontal(|ui| {
        ui.label(RichText::new(format!("Heard / Decodes ({})", records.len())).strong());
        if let Some(lp) = log_path {
            ui.label(
                RichText::new(format!("JSONL: {lp}"))
                    .monospace()
                    .size(10.0)
                    .color(Color32::from_rgb(130, 150, 170)),
            );
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.small_button("Clear List").clicked() {
                clear_log_clicked = true;
            }
        });
    });

    egui::ScrollArea::vertical()
        .id_salt("ohfd_heard_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if records.is_empty() {
                ui.label(
                    RichText::new("No OHFD decodes yet. Listening asynchronously across the 200 Hz sub-band...")
                        .color(Color32::from_rgb(145, 160, 180)),
                );
                return;
            }
            egui::Grid::new("ohfd_heard_table")
                .num_columns(10)
                .striped(true)
                .spacing([12.0, 4.0])
                .show(ui, |ui| {
                    for h in [
                        "UTC", "Tier", "Callsign", "Grid", "Pwr", "SNR", "Drift", "Stage",
                        "Audio Hz", "Payload",
                    ] {
                        ui.label(RichText::new(h).strong().monospace().size(10.5));
                    }
                    ui.end_row();

                    for r in &records {
                        let ts = r.ts_utc.get(11..19).unwrap_or(&r.ts_utc);
                        let pwr = r
                            .power_dbm
                            .map(|p| format!("{p:+} dBm"))
                            .unwrap_or_else(|| "N/A".to_owned());
                        ui.label(RichText::new(ts).monospace().size(10.5));
                        ui.label(RichText::new(&r.tier).monospace().size(10.5).color(Color32::from_rgb(245, 195, 85)));
                        ui.label(RichText::new(&r.full_callsign).monospace().strong().size(10.5));
                        ui.label(RichText::new(r.grid.as_deref().unwrap_or("NO_FIX")).monospace().size(10.5));
                        ui.label(RichText::new(pwr).monospace().size(10.5));
                        ui.label(RichText::new(format!("{:+.1} dB", r.snr_2500_db)).monospace().size(10.5));
                        ui.label(RichText::new(format!("{:+.2} Hz/m", r.drift_hz_per_min)).monospace().size(10.5));
                        ui.label(RichText::new(&r.decoder_stage).monospace().size(10.5));
                        ui.label(RichText::new(format!("{:.1}", r.carrier_hz)).monospace().size(10.5));
                        ui.label(RichText::new(r.payload_summary()).monospace().size(10.5));
                        ui.end_row();
                    }
                });
        });

    // Apply deferred actions outside locks
    if let Some(fac) = set_slow_factor {
        ctrl.state.lock().unwrap().ohfd_waterfall.set_slow_factor(fac);
    }
    if clear_wf_clicked {
        ctrl.state.lock().unwrap().ohfd_waterfall.clear();
        tab.last_uploaded_seq = u64::MAX;
    }
    if clear_log_clicked {
        ctrl.clear_ohfd_rx_log();
    }
    if let Some((en, hz)) = deferred_cfg {
        ctrl.set_ohfd_config_live(en, hz, None);
    }
    if let Some((tier, is_short_text, text, off)) = deferred_tx {
        ctrl.send_ohfd_beacon_or_text(&tier, is_short_text, &text, off);
    }
    if abort_tx_clicked {
        ctrl.abort_ohfd_tx();
    }
    if let Some((backoff_db, persist)) = deferred_backoff {
        ctrl.set_ohfd_tx_backoff_db(backoff_db, persist);
    }
    if let Some((mode, fixed_dbm)) = deferred_pwr_setting {
        ctrl.set_ohfd_tx_power_setting(mode, fixed_dbm);
    }
    if dump_clicked {
        ctrl.dump_ohfd_capture();
    }
}
