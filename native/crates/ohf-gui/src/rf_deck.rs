//! Synchronized High-Refresh Spectrum Scope, GPU Waterfall, Constellation & Audio Meters.

use std::sync::Arc;
use std::time::Instant;

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use eframe::egui_wgpu;
use ohf_app::{
    summarize_channel_health, AppController, ColormapKind, HealthLevel, PassbandEdgeStats,
};
use ohf_proto::{
    q12_to_f32, state_flags, GearId, DEFAULT_NARROW_SLOTS_HZ, OHFD_SUBBAND_BW_HZ, USB_CARRIER_HZ,
};

use crate::waterfall_gpu::WaterfallPaintCallback;

pub fn show_rf_deck(ui: &mut egui::Ui, ctrl: &Arc<AppController>, deck_height: f32) {
    let available = ui.available_width();
    let gap = ui.spacing().item_spacing.x;
    let right_w = (available * 0.24).clamp(210.0, 290.0).min((available - gap - 320.0).max(180.0));
    let left_w = (available - right_w - gap).max(240.0);
    let health_strip_h = 24.0;
    let main_h = (deck_height - health_strip_h - 4.0).max(195.0);

    ui.vertical(|ui| {
        ui.horizontal_top(|ui| {
            // LEFT: Spectrum Scope + GPU Ring-Buffer Waterfall + Controls
            ui.vertical(|ui| {
                ui.set_width(left_w);
                show_spectrum_and_waterfall(ui, ctrl, left_w, main_h);
            });

            // RIGHT: Constellation + 16-Bar Passband H(f) Sparkline + Audio Level Meters
            ui.vertical(|ui| {
                ui.set_width(right_w);
                show_constellation_and_meters(ui, ctrl, right_w, main_h);
            });
        });

        ui.add_space(3.0);
        show_channel_health_strip(ui, ctrl);
    });
}

