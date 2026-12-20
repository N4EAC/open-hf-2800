//! Pure `ratatui` renderer for `ohf-tui` (decoupled from terminal IO for `TestBackend` tests).

use std::time::Instant;

use chrono::Utc;
use ohf_app::{
    format_rf_freq_mhz, summarize_channel_health, AppState, ConnectionState, FeatureSupport,
    FrontendParity, HealthLevel, TransferDir, UiFeature, UpdateState, CURRENT_VERSION,
};
use ohf_proto::{AdvisoryKind, LinkStatus};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Gauge, List, ListItem, Paragraph, Row, Sparkline, Table, Tabs, Wrap,
};
use ratatui::Frame;

use crate::app::{InputMode, SetupField, TuiApp, TuiTab};
use crate::parity::TuiParity;

/// Render the full `ohf-tui` frame from live `AppState` and `TuiApp` view state.
pub fn render(frame: &mut Frame<'_>, app: &TuiApp) {
    let area = frame.area();
    if area.width < 20 || area.height < 8 {
        let msg = Paragraph::new("Terminal too small (min 20x8)")
            .style(Style::default().fg(Color::Yellow));
        frame.render_widget(msg, area);
        return;
    }

    let st = app.ctrl.state.lock().unwrap();
    let logs = app.ctrl.daemon_logs.lock().unwrap();

    // Responsive vertical stack: header (2), optional compact RF deck (5), main pane, footer (3).
    let show_rf = app.show_rf_deck && area.height >= 18;
    let mut constraints = vec![Constraint::Length(2)];
    if show_rf {
        constraints.push(Constraint::Length(5));
    }
    constraints.push(Constraint::Min(6));
    constraints.push(Constraint::Length(3));

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let mut idx = 0usize;
    render_header(frame, chunks[idx], app, &st);
    idx += 1;

    if show_rf {
        render_rf_deck(frame, chunks[idx], app, &st);
        idx += 1;
    }

    let main_rect = chunks[idx];
    let footer_rect = chunks[idx + 1];

    match app.active_tab {
        TuiTab::ChatFiles => render_chat_and_files(frame, main_rect, app, &st),
        TuiTab::RapidQso => render_rapid_qso(frame, main_rect, app, &st),
        TuiTab::QueueLogs => render_queue_and_logs(frame, main_rect, app, &st, &logs),
        TuiTab::Setup => render_setup(frame, main_rect, app, &st),
        TuiTab::Help => render_help_and_parity(frame, main_rect),
        TuiTab::Roundtable => render_roundtable(frame, main_rect, &st),
        TuiTab::DeepSnr => render_deep_snr(frame, main_rect, app, &st),
    }

    render_footer(frame, footer_rect, app, &st);
}

fn render_header(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, st: &AppState) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(area);

    let ls = st.link_status.as_ref();
    let call = ls
        .map(|l| l.callsign.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let c = st.config.callsign.trim();
            if c.is_empty() {
                "N0CALL"
            } else {
                c
            }
        });

    let (conn_label, conn_color) = match &st.conn_state {
        ConnectionState::Connected { managed: true, .. } => ("LOCAL", Color::Green),
        ConnectionState::Connected { managed: false, .. } => ("REMOTE", Color::Cyan),
        ConnectionState::Connecting => ("CONNECTING", Color::Yellow),
        ConnectionState::Disconnected => ("OFFLINE", Color::DarkGray),
        ConnectionState::Error(_) => ("ERROR", Color::Red),
    };

    let freq_str = ls
        .and_then(|l| l.dial_freq_hz)
        .or((st.config.manual_freq_hz > 0.0).then_some(st.config.manual_freq_hz))
        .map(|hz| format!("{:.4} MHz", hz / 1e6))
        .unwrap_or_else(|| "--- MHz".into());

    let link_str = if let Some(l) = ls {
        let peer_part = l
            .peer
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(|p| format!(" -> {p}"))
            .unwrap_or_default();
        format!("{}{} · {} ({} bps)", l.state, peer_part, l.tx_gear, l.tx_bps)
    } else {
        "NO DAEMON".into()
    };

    let snr_str = ls
        .and_then(|l| l.rx_snr_db)
        .map(|s| format!("SNR {s:+.1}dB"))
        .unwrap_or_else(|| "SNR --".into());

    let evm_str = ls
        .and_then(|l| l.rx_evm_db)
        .map(|e| format!("EVM {e:.1}dB"))
        .unwrap_or_else(|| "EVM --".into());

    let id_str = ls
        .map(|l| format!("ID {:.0}s", l.id_due_in_sec.max(0.0)))
        .unwrap_or_else(|| "ID --".into());

    let mut top_spans = vec![
        Span::styled(
            format!(" open-hf-2800 TUI v{CURRENT_VERSION} "),
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            call,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" ["),
        Span::styled(conn_label, Style::default().fg(conn_color).add_modifier(Modifier::BOLD)),
        Span::raw("] | "),
        Span::styled(freq_str, Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
        Span::raw(" | "),
        Span::styled(link_str, Style::default().fg(Color::LightCyan)),
        Span::raw(format!(" | {snr_str} {evm_str} | {id_str}")),
    ];

    if let Some(l) = ls {
        if l.tx_hold {
            top_spans.push(Span::raw(" "));
            top_spans.push(badge("TX HOLD", Color::Black, Color::Yellow));
        }
        if l.channel_busy {
            top_spans.push(Span::raw(" "));
            top_spans.push(badge("BUSY", Color::White, Color::Red));
        }
        if l.nav_remaining_sec > 0.05 {
            top_spans.push(Span::raw(" "));
            top_spans.push(badge(
                &format!("NAV {:.1}s", l.nav_remaining_sec),
                Color::Black,
                Color::Yellow,
            ));
        }
        if !l.accept_inbound_connects {
            top_spans.push(Span::raw(" "));
            top_spans.push(badge("LISTEN OFF", Color::White, Color::Red));
        }
        if l.csma_backoff_sec > 0.05 {
            top_spans.push(Span::raw(" "));
            top_spans.push(badge(
                &format!("CSMA {:.1}s", l.csma_backoff_sec),
                Color::Black,
                Color::LightBlue,
            ));
        }
        if !l.qsy_state.is_empty() && l.qsy_state != "idle" {
            top_spans.push(Span::raw(" "));
            let lbl = if l.qsy_state == "awaiting_approval" {
                format!(
                    "QSY REQ {:.3} (/qsy-accept)",
                    l.qsy_target_hz.unwrap_or(0.0) / 1e6
                )
            } else {
                format!(
                    "QSY {} {:.3} ({:.0}s)",
                    l.qsy_state.to_ascii_uppercase(),
                    l.qsy_target_hz.unwrap_or(0.0) / 1e6,
                    l.qsy_remaining_sec
                )
            };
            top_spans.push(badge(&lbl, Color::White, Color::Magenta));
        }
        if l.rx_scans_shed_recent > 0 {
            top_spans.push(Span::raw(" "));
            top_spans.push(badge(
                &format!("RX CPU LOAD ({})", l.rx_scans_shed_recent),
                Color::Black,
                Color::LightRed,
            ));
        }
    }

    let coach = st.coaching.snapshot(Instant::now());
    if let Some(alert) = &coach.tx_drive_alert {
        top_spans.push(Span::raw(" "));
        top_spans.push(badge(alert.pill_label(), Color::Black, Color::LightRed));
    }
    if let Some(alert) = &coach.narrow_filter_alert {
        top_spans.push(Span::raw(" "));
        top_spans.push(badge(alert.pill_label(), Color::Black, Color::Yellow));
    }
    if let Some(adv) = ls.and_then(|l| l.bandplan_advisory.as_ref()) {
        top_spans.push(Span::raw(" "));
        let (lbl, bg) = match adv.kind {
            AdvisoryKind::SuggestNarrow => (
                format!("BANDPLAN ≤{}Hz (/narrow on)", adv.max_bw_hz.max(500)),
                Color::Yellow,
            ),
            AdvisoryKind::Keepout => ("KEEP-OUT".to_owned(), Color::LightRed),
            AdvisoryKind::ModeOrChannel => ("BANDPLAN".to_owned(), Color::Yellow),
        };
        top_spans.push(badge(&lbl, Color::Black, bg));
    }
    if st.auto_cq.active {
        top_spans.push(Span::raw(" "));
        top_spans.push(badge(
            &format!("AUTO-CQ {}s", st.auto_cq.remaining_next_tx_sec()),
            Color::Black,
            Color::Green,
        ));
    }
    if let UpdateState::Available(rel) = &st.update_state {
        top_spans.push(Span::raw(" "));
        top_spans.push(badge(
            &format!("UPDATE {}", rel.tag_name),
            Color::Black,
            Color::LightGreen,
        ));
    }

    frame.render_widget(Paragraph::new(Line::from(top_spans)), rows[0]);

    // Row 2: Tab strip
    let titles: Vec<Line> = TuiTab::ALL.iter().map(|t| Line::from(t.title())).collect();
    let tabs = Tabs::new(titles)
        .select(app.active_tab as usize)
        .style(Style::default().fg(Color::Gray))
        .highlight_style(
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
        .divider(" | ");
    frame.render_widget(tabs, rows[1]);
}

fn render_rf_deck(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, st: &AppState) {
    let wf = &st.waterfall;
    let title = format!(
        " RF Deck (0-{:.1} kHz | Slot {:.0} Hz | {:.0} fps | F2 hide) ",
        wf.max_display_hz() / 1000.0,
        app.active_slot_hz(),
        wf.measured_fps
    );
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.height < 2 || inner.width < 16 {
        return;
    }

    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .split(inner);

    // Top row: RX / TX dBFS level gauges + TX CHECK status
    let meters = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(38),
            Constraint::Percentage(38),
            Constraint::Percentage(24),
        ])
        .split(split[0]);

    let rx_pct = dbfs_to_percent(wf.rx_rms_dbfs);
    let rx_color = if wf.rx_peak_dbfs > -3.0 {
        Color::Red
    } else if wf.rx_rms_dbfs > -45.0 {
        Color::Green
    } else {
        Color::Cyan
    };
    let rx_gauge = Gauge::default()
        .gauge_style(Style::default().fg(rx_color).bg(Color::DarkGray))
        .percent(rx_pct)
        .label(format!("RX {:+.0}dBFS (pk {:+.0})", wf.rx_rms_dbfs, wf.rx_peak_dbfs));
    frame.render_widget(rx_gauge, meters[0]);

    let tx_pct = dbfs_to_percent(wf.tx_rms_dbfs);
    let tx_gauge = Gauge::default()
        .gauge_style(Style::default().fg(Color::Yellow).bg(Color::DarkGray))
        .percent(tx_pct)
        .label(format!("TX {:+.0}dBFS", wf.tx_rms_dbfs));
    frame.render_widget(tx_gauge, meters[1]);

    let tx_chk = st
        .link_status
        .as_ref()
        .map(|l| format!(" TXCHK: {}", l.tx_check.state))
        .unwrap_or_else(|| " TXCHK: --".into());
    frame.render_widget(
        Paragraph::new(tx_chk).style(Style::default().fg(Color::Gray)),
        meters[2],
    );

    // Bottom row(s): Resampled live spectrum sparkline (0..max_display_hz)
    let width = split[1].width as usize;
    let spark_data = downsample_spectrum(&wf.spectrum_db, width);
    let spark = Sparkline::default()
        .data(&spark_data)
        .max(100)
        .style(Style::default().fg(Color::LightCyan));
    frame.render_widget(spark, split[1]);
}