fn show_spectrum_and_waterfall(
    ui: &mut egui::Ui,
    ctrl: &Arc<AppController>,
    width: f32,
    total_h: f32,
) {
    let controls_h = 26.0;
    let body_h = (total_h - controls_h - 6.0).max(160.0);
    let spec_h = (body_h * 0.34).clamp(72.0, 140.0);
    let wf_h = (body_h - spec_h - 2.0).max(90.0);

    let (
        spec_db,
        peak_db,
        max_hz,
        ref_db,
        dyn_db,
        peak_hold,
        narrow_only,
        slots_active,
        ohfd_active,
        ohfd_center_hz,
        active_slot,
        total_rows,
        tags,
        measured_fps,
        wf_fps_cfg,
        cmap,
    ) = {
        let st = ctrl.state.lock().unwrap();
        let slots_active = match st.link_status.as_ref() {
            Some(ls) => !ls.narrow_slots_hz.is_empty(),
            None => st.config.narrow_slots_enabled,
        };
        let (ohfd_active, ohfd_center_hz) = match st.link_status.as_ref() {
            Some(ls) => (
                ls.ohfd_enabled.unwrap_or(st.config.ohfd_enabled),
                ls.ohfd_center_hz.unwrap_or(st.config.ohfd_center_hz),
            ),
            None => (st.config.ohfd_enabled, st.config.ohfd_center_hz),
        };
        let narrow_only = st
            .link_status
            .as_ref()
            .map(|ls| ls.narrow_only)
            .unwrap_or(st.config.narrow_only);
        (
            st.waterfall.spectrum_db.clone(),
            st.waterfall.peak_hold_db.clone(),
            st.waterfall.max_display_hz(),
            st.config.ref_level_db,
            st.config.dyn_range_db,
            st.config.peak_hold,
            narrow_only,
            slots_active,
            ohfd_active,
            ohfd_center_hz,
            st.active_slot_hz,
            st.waterfall.total_rows,
            st.waterfall.tags.clone(),
            st.waterfall.measured_fps,
            st.config.waterfall_fps,
            st.config.colormap,
        )
    };

    let hz_to_x = |rect: Rect, hz: f32| -> f32 {
        rect.left() + (hz / max_hz.max(1.0)).clamp(0.0, 1.0) * rect.width()
    };
    let x_to_hz = |rect: Rect, x: f32| -> f32 {
        ((x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0) * max_hz
    };

    // 1. SPECTRUM SCOPE
    let (spec_rect, spec_resp) =
        ui.allocate_exact_size(Vec2::new(width, spec_h), Sense::click_and_drag());
    let sp = ui.painter_at(spec_rect);
    sp.rect_filled(spec_rect, 2.0, Color32::from_rgb(10, 14, 22));

    let floor_db = ref_db - dyn_db.max(10.0);
    let db_to_y = |db: f32| -> f32 {
        let t = ((db - floor_db) / dyn_db.max(10.0)).clamp(0.0, 1.0);
        spec_rect.bottom() - t * spec_rect.height()
    };

    // Horizontal dB grid
    let mut g_db = (ref_db / 20.0).floor() * 20.0;
    while g_db >= floor_db {
        let y = db_to_y(g_db);
        sp.line_segment(
            [Pos2::new(spec_rect.left(), y), Pos2::new(spec_rect.right(), y)],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(120, 140, 170, 32)),
        );
        sp.text(
            Pos2::new(spec_rect.left() + 4.0, y - 1.0),
            Align2::LEFT_BOTTOM,
            format!("{g_db:.0}"),
            FontId::monospace(9.5),
            Color32::from_rgb(115, 130, 150),
        );
        g_db -= 20.0;
    }

    // Vertical Hz grid (every 500 Hz)
    for hz in (500..=(max_hz as i32)).step_by(500) {
        let x = hz_to_x(spec_rect, hz as f32);
        sp.line_segment(
            [Pos2::new(x, spec_rect.top()), Pos2::new(x, spec_rect.bottom())],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(120, 140, 170, 32)),
        );
        sp.text(
            Pos2::new(x + 2.0, spec_rect.top() + 2.0),
            Align2::LEFT_TOP,
            format!("{hz}"),
            FontId::monospace(9.5),
            Color32::from_rgb(120, 136, 160),
        );
    }

    // Passband / 4-Slot / Deep-SNR OHFD overlay on spectrum
    draw_slot_overlays(
        &sp,
        spec_rect,
        SlotOverlayOpts {
            max_hz,
            narrow_only,
            slots_active,
            ohfd_active,
            ohfd_center_hz,
            active_slot_hz: active_slot,
            show_labels: true,
        },
    );

    // Peak-hold & live spectrum traces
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
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(245, 190, 75, 140)),
            ));
        }

        let live_pts: Vec<Pos2> = spec_db
            .iter()
            .enumerate()
            .map(|(i, &db)| {
                let x = spec_rect.left() + (i as f32 / (n - 1) as f32) * spec_rect.width();
                Pos2::new(x, db_to_y(db))
            })
            .collect();
        sp.add(egui::Shape::line(
            live_pts,
            Stroke::new(1.5_f32, Color32::from_rgb(65, 220, 245)),
        ));
    }

    sp.rect_stroke(
        spec_rect,
        2.0,
        Stroke::new(1.0_f32, Color32::from_rgb(45, 58, 76)),
        egui::StrokeKind::Inside,
    );

    // 2. GPU RING-BUFFER WATERFALL (60-144+ Hz)
    ui.add_space(2.0);
    let (wf_rect, wf_resp) =
        ui.allocate_exact_size(Vec2::new(width, wf_h), Sense::click_and_drag());

    ui.painter().add(egui_wgpu::Callback::new_paint_callback(
        wf_rect,
        WaterfallPaintCallback {
            state: Arc::clone(&ctrl.state),
            rect_height_px: wf_rect.height(),
        },
    ));

    let wp = ui.painter_at(wf_rect);
    draw_slot_overlays(
        &wp,
        wf_rect,
        SlotOverlayOpts {
            max_hz,
            narrow_only,
            slots_active,
            ohfd_active,
            ohfd_center_hz,
            active_slot_hz: active_slot,
            show_labels: false,
        },
    );

    // Draw scrolling decoded callsign tags anchored to `row_seq`
    for stamped in &tags {
        let age_rows = total_rows.saturating_sub(stamped.row_seq) as f32;
        if age_rows >= wf_rect.height() {
            continue;
        }
        let y = wf_rect.top() + age_rows;
        let x = hz_to_x(wf_rect, stamped.tag.carrier_hz);
        let text = format!("{} {}", stamped.tag.callsign, stamped.tag.label);
        let pill = Rect::from_min_size(
            Pos2::new((x - 42.0).clamp(wf_rect.left() + 2.0, wf_rect.right() - 120.0), y),
            Vec2::new(118.0, 15.0),
        );
        wp.rect_filled(pill, 3.0, Color32::from_rgba_unmultiplied(12, 18, 28, 205));
        wp.rect_stroke(
            pill,
            3.0,
            Stroke::new(1.0_f32, Color32::from_rgb(80, 210, 140)),
            egui::StrokeKind::Inside,
        );
        wp.text(
            pill.center(),
            Align2::CENTER_CENTER,
            text,
            FontId::monospace(10.0),
            Color32::from_rgb(230, 250, 240),
        );
    }

    // Interactive click-to-tune slot selection on either spectrum or waterfall
    for resp in [&spec_resp, &wf_resp] {
        if resp.clicked() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let rect = if resp.id == spec_resp.id { spec_rect } else { wf_rect };
                let clicked_hz = x_to_hz(rect, pos.x);
                // Snap to nearest of the 4x500 Hz slots if close, or 1500 Hz wide center
                let mut best = USB_CARRIER_HZ;
                let mut best_d = f32::MAX;
                for &slot in &DEFAULT_NARROW_SLOTS_HZ {
                    let d = (clicked_hz - slot).abs();
                    if d < best_d {
                        best_d = d;
                        best = slot;
                    }
                }
                let chosen = if !slots_active {
                    USB_CARRIER_HZ
                } else if narrow_only || best_d < 230.0 {
                    best
                } else {
                    USB_CARRIER_HZ
                };
                ctrl.state.lock().unwrap().active_slot_hz = chosen;
            }
        }
        if let Some(pos) = resp.hover_pos() {
            let rect = if resp.id == spec_resp.id { spec_rect } else { wf_rect };
            let hz = x_to_hz(rect, pos.x);
            let p = ui.painter_at(rect);
            p.line_segment(
                [Pos2::new(pos.x, rect.top()), Pos2::new(pos.x, rect.bottom())],
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 110)),
            );
            p.text(
                Pos2::new((pos.x + 6.0).min(rect.right() - 70.0), rect.top() + 14.0),
                Align2::LEFT_TOP,
                format!("{hz:.0} Hz"),
                FontId::monospace(10.0),
                Color32::WHITE,
            );
        }
    }

    wp.rect_stroke(
        wf_rect,
        2.0,
        Stroke::new(1.0_f32, Color32::from_rgb(45, 58, 76)),
        egui::StrokeKind::Inside,
    );

    // 3. COMPACT WATERFALL CONTROLS BAR
    ui.add_space(3.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let mut selected_fps = wf_fps_cfg;
        egui::ComboBox::from_id_salt("wf_fps")
            .width(68.0)
            .selected_text(format!("{selected_fps} Hz"))
            .show_ui(ui, |ui| {
                for &f in &[15u16, 20, 30, 60, 90, 120, 144] {
                    if ui.selectable_value(&mut selected_fps, f, format!("{f} Hz")).changed() {
                        ctrl.set_waterfall_fps(f);
                    }
                }
            });
        ui.label(
            egui::RichText::new(format!("({measured_fps:.0} fps)"))
                .monospace()
                .size(10.5)
                .color(Color32::from_rgb(130, 155, 180)),
        );

        let mut new_ref = ref_db;
        ui.label("Ref");
        if ui
            .add(egui::DragValue::new(&mut new_ref).range(-60.0..=10.0).speed(0.5).suffix(" dB"))
            .changed()
        {
            ctrl.state.lock().unwrap().config.ref_level_db = new_ref;
        }

        let mut new_dyn = dyn_db;
        ui.label("Span");
        if ui
            .add(egui::DragValue::new(&mut new_dyn).range(25.0..=120.0).speed(0.5).suffix(" dB"))
            .changed()
        {
            ctrl.state.lock().unwrap().config.dyn_range_db = new_dyn;
        }

        let mut new_cmap = cmap;
        egui::ComboBox::from_id_salt("wf_cmap")
            .width(88.0)
            .selected_text(new_cmap.label())
            .show_ui(ui, |ui| {
                for c in ColormapKind::ALL {
                    if ui.selectable_value(&mut new_cmap, c, c.label()).changed() {
                        ctrl.state.lock().unwrap().config.colormap = c;
                    }
                }
            });

        let mut ph = peak_hold;
        if ui.checkbox(&mut ph, "Peak").changed() {
            ctrl.state.lock().unwrap().config.peak_hold = ph;
        }
        if ui.small_button("Clr").clicked() {
            ctrl.state.lock().unwrap().waterfall.reset_peak_hold();
        }
    });
}

struct SlotOverlayOpts {
    max_hz: f32,
    narrow_only: bool,
    slots_active: bool,
    ohfd_active: bool,
    ohfd_center_hz: f32,
    active_slot_hz: f32,
    show_labels: bool,
}

fn draw_slot_overlays(p: &egui::Painter, rect: Rect, opts: SlotOverlayOpts) {
    let SlotOverlayOpts {
        max_hz,
        narrow_only,
        slots_active,
        ohfd_active,
        ohfd_center_hz,
        active_slot_hz,
        show_labels,
    } = opts;
    let hz_to_x = |hz: f32| rect.left() + (hz / max_hz.max(1.0)).clamp(0.0, 1.0) * rect.width();

    if !narrow_only {
        // Wide 2.8 kHz passband edges (100..2900 Hz / active 300..2700 Hz)
        let x0 = hz_to_x(200.0);
        let x1 = hz_to_x(2800.0);
        let is_wide_active = (active_slot_hz - USB_CARRIER_HZ).abs() < 50.0;
        let col = if is_wide_active {
            Color32::from_rgba_unmultiplied(65, 220, 245, 22)
        } else {
            Color32::from_rgba_unmultiplied(150, 165, 190, 10)
        };
        p.rect_filled(
            Rect::from_min_max(Pos2::new(x0, rect.top()), Pos2::new(x1, rect.bottom())),
            0.0,
            col,
        );
        for x in [x0, x1] {
            p.line_segment(
                [Pos2::new(x, rect.top()), Pos2::new(x, rect.bottom())],
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(240, 120, 80, 110)),
            );
        }
    }

    // 4x500 Hz narrowband slots (draw S1..S4 guides whenever 4-Slot 500 Hz RX is active,
    // or if a specific narrow slot is explicitly selected for TX)
    for (idx, &slot_hz) in DEFAULT_NARROW_SLOTS_HZ.iter().enumerate() {
        let selected = (active_slot_hz - slot_hz).abs() < 40.0;
        if !slots_active && !selected {
            continue;
        }
        let x0 = hz_to_x(slot_hz - 225.0);
        let x1 = hz_to_x(slot_hz + 225.0);
        let r = Rect::from_min_max(Pos2::new(x0, rect.top()), Pos2::new(x1, rect.bottom()));
        if selected {
            p.rect_filled(r, 0.0, Color32::from_rgba_unmultiplied(70, 230, 145, 34));
            p.rect_stroke(
                r,
                0.0,
                Stroke::new(1.2_f32, Color32::from_rgba_unmultiplied(70, 230, 145, 180)),
                egui::StrokeKind::Inside,
            );
        } else if slots_active {
            p.rect_stroke(
                r,
                0.0,
                Stroke::new(0.8_f32, Color32::from_rgba_unmultiplied(120, 180, 160, 65)),
                egui::StrokeKind::Inside,
            );
        }
        if show_labels {
            p.text(
                Pos2::new(hz_to_x(slot_hz), rect.bottom() - 3.0),
                Align2::CENTER_BOTTOM,
                format!("S{}", idx + 1),
                FontId::monospace(9.5),
                if selected {
                    Color32::from_rgb(100, 245, 170)
                } else {
                    Color32::from_rgba_unmultiplied(160, 185, 200, 150)
                },
            );
        }
    }

    // Deep-SNR OHFD30/60/120 asynchronous sub-band (default 2500..2700 Hz, clear of S1..S4).
    if ohfd_active {
        let half_bw = 0.5 * OHFD_SUBBAND_BW_HZ;
        let x0 = hz_to_x(ohfd_center_hz - half_bw);
        let x1 = hz_to_x(ohfd_center_hz + half_bw);
        if x1 > x0 + 1.0 {
            let r = Rect::from_min_max(Pos2::new(x0, rect.top()), Pos2::new(x1, rect.bottom()));
            p.rect_filled(r, 0.0, Color32::from_rgba_unmultiplied(245, 185, 65, 18));
            p.rect_stroke(
                r,
                0.0,
                Stroke::new(0.8_f32, Color32::from_rgba_unmultiplied(245, 185, 65, 110)),
                egui::StrokeKind::Inside,
            );
            if show_labels {
                p.text(
                    Pos2::new(hz_to_x(ohfd_center_hz), rect.bottom() - 3.0),
                    Align2::CENTER_BOTTOM,
                    "D",
                    FontId::monospace(9.5),
                    Color32::from_rgb(245, 195, 85),
                );
            }
        }
    }
}