fn render_chat_and_files(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, st: &AppState) {
    let show_files_side = area.width >= 96 && !st.transfers.is_empty();
    let (chat_area, files_area) = if show_files_side {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(68), Constraint::Percentage(32)])
            .split(area);
        (cols[0], Some(cols[1]))
    } else if !st.transfers.is_empty() && area.height >= 14 {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(6), Constraint::Length(5)])
            .split(area);
        (rows[0], Some(rows[1]))
    } else {
        (area, None)
    };

    // Chat transcript
    let ls = st.link_status.as_ref();
    let mut lines: Vec<Line> = Vec::with_capacity(st.chat.len().max(1));
    if st.chat.is_empty() {
        lines.push(Line::from(Span::styled(
            "No messages yet. Press '/' or 'i' to chat or run /connect <CALL>, /cq, /qsy 20m, /help.",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        for msg in &st.chat {
            let ts = msg.utc.format("%H:%M:%S").to_string();
            let mut spans = vec![Span::styled(
                format!("[{ts}] "),
                Style::default().fg(Color::DarkGray),
            )];
            if let Some(freq_s) = format_rf_freq_mhz(msg.rf_freq_hz) {
                spans.push(Span::styled(
                    format!("{freq_s} "),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            let from_style = if msg.is_system {
                Style::default().fg(Color::Yellow)
            } else if msg.is_local {
                Style::default()
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .fg(Color::LightCyan)
                    .add_modifier(Modifier::BOLD)
            };
            spans.push(Span::styled(format!("{}: ", msg.from), from_style));
            spans.push(Span::raw(msg.text.as_str()));
            if let Some((state, reason, left, _)) = msg.tx_badge(ls) {
                let badge_color = match state.as_str() {
                    "acked" | "sent" => Color::Green,
                    "sending" | "tx" => Color::Cyan,
                    "waiting" | "queued" => Color::Yellow,
                    _ => Color::Red,
                };
                let extra = if let Some(sec) = left {
                    format!(" {sec:.0}s")
                } else if !reason.is_empty() {
                    format!(" {reason}")
                } else {
                    String::new()
                };
                spans.push(Span::styled(
                    format!(" [{state}{extra}]"),
                    Style::default().fg(badge_color),
                ));
            }
            lines.push(Line::from(spans));
        }
    }

    let chat_body = Paragraph::new(lines).wrap(Wrap { trim: false });
    let scroll_from_top =
        scroll_top_for_bottom_offset(&chat_body, chat_area, app.chat_scroll_from_bottom);

    let chat_title = if app.chat_scroll_from_bottom > 0 {
        format!(
            " Chat & Datagrams (scrolled +{} lines, End=latest) ",
            app.chat_scroll_from_bottom
        )
    } else {
        " Chat & Datagrams (i/Enter=type, /=cmd, j/k=scroll) ".into()
    };
    let chat_widget = chat_body
        .block(
            Block::default()
                .title(chat_title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        )
        .scroll((scroll_from_top, 0));
    frame.render_widget(chat_widget, chat_area);

    if let Some(f_rect) = files_area {
        let items: Vec<ListItem> = st
            .transfers
            .iter()
            .rev()
            .take(8)
            .map(|t| {
                let arrow = match t.dir {
                    TransferDir::Outgoing => "TX",
                    TransferDir::Incoming => "RX",
                };
                let pct = t
                    .bytes_done
                    .saturating_mul(100)
                    .checked_div(t.size)
                    .map(|p| p.min(100))
                    .unwrap_or(if t.done { 100 } else { 0 });
                let status = if let Some(err) = &t.error {
                    format!("ERR: {err}")
                } else if t.done {
                    match t.sha_ok {
                        Some(true) => "OK (SHA256)".into(),
                        Some(false) => "SHA MISMATCH".into(),
                        None => "DONE".into(),
                    }
                } else {
                    format!("{pct}% ({}/{})", t.bytes_done, t.size)
                };
                let color = if t.error.is_some() || t.sha_ok == Some(false) {
                    Color::Red
                } else if t.done {
                    Color::Green
                } else {
                    Color::Yellow
                };
                ListItem::new(Line::from(vec![
                    Span::styled(format!("[{arrow}] "), Style::default().fg(color)),
                    Span::raw(format!("{} ({}) — {status}", t.name, t.peer)),
                ]))
            })
            .collect();
        let files_widget = List::new(items).block(
            Block::default()
                .title(" File Transfers (/file <path>, /fileabort [tx|rx]) ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Blue)),
        );
        frame.render_widget(files_widget, f_rect);
    }
}

fn render_rapid_qso(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, st: &AppState) {
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(area);

    // Top: Heard stations table
    let now = Utc::now();
    let rows: Vec<Row> = st
        .heard
        .values()
        .enumerate()
        .map(|(i, h)| {
            let age_s = (now - h.last_seen).num_seconds().max(0);
            let age_str = if age_s < 60 {
                format!("{age_s}s")
            } else {
                format!("{}m", age_s / 60)
            };
            let style = if i == app.heard_selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            Row::new(vec![
                Cell::from(h.callsign.clone()),
                Cell::from(format!("{:+.1}", h.snr_db)),
                Cell::from(format!("{:.1}", h.evm_db)),
                Cell::from(format!("{:.0}", h.carrier_hz)),
                Cell::from(h.gear.clone()),
                Cell::from(h.grid.clone()),
                Cell::from(age_str),
                Cell::from(h.rx_count.to_string()),
            ])
            .style(style)
        })
        .collect();

    let header = Row::new(["Call", "SNR", "EVM", "Hz", "Gear", "Grid", "Age", "Rx#"])
        .style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        );
    let heard_title = format!(
        " Heard Stations ({}) | Enter=Connect c=CQ a=Auto-CQ s=Slot({:.0}Hz) l=Log C=Clear ",
        st.heard.len(),
        app.active_slot_hz()
    );
    let table = Table::new(
        rows,
        [
            Constraint::Length(10),
            Constraint::Length(7),
            Constraint::Length(7),
            Constraint::Length(6),
            Constraint::Length(5),
            Constraint::Length(8),
            Constraint::Length(6),
            Constraint::Min(4),
        ],
    )
    .header(header)
    .block(
        Block::default()
            .title(heard_title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    );
    frame.render_widget(table, split[0]);

    // Bottom: 4-slot QSO feed + Channel Health / Coaching card
    let bottom = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(62), Constraint::Percentage(38)])
        .split(split[1]);

    let feed_items: Vec<ListItem> = if st.qso_feed.is_empty() {
        vec![ListItem::new(Span::styled(
            "Listening across narrowband 4-slot & wide channels...",
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        st.qso_feed
            .iter()
            .rev()
            .take(16)
            .map(|q| {
                let snr = q
                    .snr_db
                    .map(|s| format!("{s:+.0}dB"))
                    .unwrap_or_else(|| "--".into());
                let style = if q.addressed_to_us {
                    Style::default()
                        .fg(Color::LightGreen)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                let rf_prefix = format_rf_freq_mhz(q.rf_freq_hz)
                    .map(|f| format!("{f} "))
                    .unwrap_or_default();
                ListItem::new(Line::from(Span::styled(
                    format!(
                        "{} {rf_prefix}{:.0}Hz {} {}->{}: {}",
                        q.utc.format("%H:%M"),
                        q.carrier_hz,
                        snr,
                        q.src,
                        q.dst,
                        q.text
                    ),
                    style,
                )))
            })
            .collect()
    };
    let feed = List::new(feed_items).block(
        Block::default()
            .title(" 4-Slot Rapid QSO Feed ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Blue)),
    );
    frame.render_widget(feed, bottom[0]);

    render_channel_health_card(frame, bottom[1], st);
}

fn render_channel_health_card(frame: &mut Frame<'_>, area: Rect, st: &AppState) {
    let mut lines: Vec<Line> = Vec::new();
    if let Some(ls) = st.link_status.as_ref() {
        let h = summarize_channel_health(ls);
        if h.has_data {
            lines.push(Line::from(vec![
                Span::raw("Doppler: "),
                Span::styled(
                    format!("{:.2} Hz", h.doppler_hz),
                    Style::default().fg(health_color(h.doppler_level)),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::raw("Delay:   "),
                Span::styled(
                    format!("{:.2} ms", h.delay_spread_ms),
                    Style::default().fg(health_color(h.delay_level)),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::raw("Blanked: "),
                Span::styled(
                    format!("{:.1}%", h.blanked_pct),
                    Style::default().fg(health_color(h.blanked_level)),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::raw("ACM:     "),
                Span::styled(h.acm_reason, Style::default().fg(health_color(h.acm_level))),
            ]));
        } else {
            lines.push(Line::from(Span::styled(
                "Waiting for decoded burst telemetry...",
                Style::default().fg(Color::DarkGray),
            )));
        }
    } else {
        lines.push(Line::from(Span::styled(
            "Daemon not connected.",
            Style::default().fg(Color::DarkGray),
        )));
    }

    let coach = st.coaching.snapshot(Instant::now());
    if let Some(a) = &coach.tx_drive_alert {
        lines.push(Line::from(Span::styled(
            format!("! {}: EVM {:.1}dB @ {:+.0}dB", a.pill_label(), a.peer_evm_db, a.peer_snr_db),
            Style::default().fg(Color::LightRed).add_modifier(Modifier::BOLD),
        )));
    }
    if let Some(a) = &coach.narrow_filter_alert {
        lines.push(Line::from(Span::styled(
            format!("! {}: -{:.1}/-{:.1} dB", a.pill_label(), a.left_drop_db, a.right_drop_db),
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        )));
    }
    if let Some(eff) = coach
        .active_session_efficiency
        .as_ref()
        .or(coach.last_session_efficiency.as_ref())
    {
        lines.push(Line::from(Span::styled(
            format!(
                "Session {}: {} B in {:.0}s",
                eff.peer,
                eff.app_bytes_tx + eff.app_bytes_rx,
                eff.duration_sec
            ),
            Style::default().fg(Color::Cyan),
        )));
    }

    let card = Paragraph::new(lines)
        .block(
            Block::default()
                .title(" Channel Health & Coaching ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Green)),
        )
        .wrap(Wrap { trim: true });
    frame.render_widget(card, area);
}

fn render_queue_and_logs(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    st: &AppState,
    logs: &std::collections::VecDeque<String>,
) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Percentage(42),
            Constraint::Min(5),
        ])
        .split(area);

    // Top bar: Winlink / Pat + KISS + Calling Band presets
    let wl_state = if !st.config.winlink_enabled {
        "DISABLED".to_owned()
    } else if st.winlink_connected {
        format!(
            "CONNECTED (:{}/:{} buf {} B)",
            st.config.winlink_ctrl_port, st.config.winlink_data_port, st.winlink_buffer_bytes
        )
    } else {
        format!(
            "LISTENING (:{}/:{})",
            st.config.winlink_ctrl_port, st.config.winlink_data_port
        )
    };
    let kiss_state = if st.config.kiss_enabled {
        format!("ON (:{} TCP)", st.config.kiss_port)
    } else {
        "OFF".into()
    };
    let active_bp = &st.active_bandplan().profile;
    let presets: String = active_bp
        .all_calling_presets()
        .into_iter()
        .take(6)
        .map(|(_, c)| {
            let short = ohf_app::calling_preset_short_label(&c.label, c.mode);
            format!("{short}={:.3}", c.dial_hz as f64 / 1e6)
        })
        .collect::<Vec<_>>()
        .join(" ");
    let bar = Paragraph::new(format!(
        "Winlink/Pat: {wl_state} | KISS: {kiss_state} | [{}] Presets (f=cycle, b=Beacon): {presets}",
        active_bp.id
    ))
    .block(
        Block::default()
            .title(" Winlink / KISS / Band QSY ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Blue)),
    );
    frame.render_widget(bar, chunks[0]);

    // Middle: Pending & Recent TX Queue
    let ls: Option<&LinkStatus> = st.link_status.as_ref();
    let mut rows: Vec<Row> = Vec::new();
    if let Some(l) = ls {
        for (i, p) in l.tx_pending.iter().enumerate() {
            let style = if i == app.tx_pending_selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Yellow)
            };
            let exp = p
                .expires_in_sec
                .map(|s| format!("{s:.0}s"))
                .unwrap_or_else(|| "never".into());
            rows.push(
                Row::new(vec![
                    Cell::from(format!("#{}", p.seq)),
                    Cell::from(p.kind.clone()),
                    Cell::from(p.gear.clone()),
                    Cell::from(p.state.clone()),
                    Cell::from(format!("exp {exp}")),
                    Cell::from(p.reason.clone()),
                ])
                .style(style),
            );
        }
        for h in l.tx_history.iter().rev().take(10) {
            let color = match h.state.as_str() {
                "sent" => Color::Green,
                "canceled" | "expired" => Color::DarkGray,
                "failed" => Color::Red,
                _ => Color::Cyan,
            };
            rows.push(
                Row::new(vec![
                    Cell::from(format!("#{}", h.seq)),
                    Cell::from(h.kind.clone()),
                    Cell::from(h.gear.clone()),
                    Cell::from(h.state.clone()),
                    Cell::from(h.utc.clone()),
                    Cell::from(h.reason.clone()),
                ])
                .style(Style::default().fg(color)),
            );
        }
    }
    let q_header = Row::new(["Seq", "Kind", "Gear", "State", "Time/Exp", "Reason"]).style(
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    );
    let q_table = Table::new(
        rows,
        [
            Constraint::Length(7),
            Constraint::Length(14),
            Constraint::Length(5),
            Constraint::Length(10),
            Constraint::Length(12),
            Constraint::Min(10),
        ],
    )
    .header(q_header)
    .block(
        Block::default()
            .title(" Pending & Recent TX Queue (x=Cancel, X=Cancel All) ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    );
    frame.render_widget(q_table, chunks[1]);

    // Bottom: Live daemon log tail
    let log_lines: Vec<Line> = if logs.is_empty() {
        vec![Line::from(Span::styled(
            "No local supervised daemon logs (attach mode logs via journalctl -u ohf-modemd).",
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        logs.iter().map(|s| Line::from(s.as_str())).collect()
    };
    let log_body = Paragraph::new(log_lines).wrap(Wrap { trim: false });
    let scroll_top = scroll_top_for_bottom_offset(&log_body, chunks[2], app.logs_scroll_from_bottom);
    let log_box = log_body
        .block(
            Block::default()
                .title(" Daemon Log Tail (PgUp/PgDn=scroll, End=latest) ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray)),
        )
        .scroll((scroll_top, 0));
    frame.render_widget(log_box, chunks[2]);
}

fn render_setup(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, st: &AppState) {
    let mut psk_warnings = st.config.pskreporter_setup_warnings();
    let running_psk = matches!(st.conn_state, ConnectionState::Connected { .. })
        .then(|| st.link_status.as_ref().and_then(|ls| ls.pskreporter_active))
        .flatten();
    if let Some(warning) = st.config.pskreporter_running_mismatch_warning(running_psk) {
        psk_warnings.push(warning);
    }
    let bottom_h = if psk_warnings.is_empty() {
        4
    } else {
        (4 + psk_warnings.len() as u16 * 2).min(area.height.saturating_sub(6).max(4))
    };
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(6), Constraint::Length(bottom_h)])
        .split(area);

    let total = SetupField::ALL.len();
    let visible_rows = split[0].height.saturating_sub(3) as usize;
    let start_idx = if visible_rows > 0 && app.setup_selected >= visible_rows {
        app.setup_selected + 1 - visible_rows
    } else {
        0
    };

    let rows: Vec<Row> = SetupField::ALL
        .iter()
        .enumerate()
        .skip(start_idx)
        .take(visible_rows.max(1))
        .map(|(i, &field)| {
            let selected = i == app.setup_selected;
            let val = if selected && app.input_mode == InputMode::SetupEdit {
                format!("{}_", app.setup_edit_buf)
            } else {
                match field {
                    SetupField::AudioIn if !st.audio_inputs.is_empty() => {
                        ohf_app::audio_select::audio_selection_text(
                            &st.config.audio_in,
                            &st.audio_inputs,
                        )
                    }
                    SetupField::AudioOut if !st.audio_outputs.is_empty() => {
                        ohf_app::audio_select::audio_selection_text(
                            &st.config.audio_out,
                            &st.audio_outputs,
                        )
                    }
                    _ => field.value_from(&st.config),
                }
            };
            let style = if selected {
                if app.input_mode == InputMode::SetupEdit {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Yellow)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                }
            } else {
                Style::default()
            };
            Row::new(vec![Cell::from(field.label()), Cell::from(val)]).style(style)
        })
        .collect();

    let dirty_mark = if app.setup_dirty { " *UNSAVED*" } else { "" };
    let title = format!(
        " Setup & Rig ({}/{total}){dirty_mark} | Enter=Edit/Toggle S=Save&Reconnect R=Probe T=PTT D=Diag U=Update ",
        app.setup_selected + 1
    );
    let table = Table::new(
        rows,
        [Constraint::Percentage(44), Constraint::Percentage(56)],
    )
    .header(
        Row::new(["Setting", "Value"]).style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    )
    .block(
        Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    );
    frame.render_widget(table, split[0]);

    // Bottom: Update + Device Probe status box
    let update_line = match &st.update_state {
        UpdateState::Idle => format!("Version v{CURRENT_VERSION} — press U or /update to check releases."),
        UpdateState::Checking => "Checking GitHub Releases...".into(),
        UpdateState::UpToDate { latest_tag } => format!(
            "Up to date (v{CURRENT_VERSION}, latest {}).",
            latest_tag.as_deref().unwrap_or(CURRENT_VERSION)
        ),
        UpdateState::Available(rel) => format!(
            "Update {} available! Press U or /update-install to download & verify.",
            rel.tag_name
        ),
        UpdateState::Downloading { version, stage } => format!("Updating to {version}: {stage}"),
        UpdateState::ManualInstallReady {
            version,
            file_path,
            command_hint,
            ..
        } => {
            if let Some(cmd) = command_hint {
                format!("Verified {version} at {} — run: {cmd}", file_path.display())
            } else {
                format!("Verified {version} saved to {}", file_path.display())
            }
        }
        UpdateState::LaunchingInstaller { version, detail } => {
            format!("Applying {version}: {detail}")
        }
        UpdateState::Error(e) => format!("Update error: {e}"),
    };
    let dev_line = if st.devices_probing {
        "Probing local audio/serial devices...".into()
    } else if let Some(err) = &st.device_probe_error {
        format!("Device probe error: {err}")
    } else {
        format!(
            "Probed devices: {} audio in, {} audio out, {} serial ports (press R to refresh).",
            st.audio_inputs.len(),
            st.audio_outputs.len(),
            st.serial_ports.len()
        )
    };
    let mut info_lines = vec![Line::from(update_line), Line::from(dev_line)];
    for w in &psk_warnings {
        info_lines.push(Line::from(Span::styled(
            format!("PSKReporter: {w}"),
            Style::default().fg(Color::Yellow),
        )));
    }
    let info_title = if psk_warnings.is_empty() {
        " Updates & Devices "
    } else {
        " Updates, Devices & Warnings "
    };
    let info = Paragraph::new(info_lines)
        .block(
            Block::default()
                .title(info_title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(if psk_warnings.is_empty() {
                    Color::DarkGray
                } else {
                    Color::Yellow
                })),
        )
        .wrap(Wrap { trim: true });
    frame.render_widget(info, split[1]);
}

fn render_roundtable(frame: &mut Frame<'_>, area: Rect, st: &AppState) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(6)])
        .split(area);

    let ls = st.link_status.as_ref();
    let groups_str = ls
        .map(|l| {
            if l.joined_talkgroups.is_empty() {
                "(none — use /join #PNWNET)".to_owned()
            } else {
                l.joined_talkgroups.join(", ")
            }
        })
        .unwrap_or_else(|| "(offline)".to_owned());
    let relay_str = ls
        .map(|l| {
            if l.unattended {
                "DISABLED (--unattended)".to_owned()
            } else if l.relay_enabled {
                format!("ON ({} relayed)", l.relay_tx_count)
            } else {
                format!("off ({} relayed)", l.relay_tx_count)
            }
        })
        .unwrap_or_else(|| "off".to_owned());
    let mac_str = ls
        .map(|l| {
            if l.nav_remaining_sec > 0.05 {
                format!(
                    "NAV {:.1}s ({})",
                    l.nav_remaining_sec,
                    l.nav_source.as_deref().unwrap_or("3rd-party")
                )
            } else if l.csma_backoff_sec > 0.05 {
                format!("CSMA {:.1}s", l.csma_backoff_sec)
            } else {
                "Clear".to_owned()
            }
        })
        .unwrap_or_else(|| "Clear".to_owned());

    let hdr = Paragraph::new(Line::from(vec![
        Span::styled("Groups: ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::raw(groups_str),
        Span::raw("  |  "),
        Span::styled("1-Hop Relay: ", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
        Span::raw(relay_str),
        Span::raw("  |  "),
        Span::styled("MAC: ", Style::default().fg(Color::LightGreen).add_modifier(Modifier::BOLD)),
        Span::raw(mac_str),
    ]))
    .block(
        Block::default()
            .title(" #TALKGROUP Roundtable & Shared-Channel MAC ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    );
    frame.render_widget(hdr, rows[0]);

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(rows[1]);

    // Left: #TALKGROUP feed
    let mut feed_lines: Vec<Line> = Vec::new();
    if st.talkgroup_feed.is_empty() {
        feed_lines.push(Line::from(Span::styled(
            "No roundtable messages yet. Use /join #PNWNET and /say #PNWNET <msg>.",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        for m in &st.talkgroup_feed {
            let mut spans = vec![
                Span::styled(
                    format!("{} ", m.ts.format("%H:%M:%S")),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(
                    format!("{} ", m.group),
                    Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    m.orig.clone(),
                    Style::default()
                        .fg(if m.outgoing { Color::Green } else { Color::Yellow })
                        .add_modifier(Modifier::BOLD),
                ),
            ];
            if let Some(ref via) = m.via {
                spans.push(Span::styled(
                    format!(" (via {via})"),
                    Style::default().fg(Color::LightYellow),
                ));
            }
            spans.push(Span::raw(format!(": {}", m.text)));
            feed_lines.push(Line::from(spans));
        }
    }
    let feed = Paragraph::new(feed_lines)
        .block(
            Block::default()
                .title(" Roundtable Feed (/say <#GROUP> <text>, /relay last) ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray)),
        )
        .wrap(Wrap { trim: false });
    let scroll_y = scroll_top_for_bottom_offset(&feed, cols[0], 0);
    frame.render_widget(feed.scroll((scroll_y, 0)), cols[0]);

    // Right: FLAMP Multicast Bulletins
    let mut bul_lines: Vec<Line> = Vec::new();
    if st.bulletins.is_empty() {
        bul_lines.push(Line::from(Span::styled(
            "No active bulletins. Use /bulletin send <#GROUP> <title> | <text>",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        for b in st.bulletins.iter().rev() {
            let title = if b.title.is_empty() {
                "(awaiting hdr)"
            } else {
                b.title.as_str()
            };
            let sha_tag = match b.sha_ok {
                Some(true) => " [SHA OK]",
                Some(false) => " [SHA FAIL]",
                None => "",
            };
            bul_lines.push(Line::from(vec![
                Span::styled(
                    format!("#{} ", b.bid),
                    Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                ),
                Span::styled(title.to_owned(), Style::default().add_modifier(Modifier::BOLD)),
                Span::raw(format!(
                    " {}->{} {}/{}{}",
                    b.orig, b.dst, b.received_blocks, b.total_blocks, sha_tag
                )),
            ]));
            if !b.missing_blocks.is_empty() || b.want_header {
                bul_lines.push(Line::from(Span::styled(
                    format!(
                        "   missing {:?}{} (/bulletin req {} {})",
                        b.missing_blocks,
                        if b.want_header { " +hdr" } else { "" },
                        b.orig,
                        b.bid
                    ),
                    Style::default().fg(Color::Yellow),
                )));
            }
            if !b.pending_fill_requesters.is_empty() {
                bul_lines.push(Line::from(Span::styled(
                    format!(
                        "   fill req from {}: {:?} (/bulletin fill {})",
                        b.pending_fill_requesters.join(","),
                        b.pending_fill_blocks,
                        b.bid
                    ),
                    Style::default().fg(Color::LightRed),
                )));
            }
            if let Some(ref p) = b.saved_path {
                bul_lines.push(Line::from(Span::styled(
                    format!("   saved: {p}"),
                    Style::default().fg(Color::Green),
                )));
            }
        }
    }
    let bul = Paragraph::new(bul_lines)
        .block(
            Block::default()
                .title(" FLAMP Bulletins (/bulletin list|send|file|req|fill) ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray)),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(bul, cols[1]);
}

fn render_help_and_parity(frame: &mut Frame<'_>, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(44), Constraint::Percentage(56)])
        .split(area);

    let keys = vec![
        Line::from(Span::styled(
            "Global Safety & Navigation",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("  F10 / Ctrl+A  : ABORT TX & Auto-CQ"),
        Line::from("  F8  / Ctrl+T  : Toggle TX HOLD"),
        Line::from("  F9            : Send CW ID Now"),
        Line::from("  F2            : Toggle RF Spectrum Deck"),
        Line::from("  1-6 / Alt+1-6 : Switch Tabs (Tab/Shift+Tab)"),
        Line::from("  / or i or :   : Focus Chat / Slash Command"),
        Line::from("  Ctrl+Q / q    : Clean Quit"),
        Line::from(""),
        Line::from(Span::styled(
            "Slash Commands",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("  /connect <CALL> [GEAR] [HZ]   /disconnect"),
        Line::from("  /file <PATH>                  /fileabort [tx|rx]   /abort"),
        Line::from("  /cq [MSG]   /cqmsg [TEXT]     /autocq start|stop"),
        Line::from("  /join <#GRP>  /leave <#GRP>   /groups  /say <#GRP> <msg>"),
        Line::from("  /relay [on|off|last [#GRP]]   /bulletin <list|send|file|req|fill>"),
        Line::from("  /qsy <14.145|40m|+5|-3>       /narrow on|off   /beacon   /id"),
        Line::from("  /profile [id|sync|import|duplicate|enforce|reload]"),
        Line::from("  /qsy-peer <target> [--confirm] /qsy-accept /qsy-decline /qsy-cancel"),
        Line::from("  /hold [on|off]                /ignore-busy [on|off]"),
        Line::from("  /busy <normal|low> [dB]       /tx-expire <sec|off>"),
        Line::from("  /tx-gain <0.05..1.5>          /ptt-test [ms]"),
        Line::from("  /cancel [seq|all]             /clear-heard"),
        Line::from("  /log <CALL> [rst_s] [rst_r]   /diag [summary]"),
        Line::from("  /update   /update-install     /quit"),
    ];
    let help = Paragraph::new(keys)
        .block(
            Block::default()
                .title(" Hotkeys & Slash Commands ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(help, cols[0]);

    // Live compiler-enforced GUI <-> TUI parity matrix
    let rows: Vec<Row> = UiFeature::ALL
        .iter()
        .map(|&f| {
            let sup = TuiParity::support_for(f);
            let (tag, color) = match sup {
                FeatureSupport::Supported(_) => ("TUI", Color::Green),
                FeatureSupport::Adapted(_) => ("ADAPT", Color::Cyan),
                FeatureSupport::GuiOnly(_) => ("GUI", Color::DarkGray),
            };
            Row::new(vec![
                Cell::from(tag).style(Style::default().fg(color).add_modifier(Modifier::BOLD)),
                Cell::from(f.title()),
                Cell::from(sup.detail()),
            ])
        })
        .collect();
    let parity_tbl = Table::new(
        rows,
        [
            Constraint::Length(6),
            Constraint::Percentage(36),
            Constraint::Percentage(58),
        ],
    )
    .header(
        Row::new(["Mode", "Feature", "TUI Mapping"]).style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    )
    .block(
        Block::default()
            .title(" GUI <-> TUI Parity Contract ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Green)),
    );
    frame.render_widget(parity_tbl, cols[1]);
}

fn render_deep_snr(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, st: &AppState) {
    let wf = &st.ohfd_waterfall;
    let ls = st.link_status.as_ref();
    let enabled = ls
        .and_then(|l| l.ohfd_enabled)
        .unwrap_or(st.config.ohfd_enabled);
    let center_hz = ls
        .and_then(|l| l.ohfd_center_hz)
        .unwrap_or(st.config.ohfd_center_hz);
    let rx_cnt = ls.map(|l| l.ohfd_rx_count).unwrap_or(0);
    let tx_cnt = ls.map(|l| l.ohfd_tx_count).unwrap_or(0);
    let tx_active = ls.map(|l| l.ohfd_tx_active).unwrap_or(false);
    let scan_ms = ls.and_then(|l| l.ohfd_last_scan_ms).unwrap_or(0.0);
    let backoff_db = st.config.ohfd_tx_backoff_db_clamped();
    let est_w = ohf_proto::format_power_watts(st.config.estimated_ohfd_tx_watts());
    let pwr_lbl = match st.config.effective_ohfd_tx_power_dbm() {
        Some(p) => ohf_proto::format_ohfd_power_dbm(p),
        None => "N/A".to_owned(),
    };
    let tier = match app.ohfd_tier_idx % 3 {
        1 => "OHFD60",
        2 => "OHFD120",
        _ => "OHFD30",
    };

    let wf_rows_h = (area.height / 3).clamp(5, 10);
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(5),
            Constraint::Length(wf_rows_h + 3),
            Constraint::Min(5),
        ])
        .split(area);

    // 1. Controls & status bar
    let mut ctrl_spans = vec![
        Span::styled(
            if enabled { "RX: ON " } else { "RX: OFF" },
            Style::default()
                .fg(if enabled { Color::Green } else { Color::DarkGray })
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if tx_active {
        ctrl_spans.push(Span::styled(
            "  [TX ACTIVE]",
            Style::default()
                .fg(Color::LightRed)
                .add_modifier(Modifier::BOLD),
        ));
    }
    ctrl_spans.push(Span::raw(format!(
        "  Center: {center_hz:.0} Hz (±100)  Scroll: {:.0}s/row  Tier: {tier}  |  RX {rx_cnt}  TX {tx_cnt}  scan {scan_ms:.0}ms",
        wf.effective_row_sec()
    )));
    let ctrl_line = Line::from(ctrl_spans);
    let drive_str = ohf_proto::format_ohfd_drive_db(backoff_db);
    let drive_line = Line::from(vec![
        Span::styled(
            format!("Drive: {drive_str} (~{est_w})"),
            Style::default().fg(if st.config.estimated_ohfd_tx_watts() >= 25.0 {
                Color::Yellow
            } else {
                Color::Cyan
            }),
        ),
        Span::raw(format!("  |  Payload Pwr: {pwr_lbl}")),
    ]);
    let help_line = if let Some(err) = ls.and_then(|l| l.ohfd_last_error.as_deref()) {
        Line::from(Span::styled(
            format!("ERR: {err}"),
            Style::default().fg(Color::LightRed),
        ))
    } else {
        Line::from(Span::styled(
            "[b]x2 TX  [x] Stop TX  [-/+] Drive  [t] Tier  [e] RX  [v] Scroll  [d] Dump  [c] Clear  |  /ohfd backoff|pwr|abort",
            Style::default().fg(Color::DarkGray),
        ))
    };
    let ctrl_box = Paragraph::new(vec![ctrl_line, drive_line, help_line]).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Deep-SNR Asynchronous Sub-Band (OHFD30/60/120) "),
    );
    frame.render_widget(ctrl_box, sections[0]);

    // 2. Zoomed slow waterfall (Unicode shade intensity)
    let inner_w = sections[1].width.saturating_sub(2) as usize;
    let vis_rows = sections[1].height.saturating_sub(3) as usize;
    let mut wf_lines: Vec<Line> = Vec::with_capacity(vis_rows + 1);
    let left_hz = wf.min_hz();
    let mid_hz = wf.center_hz;
    let right_hz = wf.max_hz();
    let ruler_left = format!("{left_hz:.0}");
    let ruler_mid = format!("{mid_hz:.0} Hz");
    let ruler_right = format!("{right_hz:.0}");
    let pad_l = inner_w
        .saturating_sub(ruler_left.len() + ruler_mid.len() + ruler_right.len())
        / 2;
    let pad_r = inner_w.saturating_sub(
        ruler_left.len() + pad_l + ruler_mid.len() + ruler_right.len(),
    );
    wf_lines.push(Line::from(Span::styled(
        format!(
            "{ruler_left}{}{ruler_mid}{}{ruler_right}",
            " ".repeat(pad_l),
            " ".repeat(pad_r)
        ),
        Style::default().fg(Color::Yellow),
    )));

    const SHADES: [char; 6] = [' ', '·', '░', '▒', '▓', '█'];
    let floor_db = st.config.ref_level_db - st.config.dyn_range_db.max(10.0);
    let span_db = st.config.dyn_range_db.max(10.0);
    for age in 0..vis_rows {
        let mut s = String::with_capacity(inner_w);
        if let Some(raw_row) = wf.row_by_age(age) {
            let cols = ohf_app::downsample_u8_max(raw_row, inner_w);
            for b in cols {
                let db = ohf_proto::u8_to_dbfs(b);
                let norm = ((db - floor_db) / span_db).clamp(0.0, 1.0);
                let idx = (norm * 5.0).round() as usize;
                s.push(SHADES[idx.min(5)]);
            }
        } else if age == 0 {
            let msg = "waiting for 800 Hz OHFD sub-band rows (1 s/row)...";
            let truncated: String = msg.chars().take(inner_w).collect();
            s.push_str(&truncated);
        }
        wf_lines.push(Line::from(Span::styled(
            s,
            Style::default().fg(Color::Cyan),
        )));
    }
    let wf_widget = Paragraph::new(wf_lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(format!(
                " Zoomed Waterfall ({:.0} Hz, {:.2} Hz/bin, {:.0}s/row) ",
                wf.span_hz,
                wf.hz_per_bin(),
                wf.effective_row_sec()
            )),
    );
    frame.render_widget(wf_widget, sections[1]);

    // 3. OHFD Heard / Decodes table (newest first)
    let header = Row::new(vec![
        "UTC", "Tier", "Callsign", "Grid", "Pwr", "SNR", "Drift", "Stage", "Hz", "Payload",
    ])
    .style(
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    );
    let rows: Vec<Row> = st
        .ohfd_rx_log
        .iter()
        .rev()
        .enumerate()
        .map(|(i, r)| {
            let ts = r.ts_utc.get(11..19).unwrap_or(&r.ts_utc).to_owned();
            let pwr = r
                .power_dbm
                .map(|p| format!("{p:+}"))
                .unwrap_or_else(|| "N/A".into());
            let style = if i == app.ohfd_selected {
                Style::default()
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            Row::new(vec![
                Cell::from(ts),
                Cell::from(r.tier.clone()),
                Cell::from(r.full_callsign.clone()),
                Cell::from(r.grid.clone().unwrap_or_else(|| "NO_FIX".into())),
                Cell::from(pwr),
                Cell::from(format!("{:+.1}", r.snr_2500_db)),
                Cell::from(format!("{:+.2}", r.drift_hz_per_min)),
                Cell::from(r.decoder_stage.clone()),
                Cell::from(format!("{:.1}", r.carrier_hz)),
                Cell::from(r.payload_summary()),
            ])
            .style(style)
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(8),
            Constraint::Length(7),
            Constraint::Length(11),
            Constraint::Length(6),
            Constraint::Length(4),
            Constraint::Length(6),
            Constraint::Length(6),
            Constraint::Length(5),
            Constraint::Length(6),
            Constraint::Min(10),
        ],
    )
    .header(header)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(format!(" OHFD Heard / Decodes ({}) ", st.ohfd_rx_log.len())),
    );
    frame.render_widget(table, sections[2]);
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, st: &AppState) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Length(1)])
        .split(area);

    let (mode_tag, border_color) = match app.input_mode {
        InputMode::Command => ("INPUT", Color::Yellow),
        InputMode::SetupEdit => ("EDIT", Color::Yellow),
        InputMode::Normal => ("NORMAL", Color::DarkGray),
    };
    let prefix = format!("[{mode_tag}] > ");
    let prefix_w = display_width(&prefix);
    let text_cols = (rows[0].width as usize).saturating_sub(prefix_w);
    // Scroll the input horizontally so the cursor is always on screen.
    let (view_start, cursor_col) = input_view(&app.input, app.input_cursor, text_cols);
    let input_text = if app.input.is_empty() && app.input_mode != InputMode::Command {
        Span::styled(
            "Press 'i' or '/' to send chat or slash command (/connect, /qsy, /file, /help)...",
            Style::default().fg(Color::DarkGray),
        )
    } else {
        Span::raw(&app.input[view_start..])
    };
    let input_box = Paragraph::new(Line::from(vec![
        Span::styled(
            prefix,
            Style::default()
                .fg(border_color)
                .add_modifier(Modifier::BOLD),
        ),
        input_text,
    ]))
    .block(
        Block::default()
            .borders(Borders::TOP)
            .border_style(Style::default().fg(border_color)),
    );
    frame.render_widget(input_box, rows[0]);

    if app.input_mode == InputMode::Command {
        let cur_x = rows[0]
            .x
            .saturating_add((prefix_w + cursor_col).min(u16::MAX as usize) as u16)
            .min(rows[0].x + rows[0].width.saturating_sub(1));
        frame.set_cursor_position((cur_x, rows[0].y + 1));
    }

    // Bottom notice / safety bar: async daemon notices newer than the local banner win so
    // rejections (e.g. STREAM_ABORT against an older peer) are never hidden behind a green banner.
    let status_line = if st.last_notice_seq > app.status_banner_notice_seq {
        if let Some(notice) = &st.last_notice {
            Line::from(Span::styled(
                notice.as_str(),
                Style::default().fg(Color::Yellow),
            ))
        } else {
            Line::from(Span::styled(
                "F10/Ctrl+A Abort | F8/Ctrl+T Hold | F9 ID | F2 RF Deck | 1-6 Tabs | F1 Help | Ctrl+Q Quit",
                Style::default().fg(Color::DarkGray),
            ))
        }
    } else if let Some((msg, is_err)) = &app.status_banner {
        Line::from(Span::styled(
            msg.as_str(),
            Style::default().fg(if *is_err { Color::LightRed } else { Color::LightGreen }),
        ))
    } else if let Some(notice) = &st.last_notice {
        Line::from(Span::styled(
            notice.as_str(),
            Style::default().fg(Color::Yellow),
        ))
    } else {
        Line::from(Span::styled(
            "F10/Ctrl+A Abort | F8/Ctrl+T Hold | F9 ID | F2 RF Deck | 1-6 Tabs | F1 Help | Ctrl+Q Quit",
            Style::default().fg(Color::DarkGray),
        ))
    };
    frame.render_widget(Paragraph::new(status_line), rows[1]);
}

fn badge<'a>(label: &str, fg: Color, bg: Color) -> Span<'a> {
    Span::styled(
        format!(" {label} "),
        Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD),
    )
}

fn health_color(level: HealthLevel) -> Color {
    match level {
        HealthLevel::Good => Color::Green,
        HealthLevel::Warn => Color::Yellow,
        HealthLevel::Alert => Color::LightRed,
        HealthLevel::Neutral => Color::Gray,
    }
}

fn dbfs_to_percent(db: f32) -> u16 {
    if !db.is_finite() {
        return 0;
    }
    let norm = ((db + 96.0) / 96.0).clamp(0.0, 1.0);
    (norm * 100.0).round() as u16
}

/// Terminal display width of `s` in columns (wide characters such as emoji and CJK count 2).
fn display_width(s: &str) -> usize {
    Span::raw(s).width()
}

/// Horizontal view of a single-line input `cols` columns wide: returns the byte offset of the
/// first visible character and the cursor's column within the view. Scrolls just enough to
/// keep the cursor (a byte index on a char boundary) on screen, leaving room for it to sit
/// after the last character.
fn input_view(input: &str, cursor: usize, cols: usize) -> (usize, usize) {
    let cursor = cursor.min(input.len());
    if cols == 0 {
        return (cursor, 0);
    }
    let mut start = 0;
    while display_width(&input[start..cursor]) > cols - 1 {
        start += input[start..].chars().next().map(char::len_utf8).unwrap_or(1);
    }
    (start, display_width(&input[start..cursor]))
}

/// Top scroll offset that shows the bottom of a wrapped, fully bordered paragraph, moved up by
/// `from_bottom` rows. Counts *wrapped* rows (not logical lines), so long messages that wrap
/// never push the newest rows below the box.
fn scroll_top_for_bottom_offset(body: &Paragraph<'_>, area: Rect, from_bottom: u16) -> u16 {
    let inner_w = area.width.saturating_sub(2);
    let inner_h = area.height.saturating_sub(2) as usize;
    let rows = body.line_count(inner_w);
    let max_scroll = rows.saturating_sub(inner_h).min(u16::MAX as usize) as u16;
    max_scroll.saturating_sub(from_bottom.min(max_scroll))
}

fn downsample_spectrum(bins_db: &[f32], target_width: usize) -> Vec<u64> {
    if target_width == 0 || bins_db.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(target_width);
    let n = bins_db.len();
    for x in 0..target_width {
        let start = (x * n) / target_width;
        let end = (((x + 1) * n) / target_width).max(start + 1).min(n);
        let mut peak = -120.0_f32;
        for &v in &bins_db[start..end] {
            if v.is_finite() && v > peak {
                peak = v;
            }
        }
        // Map -110..=-10 dBFS into 0..=100 for Sparkline clarity on HF noise floors.
        let scaled = ((peak + 110.0) / 100.0).clamp(0.0, 1.0);
        out.push((scaled * 100.0).round() as u64);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ohf_app::{AppController, ClientConfig, HeardEntry};
    use ohf_proto::{dbfs_to_u8, FftRow, AUDIO_FS_HZ};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::sync::Arc;

    fn render_to_string(app: &TuiApp, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| render(f, app)).unwrap();
        let buf = term.backend().buffer();
        let mut s = String::new();
        for y in 0..height {
            for x in 0..width {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        s
    }

    fn seeded_app() -> TuiApp {
        let cfg = ClientConfig {
            callsign: "NT7S".into(),
            grid: "CN85".into(),
            ..ClientConfig::default()
        };
        let ctrl = Arc::new(AppController::new(cfg, Arc::new(|| {})));
        {
            let mut st = ctrl.state.lock().unwrap();
            st.conn_state = ConnectionState::Connected {
                host: "127.0.0.1".into(),
                api_port: 7350,
                telemetry_port: 7351,
                managed: false,
            };
            st.link_status = Some(
                serde_json::from_value(serde_json::json!({
                    "callsign": "NT7S",
                    "state": "CONNECTED",
                    "peer": "W7AW",
                    "session_id": 1,
                    "last_disconnect_reason": null,
                    "tx_gear": "G4",
                    "tx_bps": 3600,
                    "narrow_only": false,
                    "narrow_locked": false,
                    "unattended": false,
                    "regulatory_blocks": 0,
                    "channel_busy": false,
                    "ignore_busy": false,
                    "session_carrier_hz": 1500.0,
                    "narrow_slots_hz": [600.0, 1150.0, 1700.0, 2250.0],
                    "monitor_dgrams": true,
                    "dial_freq_hz": 14_115_000.0,
                    "rx_snr_db": 16.5,
                    "rx_evm_db": -18.2,
                    "tx_check": { "state": "OK", "reports": 3, "best_evm_db": -22.0 },
                    "rx_cfo_hz": 0.0,
                    "hum_freq_hz": 0.0,
                    "delay_spread_ms": 0.0,
                    "doppler_coherence": 1.0,
                    "tx_queue_bytes": 0,
                    "pending_dgrams": 0,
                    "pending_beacons": 0,
                    "heard_count": 1,
                    "in_flight_seq": null,
                    "in_flight_rv": null,
                    "frames_tx": 10,
                    "frames_rx": 12,
                    "harq_repairs_tx": 0,
                    "harq_repairs_rx": 0,
                    "bytes_tx_app": 120,
                    "bytes_rx_app": 240,
                    "bytes_tx_wire": 400,
                    "id_due_in_sec": 512.0
                }))
                .unwrap(),
            );
            st.push_chat("W7AW", "Hello over HF!", false, false);
            st.push_chat("NT7S", "Solid copy on 20m.", true, false);
            st.heard.insert(
                "W7AW".into(),
                HeardEntry {
                    callsign: "W7AW".into(),
                    last_seen: Utc::now(),
                    snr_db: 16.5,
                    evm_db: -18.2,
                    carrier_hz: 1500.0,
                    rf_freq_hz: Some(14_115_000.0),
                    gear: "G4".into(),
                    grid: "CN87".into(),
                    caps: vec![],
                    last_kind: "DATA".into(),
                    rx_count: 5,
                },
            );
            let mut bins = vec![dbfs_to_u8(-95.0); 308];
            bins[120] = dbfs_to_u8(-28.0);
            st.waterfall.push_fft_row(
                &FftRow {
                    ts_us: 1_000_000,
                    fs_hz: AUDIO_FS_HZ,
                    fft_size: 4096,
                    bin_start: 0,
                    state_flags: 0,
                    rx_rms_dbfs: -42.0,
                    rx_peak_dbfs: -18.0,
                    tx_rms_dbfs: -120.0,
                    bins,
                },
                0.5,
            );
        }
        TuiApp::new(ctrl, true)
    }

    #[test]
    fn input_view_tracks_display_width_and_scrolls_to_the_cursor() {
        // Wide characters count two columns each.
        let s = "73 \u{1F44D}\u{1F44D} tnx";
        assert_eq!(input_view(s, s.len(), 80), (0, 3 + 2 + 2 + 4));
        // Short input: no scroll; cursor mid-text.
        assert_eq!(input_view("hello", 2, 10), (0, 2));
        // Long input scrolls so the cursor (at the end) stays on screen.
        let long = "x".repeat(50);
        let (start, col) = input_view(&long, long.len(), 20);
        assert_eq!(col, 19);
        assert_eq!(start, 31);
        // Never splits a multi-byte character.
        let wide = "\u{1F44D}".repeat(30);
        let (start, col) = input_view(&wide, wide.len(), 21);
        assert!(wide.is_char_boundary(start));
        assert!(col <= 20);
    }

    #[test]
    fn newest_chat_message_stays_visible_when_long_messages_wrap() {
        let mut app = seeded_app();
        app.active_tab = TuiTab::ChatFiles;
        {
            let mut st = app.ctrl.state.lock().unwrap();
            st.chat.clear();
            st.transfers.clear();
            for i in 0..12 {
                st.push_chat(
                    "W7AW",
                    format!("message {i}: {}", "long wrapped words ".repeat(12)),
                    false,
                    false,
                );
            }
            st.push_chat("W7AW", "NEWEST-REPLY-MARKER", false, false);
        }
        let out = render_to_string(&app, 80, 24);
        assert!(
            out.contains("NEWEST-REPLY-MARKER"),
            "newest chat line hidden below the box when earlier lines wrap:\n{out}"
        );
    }

    #[test]
    fn header_shows_listen_off_while_a_tnc_client_has_paused_the_modem() {
        let app = seeded_app();
        assert!(!render_to_string(&app, 160, 30).contains("LISTEN OFF"));
        if let Some(ls) = app.ctrl.state.lock().unwrap().link_status.as_mut() {
            ls.accept_inbound_connects = false;
        }
        let out = render_to_string(&app, 160, 30);
        assert!(out.contains("LISTEN OFF"), "LISTEN OFF badge missing from header:\n{out}");
    }

    #[test]
    fn all_tabs_render_cleanly_at_80x24_and_120x40_without_panicking() {
        let mut app = seeded_app();
        for &(w, h) in &[(80u16, 24u16), (120, 40), (60, 18)] {
            for tab in TuiTab::ALL {
                app.active_tab = tab;
                let out = render_to_string(&app, w, h);
                assert!(
                    out.contains("NT7S"),
                    "tab {tab:?} at {w}x{h} missing callsign:\n{out}"
                );
            }
        }
        // Tiny terminal degrades cleanly without panicking.
        let tiny = render_to_string(&app, 15, 5);
        assert!(tiny.contains("Terminal") || !tiny.is_empty());
    }

    #[test]
    fn deep_snr_tab_renders_drive_power_help_and_error_without_clipping_and_preserves_refusal() {
        let mut app = seeded_app();
        app.active_tab = TuiTab::DeepSnr;
        {
            let mut st = app.ctrl.state.lock().unwrap();
            st.config.pwr_dbm = 50;
            st.config.ohfd_tx_backoff_db = 10.0;
            if let Some(ls) = st.link_status.as_mut() {
                ls.ohfd_tx_active = true;
                ls.ohfd_tx_backoff_supported = false;
                ls.ohfd_last_error = None;
            }
        }
        let out_help = render_to_string(&app, 120, 30);
        assert!(out_help.contains("[TX ACTIVE]"), "missing TX ACTIVE:\n{out_help}");
        assert!(out_help.contains("Drive: -10 dB (~10 W)"), "missing Drive line:\n{out_help}");
        assert!(out_help.contains("Payload Pwr: 40 dBm (10 W)"), "missing Payload Pwr:\n{out_help}");
        assert!(out_help.contains("[x] Stop TX"), "help_line was clipped:\n{out_help}");

        // Error line must also render cleanly inside the 5-row header box.
        {
            let mut st = app.ctrl.state.lock().unwrap();
            if let Some(ls) = st.link_status.as_mut() {
                ls.ohfd_last_error = Some("OHFD TX aborted by operator".into());
            }
        }
        let out_err = render_to_string(&app, 120, 30);
        assert!(
            out_err.contains("ERR: OHFD TX aborted by operator"),
            "ERR line was clipped:\n{out_err}"
        );

        // Pressing [b] twice against an old daemon must show the refusal notice, not "Queued...".
        app.handle_key(crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('b')));
        app.handle_key(crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('b')));
        let out_refused = render_to_string(&app, 120, 30);
        assert!(
            out_refused.contains("too old"),
            "old-daemon backoff refusal notice was hidden behind Queued banner:\n{out_refused}"
        );
    }

    #[test]
    fn keybindings_navigate_tabs_toggle_rf_deck_and_trigger_safety_hotkeys() {
        let mut app = seeded_app();
        assert_eq!(app.active_tab, TuiTab::ChatFiles);
        assert!(app.show_rf_deck);

        app.handle_key(KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE));
        assert!(!app.show_rf_deck);

        app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
        assert_eq!(app.active_tab, TuiTab::RapidQso);
        let qso_screen = render_to_string(&app, 100, 30);
        assert!(qso_screen.contains("W7AW"));

        app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
        assert_eq!(app.active_tab, TuiTab::Roundtable);

        app.handle_key(KeyEvent::new(KeyCode::Char('6'), KeyModifiers::NONE));
        assert_eq!(app.active_tab, TuiTab::Help);
        let help_screen = render_to_string(&app, 120, 35);
        assert!(help_screen.contains("Parity Contract"));

        // Global Abort works even while typing in Command mode
        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        assert_eq!(app.input_mode, InputMode::Command);
        app.handle_key(KeyEvent::new(KeyCode::F(10), KeyModifiers::NONE));
        assert!(
            app.status_banner
                .as_ref()
                .map(|(m, _)| m.contains("ABORT"))
                .unwrap_or(false)
        );

        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL));
        assert!(app.should_quit);
    }

    /// Review of 4c5287a: a notice raised while a command runs (here `/file` on an oversized
    /// file) must win over the command's own "Queued ..." banner.
    #[test]
    fn notice_raised_during_command_supersedes_its_banner_pr81() {
        let mut app = seeded_app();
        let big = std::env::temp_dir().join(format!("ohf_tui_big_{}.bin", std::process::id()));
        std::fs::File::create(&big)
            .unwrap()
            .set_len(ohf_proto::MAX_FILE_SIZE_BYTES as u64 + 1)
            .unwrap();
        let (outcome, seq_before) = app.run_command(&format!("/file {}", big.display()));
        app.show_outcome(outcome, seq_before);
        let screen = render_to_string(&app, 160, 30);
        let _ = std::fs::remove_file(&big);
        assert!(
            screen.contains("Cannot send file"),
            "the size-limit error must not hide behind 'Queued file transfer':\n{screen}"
        );
    }

    #[test]
    fn async_daemon_rejection_supersedes_local_banner_and_offline_hides_psk_mismatch() {
        let mut app = seeded_app();
        // Local command banner set (e.g. /fileabort)
        app.set_notice("Requested abort of outgoing (TX) file transfer...", false);
        let screen_before = render_to_string(&app, 120, 30);
        assert!(screen_before.contains("Requested abort of outgoing (TX) file transfer..."));

        // Async daemon rejection arrives via set_last_notice -> must supersede local green banner!
        app.ctrl.state.lock().unwrap().set_last_notice(
            "The connected station runs an older version that cannot abort a file transfer; disconnect to stop it.",
        );
        let screen_after = render_to_string(&app, 120, 30);
        assert!(
            screen_after.contains("older version"),
            "async daemon rejection must supersede older local banner:\n{screen_after}"
        );

        // Next local command banner takes precedence again
        app.set_notice("Disconnect requested.", false);
        let screen_next = render_to_string(&app, 120, 30);
        assert!(screen_next.contains("Disconnect requested."));

        // Low #1: Setup PSKReporter mismatch warning is hidden while offline even with stale link_status
        {
            let mut st = app.ctrl.state.lock().unwrap();
            st.config.daemon_mode = ohf_app::DaemonMode::ManagedLocal;
            st.config.pskreporter_enabled = true;
            st.conn_state = ConnectionState::Disconnected;
            if let Some(ls) = st.link_status.as_mut() {
                ls.pskreporter_active = Some(false);
            }
        }
        app.active_tab = TuiTab::Setup;
        let setup_offline = render_to_string(&app, 120, 30);
        assert!(
            !setup_offline.contains("running modem was started without"),
            "offline Setup must not show stale running-daemon mismatch warning"
        );
    }

    fn color_name(c: Color) -> &'static str {
        match c {
            Color::Reset => "reset",
            Color::Black => "black",
            Color::Red => "red",
            Color::Green => "green",
            Color::Yellow => "yellow",
            Color::Blue => "blue",
            Color::Magenta => "magenta",
            Color::Cyan => "cyan",
            Color::Gray => "gray",
            Color::DarkGray => "dark_gray",
            Color::LightRed => "light_red",
            Color::LightGreen => "light_green",
            Color::LightYellow => "light_yellow",
            Color::LightBlue => "light_blue",
            Color::LightMagenta => "light_magenta",
            Color::LightCyan => "light_cyan",
            Color::White => "white",
            _ => "reset",
        }
    }

    fn dump_buffer_json(app: &TuiApp, w: u16, h: u16, path: &std::path::Path) {
        let backend = TestBackend::new(w, h);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            render(f, app);
        })
        .unwrap();
        let cursor_pos = (app.input_mode == InputMode::Command)
            .then(|| term.get_cursor_position().ok().map(|p| (p.x, p.y)))
            .flatten();
        let buf = term.backend().buffer();
        let mut rows = Vec::with_capacity(h as usize);
        for y in 0..h {
            let mut row = Vec::with_capacity(w as usize);
            for x in 0..w {
                let c = &buf[(x, y)];
                row.push(serde_json::json!({
                    "s": c.symbol(),
                    "fg": color_name(c.fg),
                    "bg": color_name(c.bg),
                    "b": c.modifier.contains(Modifier::BOLD),
                    "d": c.modifier.contains(Modifier::DIM),
                    "r": c.modifier.contains(Modifier::REVERSED),
                }));
            }
            rows.push(row);
        }
        let doc = serde_json::json!({
            "width": w,
            "height": h,
            "cursor": cursor_pos,
            "rows": rows,
        });
        std::fs::write(path, serde_json::to_vec(&doc).unwrap()).unwrap();
    }

    /// Reproducible documentation screenshot capture (run on `random` via
    /// `cargo test -p ohf-tui -- capture_tui_doc_buffers --ignored --nocapture`,
    /// then render & annotate with `python3 docs/scripts/annotate_tui_screenshots.py`).
    #[test]
    #[ignore]
    fn capture_tui_doc_buffers() {
        use chrono::Duration as ChronoDuration;
        use ohf_app::{BulletinItem, FileTransferItem, QsoFeedItem, TalkgroupMessage, TransferDir};

        let cfg = ClientConfig {
            callsign: "NT7S-1".into(),
            grid: "CN85kc".into(),
            ..Default::default()
        };
        let ctrl = Arc::new(AppController::new(cfg, Arc::new(|| {})));
        {
            let mut st = ctrl.state.lock().unwrap();
            st.conn_state = ConnectionState::Connected {
                host: "100.64.0.12".into(),
                api_port: 7350,
                telemetry_port: 7351,
                managed: false,
            };
            st.link_status = Some(
                serde_json::from_str(
                    r##"{
                        "callsign": "NT7S-1",
                        "state": "CONNECTED",
                        "peer": "W7AW",
                        "session_id": 18977,
                        "last_disconnect_reason": null,
                        "tx_gear": "G4",
                        "tx_bps": 5400,
                        "narrow_only": false,
                        "narrow_locked": false,
                        "unattended": false,
                        "regulatory_blocks": 0,
                        "channel_busy": false,
                        "ignore_busy": false,
                        "session_carrier_hz": 1500.0,
                        "narrow_slots_hz": [600.0, 1150.0, 1700.0, 2250.0],
                        "monitor_dgrams": true,
                        "dial_freq_hz": 14115000.0,
                        "cat_live": true,
                        "cat_rig_model": 3073,
                        "cat_rig_name": "Icom IC-7300",
                        "rx_snr_db": 19.4,
                        "rx_evm_db": -27.2,
                        "tx_check": {
                            "state": "confirmed",
                            "reports": 14,
                            "best_evm_db": -27.2,
                            "best_peer": "W7AW",
                            "best_gear": "G4"
                        },
                        "rx_cfo_hz": 4.2,
                        "hum_freq_hz": 0.0,
                        "delay_spread_ms": 0.42,
                        "doppler_coherence": 0.996,
                        "rx_channel_seq": 12,
                        "rx_doppler_hz": 0.35,
                        "rx_blanked_frac": 0.004,
                        "rx_h_profile_db": [-1.2, -0.6, -0.2, 0.1, 0.3, 0.5, 0.2, 0.0, -0.1, 0.2, 0.4, 0.1, -0.2, -0.5, -0.9, -1.3],
                        "rx_h_profile_wide": true,
                        "tx_queue_bytes": 1240,
                        "pending_dgrams": 0,
                        "pending_beacons": 0,
                        "heard_count": 4,
                        "in_flight_seq": 42,
                        "in_flight_rv": 0,
                        "frames_tx": 18,
                        "frames_rx": 21,
                        "harq_repairs_tx": 1,
                        "harq_repairs_rx": 0,
                        "bytes_tx_app": 14200,
                        "bytes_rx_app": 18800,
                        "bytes_tx_wire": 16400,
                        "id_due_in_sec": 482.0,
                        "profile_id": "us-fcc",
                        "profile_name": "United States (FCC Part 97)",
                        "joined_talkgroups": ["#PNWNET", "#ARES"],
                        "relay_enabled": true,
                        "relay_tx_count": 2,
                        "qsy_auto_same_band": true,
                        "qsy_auto_bands": ["40m", "20m"]
                    }"##,
                )
                .unwrap(),
            );
            if let Some(ls) = st.link_status.clone() {
                st.coaching.on_link_status(&ls, Instant::now());
            }

            // Realistic SSB 2.8 kHz passband FFT spectrum + RX audio meter
            let n_bins = st.waterfall.n_bins;
            let hz_per_bin = (AUDIO_FS_HZ as f32) / 4096.0;
            let mut bins = vec![0u8; n_bins];
            let mut rng: u64 = 0x5EED_2800_1234_5678;
            for (i, b) in bins.iter_mut().enumerate() {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let u = ((rng >> 40) as f32) / (1u64 << 24) as f32;
                let f = (i as f32) * hz_per_bin;
                let mut db = if f < 220.0 {
                    -96.0 + (f / 220.0) * 18.0
                } else if f > 2900.0 {
                    (-78.0 - (f - 2900.0) * 0.045).max(-108.0)
                } else {
                    -76.0 + (u - 0.5) * 6.0
                };
                // Active 2.4 kHz wide G4 burst around 1500 Hz
                if (350.0..=2650.0).contains(&f) {
                    let edge = ((f - 350.0) / 140.0).min((2650.0 - f) / 140.0).clamp(0.0, 1.0);
                    db = db.max(-34.0 * edge - 76.0 * (1.0 - edge) + (u - 0.5) * 4.0);
                }
                *b = dbfs_to_u8(db);
            }
            st.waterfall.push_fft_row(
                &FftRow {
                    ts_us: 1_000_000,
                    fs_hz: AUDIO_FS_HZ,
                    fft_size: 4096,
                    bin_start: 0,
                    state_flags: 0,
                    rx_rms_dbfs: -31.0,
                    rx_peak_dbfs: -19.0,
                    tx_rms_dbfs: -120.0,
                    bins,
                },
                0.5,
            );
            st.waterfall.measured_fps = 12.0;

            st.push_chat("SYSTEM", "Link state -> CONNECTED (peer: W7AW)", false, true);
            st.push_chat("NT7S-1", "GM from Amity OR! Signal is solid +19 dB here on 20m.", true, false);
            st.push_chat("W7AW", "Solid copy in Seattle! ACM stepped straight up to G4 (5400 bps).", false, false);
            st.push_chat("FILE", "Received 'wx_chart_pnw.png' (SHA-256 PASS)", false, true);
            st.push_chat("NT7S-1", "Got the weather chart cleanly, sending field report now.", true, false);

            st.transfers.push(FileTransferItem {
                id: 1,
                dir: TransferDir::Incoming,
                name: "wx_chart_pnw.png".into(),
                peer: "W7AW".into(),
                size: 18_420,
                bytes_done: 18_420,
                sha256: "9686ed8dd5bfd7fb1f0735a43bfb9fcb5b7b511e7c3e6731ba116e84dce1c4ba".into(),
                sha_ok: Some(true),
                path: Some("/home/jason/.local/share/open-hf-2800/inbox/wx_chart_pnw.png".into()),
                done: true,
                error: None,
            });
            st.transfers.push(FileTransferItem {
                id: 2,
                dir: TransferDir::Outgoing,
                name: "report.pdf".into(),
                peer: "W7AW".into(),
                size: 10_240,
                bytes_done: 6_960,
                sha256: "4e1243bd22c66e76c2ba9eddc1f91394e57f9f83".into(),
                sha_ok: None,
                path: Some("/home/jason/Documents/report.pdf".into()),
                done: false,
                error: None,
            });

            let now = Utc::now();
            for (call, age_s, snr, evm, slot, gear, grid, rx_n) in [
                ("K7POTA", 18, 14.2, -23.1, 600.0, "N2", "CN85", 4),
                ("N7SOTA", 37, 8.6, -18.4, 1700.0, "G0", "DN06", 2),
                ("VE7DX", 64, 11.8, -21.0, 2250.0, "N3", "CN89", 3),
                ("W7AW", 4, 19.4, -27.2, 1500.0, "G4", "CN87", 21),
            ] {
                st.heard.insert(
                    call.into(),
                    HeardEntry {
                        callsign: call.into(),
                        last_seen: now - ChronoDuration::seconds(age_s),
                        snr_db: snr,
                        evm_db: evm,
                        carrier_hz: slot,
                        rf_freq_hz: Some(14_115_000.0),
                        gear: gear.into(),
                        grid: grid.into(),
                        caps: vec![],
                        last_kind: "DGRAM".into(),
                        rx_count: rx_n,
                    },
                );
            }
            for (age_s, src, dst, slot, gear, snr, text, to_us) in [
                (52, "VE7DX", "CQ", 2250.0, "N3", 11.8, "CQ DE VE7DX CN89", false),
                (37, "N7SOTA", "BEACON", 1700.0, "G0", 8.6, "Beacon DN06 37 dBm SOTA,QRP", false),
                (18, "K7POTA", "CQ", 600.0, "N2", 14.2, "CQ POTA US-3182 DE K7POTA CN85", false),
                (7, "K7POTA", "NT7S-1", 600.0, "N2", 14.8, "NT7S-1 DE K7POTA +12 CN85", true),
            ] {
                st.qso_feed.push_back(QsoFeedItem {
                    utc: now - ChronoDuration::seconds(age_s),
                    src: src.into(),
                    dst: dst.into(),
                    carrier_hz: slot,
                    rf_freq_hz: Some(14_115_000.0 + slot as f64),
                    gear: gear.into(),
                    snr_db: Some(snr),
                    text: text.into(),
                    addressed_to_us: to_us,
                });
            }
            for (age_s, group, orig, via, hop, seq, gear, snr, outgoing, text) in [
                (95, "#PNWNET", "W7AW", None, 0, 101, "G2", Some(18.6), false, "PNW Roundtable open on 14.115 MHz — check-ins welcome!"),
                (72, "#PNWNET", "NT7S-1", None, 0, 102, "G2", None, true, "NT7S-1 checking in from Amity OR (CN85kc), 1-hop relay enabled."),
                (44, "#PNWNET", "K7BOI", Some("W7AW"), 1, 103, "G2", Some(16.8), false, "K7BOI in Boise ID — skip zone to OR, thanks W7AW for 1-hop relay!"),
                (18, "#ARES", "K7ARES", None, 0, 104, "G2", Some(13.4), false, "Sending ICS-213 Yamhill County WX advisory; request fills if needed."),
            ] {
                st.talkgroup_feed.push_back(TalkgroupMessage {
                    ts: now - ChronoDuration::seconds(age_s),
                    group: group.into(),
                    orig: orig.into(),
                    via: via.map(String::from),
                    hop,
                    seq,
                    gear: gear.into(),
                    snr_db: snr,
                    outgoing,
                    text: text.into(),
                });
            }
            st.bulletins.push(BulletinItem {
                bid: 1,
                orig: "W7AW".into(),
                dst: "#PNWNET".into(),
                title: "PNW Net Schedule & Frequencies".into(),
                outgoing: false,
                phase: "complete".into(),
                total_blocks: 3,
                received_blocks: 3,
                missing_blocks: vec![],
                want_header: false,
                total_bytes: 1_420,
                sha256_hex: Some("8a4d2c91f0b17e6a".into()),
                sha_ok: Some(true),
                saved_path: Some("/home/pi/.local/share/open-hf-2800/inbox/bulletin_W7AW_1.txt".into()),
                preview_text: Some("PNW Net Tue/Thu 0300Z 7.088 & 14.115 MHz".into()),
                pending_fill_requesters: vec![],
                pending_fill_blocks: vec![],
                snr_db: Some(18.9),
                error: None,
                updated_at: now - ChronoDuration::seconds(80),
            });
            st.bulletins.push(BulletinItem {
                bid: 2,
                orig: "K7ARES".into(),
                dst: "#ARES".into(),
                title: "ICS-213 Yamhill County WX Advisory".into(),
                outgoing: false,
                phase: "receiving".into(),
                total_blocks: 6,
                received_blocks: 4,
                missing_blocks: vec![2, 5],
                want_header: false,
                total_bytes: 2_840,
                sha256_hex: None,
                sha_ok: None,
                saved_path: None,
                preview_text: None,
                pending_fill_requesters: vec!["VE7DX".into()],
                pending_fill_blocks: vec![2],
                snr_db: Some(13.4),
                error: None,
                updated_at: now - ChronoDuration::seconds(14),
            });
        }

        let out_dir = std::path::Path::new("/tmp/ohf_tui_doc_shots");
        std::fs::create_dir_all(out_dir).unwrap();

        let mut app = TuiApp::new(ctrl, true);
        app.active_tab = TuiTab::ChatFiles;
        app.input_mode = InputMode::Normal;
        dump_buffer_json(&app, 140, 26, &out_dir.join("01_tui_chat_files.json"));

        app.active_tab = TuiTab::RapidQso;
        app.heard_selected = 0; // K7POTA on 600 Hz
        app.active_slot_idx = 0; // 600 Hz
        app.input_mode = InputMode::Command;
        app.input = "/log K7POTA +14 +12 CN85 POTA US-3182".into();
        app.input_cursor = app.input.len();
        dump_buffer_json(&app, 140, 26, &out_dir.join("02_tui_rapid_qso.json"));

        app.active_tab = TuiTab::Roundtable;
        app.input_mode = InputMode::Command;
        app.input = "/bulletin req K7ARES 2".into();
        app.input_cursor = app.input.len();
        dump_buffer_json(&app, 140, 26, &out_dir.join("03_tui_roundtable.json"));
    }
}