fn show_constellation_and_meters(
    ui: &mut egui::Ui,
    ctrl: &Arc<AppController>,
    width: f32,
    total_h: f32,
) {
    let (constellation, rx_rms, rx_peak, tx_rms, tx_peak, flags, h_profile, h_wide, edges) = {
        let st = ctrl.state.lock().unwrap();
        let snap = st.coaching.snapshot(Instant::now());
        (
            st.waterfall.constellation.clone(),
            st.waterfall.rx_rms_dbfs,
            st.waterfall.rx_peak_dbfs,
            st.waterfall.tx_rms_dbfs,
            st.waterfall.tx_peak_dbfs,
            st.waterfall.state_flags,
            snap.latest_h_profile_db,
            snap.latest_h_profile_wide,
            snap.passband_edges,
        )
    };

    let meter_h = 54.0;
    let spark_h = 26.0;
    let scope_h = (total_h - meter_h - spark_h - 10.0).max(105.0);

    // 1. CONSTELLATION SCOPE
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, scope_h), Sense::hover());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 4.0, Color32::from_rgb(10, 14, 22));

    let center = rect.center();
    let rad = (rect.width().min(rect.height()) * 0.41).max(24.0);

    // Crosshairs & unit circle
    let grid_col = Color32::from_rgba_unmultiplied(120, 140, 170, 50);
    p.line_segment(
        [Pos2::new(rect.left() + 6.0, center.y), Pos2::new(rect.right() - 6.0, center.y)],
        Stroke::new(1.0_f32, grid_col),
    );
    p.line_segment(
        [Pos2::new(center.x, rect.top() + 6.0), Pos2::new(center.x, rect.bottom() - 6.0)],
        Stroke::new(1.0_f32, grid_col),
    );
    p.circle_stroke(center, rad * 0.65, Stroke::new(1.0_f32, grid_col));
    p.circle_stroke(center, rad, Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(120, 155, 190, 75)));

    if let Some(c) = constellation {
        let gear = GearId::from_idx(c.gear_idx).map(|g| g.as_str()).unwrap_or("?");
        for &(qi, qq) in &c.pts {
            let x = center.x + (q12_to_f32(qi) / 1.5).clamp(-1.15, 1.15) * rad;
            let y = center.y - (q12_to_f32(qq) / 1.5).clamp(-1.15, 1.15) * rad;
            p.circle_filled(Pos2::new(x, y), 1.8, Color32::from_rgb(70, 235, 220));
        }
        p.text(
            Pos2::new(rect.left() + 6.0, rect.top() + 4.0),
            Align2::LEFT_TOP,
            format!("{gear}  SNR {:+.1} dB", c.snr_db),
            FontId::monospace(10.5),
            Color32::from_rgb(185, 230, 245),
        );
        p.text(
            Pos2::new(rect.left() + 6.0, rect.bottom() - 4.0),
            Align2::LEFT_BOTTOM,
            format!("EVM {:.1} dB  @{:.0} Hz", c.evm_db, c.carrier_hz),
            FontId::monospace(10.0),
            Color32::from_rgb(145, 220, 165),
        );
    } else {
        p.text(
            center,
            Align2::CENTER_CENTER,
            "Waiting for burst...",
            FontId::monospace(10.5),
            Color32::from_rgb(100, 118, 140),
        );
    }
    p.rect_stroke(
        rect,
        4.0,
        Stroke::new(1.0_f32, Color32::from_rgb(45, 58, 76)),
        egui::StrokeKind::Inside,
    );

    // 2. 16-BIN PASSBAND H(f) SPARKLINE
    ui.add_space(3.0);
    draw_passband_sparkline(ui, width, spark_h, &h_profile, h_wide, edges);

    // 3. RX & TX AUDIO LEVEL METERS
    ui.add_space(3.0);
    egui::Frame::group(ui.style())
        .fill(Color32::from_rgb(14, 19, 28))
        .inner_margin(5.0)
        .show(ui, |ui| {
            let clip = (flags & state_flags::RX_CLIP) != 0;
            draw_level_bar(ui, "RX", rx_rms, Some(rx_peak), clip);
            ui.add_space(2.0);
            let tx_pk = (tx_peak > -115.0).then_some(tx_peak);
            draw_level_bar(ui, "TX", tx_rms, tx_pk, (flags & state_flags::PTT) != 0);
        });
}

fn draw_passband_sparkline(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    h_profile_db: &[f32],
    is_wide: bool,
    edges: Option<PassbandEdgeStats>,
) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 3.0, Color32::from_rgb(10, 14, 22));

    let inner = rect.shrink2(Vec2::new(4.0, 3.0));
    if h_profile_db.len() == 16 {
        // Map -12..+4 dB vertically (0 dB reference sits cleanly at 75% height)
        let db_min = -12.0_f32;
        let db_max = 4.0_f32;
        let zero_y = inner.bottom() - ((0.0 - db_min) / (db_max - db_min)) * inner.height();
        p.line_segment(
            [Pos2::new(inner.left(), zero_y), Pos2::new(inner.right(), zero_y)],
            Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(120, 145, 175, 55)),
        );

        let label_w = 30.0_f32;
        p.text(
            Pos2::new(inner.left() + 1.0, inner.center().y),
            Align2::LEFT_CENTER,
            "H(f)",
            FontId::monospace(9.5),
            Color32::from_rgb(130, 155, 180),
        );

        let bars_left = inner.left() + label_w;
        let bars_w = (inner.width() - label_w).max(32.0);
        let step = bars_w / 16.0;
        let bar_w = (step - 1.5).max(2.0);

        for (i, &db) in h_profile_db.iter().enumerate() {
            let norm = ((db - db_min) / (db_max - db_min)).clamp(0.05, 1.0);
            let x0 = bars_left + (i as f32) * step;
            let y_top = inner.bottom() - norm * inner.height();
            let bar_col = if db < -6.0 {
                Color32::from_rgb(240, 105, 80)
            } else if db < -3.0 {
                Color32::from_rgb(240, 185, 70)
            } else {
                Color32::from_rgb(68, 212, 185)
            };
            let bar_rect = Rect::from_min_max(
                Pos2::new(x0, y_top),
                Pos2::new(x0 + bar_w, inner.bottom()),
            );
            p.rect_filled(bar_rect, 1.0, bar_col);
        }
    } else {
        p.text(
            rect.center(),
            Align2::CENTER_CENTER,
            "Passband H(f): waiting for RX...",
            FontId::monospace(9.5),
            Color32::from_rgb(95, 114, 136),
        );
    }

    p.rect_stroke(
        rect,
        3.0,
        Stroke::new(1.0_f32, Color32::from_rgb(45, 58, 76)),
        egui::StrokeKind::Inside,
    );

    if let Some(e) = edges {
        let bw_lbl = if is_wide { "2.4 kHz wide (-1200..+1200 Hz)" } else { "400 Hz narrow (-200..+200 Hz)" };
        resp.on_hover_text(format!(
            "16-bin passband channel response ({bw_lbl}, median-normalized):\n\
             Low edge: {:+.1} dB (drop {:.1} dB) · High edge: {:+.1} dB (drop {:.1} dB)\n\
             Edges that stay rolled off (flat center) when averaged over many wide bursts indicate a narrow rig IF filter (< 2.8 kHz);\n\
             a single burst can also show multipath notches.",
            e.left_edge_db,
            e.left_drop_db.max(0.0),
            e.right_edge_db,
            e.right_drop_db.max(0.0),
        ));
    } else {
        resp.on_hover_text(
            "16-bin passband channel magnitude profile H(f) from decoded bursts. Highlights rig IF filter roll-off or multipath notches.",
        );
    }
}

fn health_color(level: HealthLevel) -> Color32 {
    match level {
        HealthLevel::Neutral => Color32::from_rgb(130, 145, 165),
        HealthLevel::Good => Color32::from_rgb(120, 232, 170),
        HealthLevel::Warn => Color32::from_rgb(248, 202, 96),
        HealthLevel::Alert => Color32::from_rgb(248, 120, 96),
    }
}

fn show_channel_health_strip(ui: &mut egui::Ui, ctrl: &Arc<AppController>) {
    let (link_status, efficiency) = {
        let st = ctrl.state.lock().unwrap();
        (st.link_status.clone(), st.coaching.latest_efficiency(Instant::now()))
    };

    egui::Frame::group(ui.style())
        .fill(Color32::from_rgb(13, 18, 27))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(38, 52, 70)))
        .inner_margin(egui::Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                if let Some(st) = &link_status {
                    let h = summarize_channel_health(st);
                    if h.has_data {
                        ui.label(
                            RichText::new(format!("Doppler: {:.2} Hz", h.doppler_hz))
                                .monospace()
                                .size(11.0)
                                .color(health_color(h.doppler_level)),
                        )
                        .on_hover_text("Estimated HF ionospheric Doppler spread (Hz). Above ~2 Hz, ACM caps higher APSK gears.");

                        ui.label(
                            RichText::new(format!("Delay: {:.2} ms", h.delay_spread_ms))
                                .monospace()
                                .size(11.0)
                                .color(health_color(h.delay_level)),
                        )
                        .on_hover_text("RMS multipath delay spread (tau_rms). Above 1.5–2.25 ms, ACM holds robust gears against ISI.");

                        ui.label(
                            RichText::new(format!("QRN Blank: {:.1}%", h.blanked_pct))
                                .monospace()
                                .size(11.0)
                                .color(health_color(h.blanked_level)),
                        )
                        .on_hover_text("Percentage of RX samples clipped by the impulse QRN blanker on the latest burst.");

                        ui.label(
                            RichText::new(format!("Channel: {}", h.acm_reason))
                                .monospace()
                                .strong()
                                .size(11.0)
                                .color(health_color(h.acm_level)),
                        )
                        .on_hover_text("Explains why ACM is climbing or holding its current gear on this path.");
                    } else {
                        ui.label(
                            RichText::new("Channel Health: waiting for first decoded RX burst (Doppler · Delay Spread · QRN Blank)")
                                .monospace()
                                .size(11.0)
                                .color(Color32::from_rgb(115, 130, 150)),
                        );
                    }
                } else {
                    ui.label(
                        RichText::new("Channel Health: daemon offline")
                            .monospace()
                            .size(11.0)
                            .color(Color32::from_rgb(115, 130, 150)),
                    );
                }

                if let Some(eff) = efficiency {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let eb = eff
                            .eb_n0_db
                            .map(|e| format!(" · Eb/N0 {e:+.1} dB"))
                            .unwrap_or_default();
                        let tag = format!(
                            "{}: {:.0}% PPV ({:.0} bps){eb}",
                            if eff.ended { "Last QSO" } else { "Live QSO" },
                            eff.pct_of_ppv,
                            eff.goodput_bps
                        );
                        ui.label(
                            RichText::new(tag)
                                .monospace()
                                .size(11.0)
                                .color(Color32::from_rgb(130, 215, 245)),
                        )
                        .on_hover_text(eff.one_line_summary());
                    });
                }
            });
        });
}

fn draw_level_bar(ui: &mut egui::Ui, label: &str, rms_db: f32, peak_db: Option<f32>, hot: bool) {
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(label)
                .monospace()
                .strong()
                .size(10.5)
                .color(if hot { Color32::from_rgb(255, 95, 85) } else { Color32::from_rgb(175, 195, 215) }),
        );
        let text_reserve = 52.0 + ui.spacing().item_spacing.x;
        let w = (ui.available_width() - text_reserve).max(40.0);
        let (r, _) = ui.allocate_exact_size(Vec2::new(w, 12.0), Sense::hover());
        let p = ui.painter_at(r);
        p.rect_filled(r, 2.0, Color32::from_rgb(22, 28, 38));

        // Map -90..0 dBFS onto bar width
        let norm = ((rms_db + 90.0) / 90.0).clamp(0.0, 1.0);
        let bar_col = if rms_db > -3.0 {
            Color32::from_rgb(245, 75, 65)
        } else if rms_db > -36.0 {
            Color32::from_rgb(65, 215, 130)
        } else {
            Color32::from_rgb(75, 155, 225)
        };
        let fill = Rect::from_min_max(r.min, Pos2::new(r.left() + norm * r.width(), r.bottom()));
        p.rect_filled(fill, 2.0, bar_col);

        if let Some(pk) = peak_db {
            let pk_norm = ((pk + 90.0) / 90.0).clamp(0.0, 1.0);
            let x = r.left() + pk_norm * r.width();
            p.line_segment(
                [Pos2::new(x, r.top()), Pos2::new(x, r.bottom())],
                Stroke::new(2.0_f32, Color32::from_rgb(250, 220, 95)),
            );
        }

        ui.label(
            egui::RichText::new(format!("{rms_db:>5.0}dB"))
                .monospace()
                .size(10.0)
                .color(Color32::from_rgb(155, 170, 190)),
        );
    });
}
