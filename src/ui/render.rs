//! High-craft Ratatui rendering for the Cooler btop multi-theme Telemetry interface.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Wrap,
};
use ratatui::Frame;
use std::collections::HashSet;

use super::format::{
    display_opt_f64, display_opt_u64, display_opt_usize, format_bytes, format_local_hms,
    make_gauge_spans, make_stacked_mem_spans, spark_char, truncate_ellipsis, ThemePalette,
};
use super::{AppState, ModalState, PanelFocus};
use crate::braille::make_braille_graph;

pub fn render_app(frame: &mut Frame, app: &AppState) {
    let p = app.palette();
    let area = frame.area();
    frame.render_widget(
        Block::default().style(Style::default().bg(p.bg).fg(p.text)),
        area,
    );

    let has_filter = app.filter_active;
    let has_notice = app.notice.is_some();

    let mut vertical_constraints = vec![
        Constraint::Length(1), // masthead
        Constraint::Length(1), // telemetry status strip
    ];
    if has_notice {
        vertical_constraints.push(Constraint::Length(1));
    }
    vertical_constraints.push(Constraint::Min(8)); // dashboard
    if has_filter {
        vertical_constraints.push(Constraint::Length(3));
    }
    vertical_constraints.push(Constraint::Length(1)); // footer

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(vertical_constraints)
        .split(area);

    let mut idx = 0;
    render_masthead(frame, chunks[idx], app, &p);
    idx += 1;
    render_context(frame, chunks[idx], app, &p);
    idx += 1;
    if has_notice {
        render_notice(frame, chunks[idx], app, &p);
        idx += 1;
    }
    let dash_area = chunks[idx];
    idx += 1;
    render_dashboard(frame, dash_area, app, &p);
    if has_filter {
        render_filter_bar(frame, chunks[idx], app, &p);
        idx += 1;
    }
    render_footer(frame, chunks[idx], &p);

    match &app.modal {
        ModalState::None => {}
        ModalState::Help { scroll } => render_help_modal(frame, area, *scroll, &p),
        ModalState::ProcDetails {
            pid,
            result,
            scroll,
        } => {
            render_details_modal(frame, area, *pid, result, *scroll, &p);
        }
        ModalState::Terminate {
            pid,
            name,
            confirm_selected,
            ..
        } => {
            render_terminate_modal(frame, area, *pid, name, *confirm_selected, &p);
        }
    }
}

fn render_masthead(frame: &mut Frame, area: Rect, app: &AppState, p: &ThemePalette) {
    let (host, kernel, uptime) = match app.snapshot {
        Some(ref s) => (
            s.sys.hostname.as_str(),
            s.sys.kernel.as_str(),
            s.sys.uptime.as_str(),
        ),
        None => ("system monitor", "", ""),
    };

    let (dot_color, badge_text) = if app.replay_index.is_some() {
        (p.violet, "REPLAY")
    } else if app.recording {
        (p.rose, "REC")
    } else if app.paused {
        (p.amber, "PAUSED")
    } else if !app.sample_error.is_empty() {
        (p.rose, "RETRY")
    } else if app.last_sample_time.is_some() {
        (p.mint, "LIVE")
    } else {
        (p.muted, "INIT")
    };

    let mut left_spans = vec![
        Span::styled(
            " COOLER BTOP ",
            Style::default()
                .bg(p.cyan)
                .fg(p.bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled("● ", Style::default().fg(dot_color)),
        Span::styled(
            badge_text,
            Style::default().fg(dot_color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("  {host}"),
            Style::default().fg(p.text).add_modifier(Modifier::BOLD),
        ),
    ];

    if !kernel.is_empty() && area.width >= 90 {
        left_spans.push(Span::styled(
            format!("  {kernel}  up {uptime}"),
            Style::default().fg(p.muted),
        ));
    }

    let mut right_spans: Vec<Span> = Vec::new();
    if let Some(ref snap) = app.snapshot {
        if area.width >= 100 {
            right_spans.push(Span::styled("CPU ", Style::default().fg(p.muted)));
            right_spans.push(Span::styled(
                format!("{:4.1}%  ", snap.cpu.total),
                Style::default()
                    .fg(p.thermal_color(snap.cpu.total))
                    .add_modifier(Modifier::BOLD),
            ));
            right_spans.push(Span::styled("RAM ", Style::default().fg(p.muted)));
            right_spans.push(Span::styled(
                format!("{:4.1}%  ", snap.mem.mem.percent),
                Style::default().fg(p.cyan).add_modifier(Modifier::BOLD),
            ));
        }
    }
    if app.show_pet && area.width > 24 {
        let pet = if app.pet_tick % 8 < 6 {
            "(=^.^=) "
        } else {
            "(=-.-=) "
        };
        right_spans.push(Span::styled(pet, Style::default().fg(p.mint)));
    }

    let left_len: usize = left_spans.iter().map(|s| s.content.chars().count()).sum();
    let right_len: usize = right_spans.iter().map(|s| s.content.chars().count()).sum();
    let pad = (area.width as usize).saturating_sub(left_len + right_len);
    left_spans.push(Span::raw(" ".repeat(pad)));
    left_spans.extend(right_spans);

    frame.render_widget(
        Paragraph::new(Line::from(left_spans)).style(Style::default().bg(p.panel).fg(p.text)),
        area,
    );
}

fn render_context(frame: &mut Frame, area: Rect, app: &AppState, p: &ThemePalette) {
    let sort = if app.sort_key == "memory_percent" {
        "MEM"
    } else {
        "CPU"
    };
    let mode = if app.tree_view && !app.proc_filter.is_empty() {
        "flat (filtered)"
    } else if app.tree_view {
        "tree"
    } else {
        "flat"
    };
    let count = app.displayed_procs.len();
    let total = app.snapshot.as_ref().map(|s| s.procs.len()).unwrap_or(0);

    let cadence = if let Some(ridx) = app.replay_index {
        let sampled = app
            .last_sample_time
            .map(format_local_hms)
            .unwrap_or_else(|| "waiting".to_string());
        format!("frame {}/{} @ {}", ridx + 1, app.capture.len(), sampled)
    } else if app.recording {
        format!(
            "{}s  rec {}/{}",
            app.refresh_interval,
            app.capture.len(),
            app.capture_limit
        )
    } else {
        format!("{}s tick", app.refresh_interval)
    };

    let filter_display = if app.proc_filter.is_empty() {
        "none"
    } else {
        app.proc_filter.as_str()
    };

    let mut spans = vec![
        Span::styled(format!(" {cadence}"), Style::default().fg(p.cyan)),
        Span::styled("  │  ", Style::default().fg(p.edge)),
        Span::styled(format!("sort {sort}"), Style::default().fg(p.text)),
        Span::styled(format!("  {mode}"), Style::default().fg(p.muted)),
        Span::styled("  │  ", Style::default().fg(p.edge)),
        Span::styled(
            format!("{count}/{total} tasks"),
            Style::default().fg(p.muted),
        ),
        Span::styled("  │  filter ", Style::default().fg(p.muted)),
        Span::styled(
            filter_display,
            Style::default().fg(if app.proc_filter.is_empty() {
                p.muted
            } else {
                p.mint
            }),
        ),
        Span::styled("  │  ", Style::default().fg(p.edge)),
        Span::styled(app.theme.display_name(), Style::default().fg(p.violet)),
    ];

    if area.width >= 115 {
        let sampled = app
            .last_sample_time
            .map(format_local_hms)
            .unwrap_or_else(|| "--:--:--".to_string());
        spans.push(Span::styled("  │  ", Style::default().fg(p.edge)));
        spans.push(Span::styled(
            format!("updated {sampled}"),
            Style::default().fg(p.muted),
        ));
    }

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(p.bg).fg(p.muted)),
        area,
    );
}

fn render_notice(frame: &mut Frame, area: Rect, app: &AppState, p: &ThemePalette) {
    if let Some((ref msg, is_err, _)) = app.notice {
        let color = if is_err { p.rose } else { p.amber };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    if is_err { " ! " } else { " ▸ " },
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(msg.as_str(), Style::default().fg(p.text)),
            ]))
            .style(Style::default().bg(p.panel)),
            area,
        );
    }
}

fn render_filter_bar(frame: &mut Frame, area: Rect, app: &AppState, p: &ThemePalette) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(p.cyan))
        .title(Span::styled(
            " Filter processes (Enter apply, Esc clear) ",
            Style::default().fg(p.cyan).add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(p.panel).fg(p.text));
    let text = if app.proc_filter.is_empty() {
        Line::from(Span::styled(
            "Type process name, command, user, or PID…",
            Style::default().fg(p.muted),
        ))
    } else {
        Line::from(vec![
            Span::styled(&app.proc_filter, Style::default().fg(p.text)),
            Span::styled("▌", Style::default().fg(p.mint)),
        ])
    };
    frame.render_widget(Paragraph::new(text).block(block), area);
}

fn render_footer(frame: &mut Frame, area: Rect, p: &ThemePalette) {
    let items = [
        ("p", "Pause"),
        ("r", "Rec"),
        ("e", "Replay"),
        ("f", "Filter"),
        ("t", "Tree"),
        ("T", "Theme"),
        ("c", "CPU"),
        ("m", "Mem"),
        ("k", "Term"),
        ("↵", "Inspect"),
        ("⇥", "Panels"),
        ("h", "Help"),
        ("q", "Quit"),
    ];
    let mut spans = vec![Span::raw(" ")];
    for (k, label) in items {
        spans.push(Span::styled(
            format!(" {k} "),
            Style::default()
                .bg(p.edge)
                .fg(p.cyan)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            format!(" {label}  "),
            Style::default().fg(p.muted),
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(p.panel).fg(p.muted)),
        area,
    );
}

fn render_dashboard(frame: &mut Frame, area: Rect, app: &AppState, p: &ThemePalette) {
    if area.width >= 110 {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(11),
                Constraint::Percentage(34),
                Constraint::Min(10),
            ])
            .split(area);

        // Asymmetric primary hero: CPU gets 56%, Memory gets 44%
        let top = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(56), Constraint::Percentage(44)])
            .split(rows[0]);
        render_cpu_panel(frame, top[0], app, p);
        render_mem_panel(frame, top[1], app, p);

        render_proc_panel(frame, rows[1], app, p);

        let diag_rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
            .split(rows[2]);
        let diag_top = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Ratio(1, 3),
                Constraint::Ratio(1, 3),
                Constraint::Ratio(1, 3),
            ])
            .split(diag_rows[0]);
        let diag_bot = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Ratio(1, 3), Constraint::Ratio(2, 3)])
            .split(diag_rows[1]);

        render_sysinfo_panel(frame, diag_top[0], app, p);
        render_net_panel(frame, diag_top[1], app, p);
        render_disk_panel(frame, diag_top[2], app, p);
        render_gpu_panel(frame, diag_bot[0], app, p);
        render_conns_panel(frame, diag_bot[1], app, p);
    } else if area.width >= 70 {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(10),
                Constraint::Percentage(34),
                Constraint::Percentage(33),
                Constraint::Min(6),
            ])
            .split(area);

        let top = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(52), Constraint::Percentage(48)])
            .split(rows[0]);
        render_cpu_panel(frame, top[0], app, p);
        render_mem_panel(frame, top[1], app, p);

        render_proc_panel(frame, rows[1], app, p);

        let mid = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(rows[2]);
        render_sysinfo_panel(frame, mid[0], app, p);
        render_net_panel(frame, mid[1], app, p);

        let bot = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Ratio(1, 3),
                Constraint::Ratio(1, 3),
                Constraint::Ratio(1, 3),
            ])
            .split(rows[3]);
        render_disk_panel(frame, bot[0], app, p);
        render_gpu_panel(frame, bot[1], app, p);
        render_conns_panel(frame, bot[2], app, p);
    } else {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(8),
                Constraint::Length(7),
                Constraint::Percentage(40),
                Constraint::Min(6),
            ])
            .split(area);
        render_cpu_panel(frame, rows[0], app, p);
        render_mem_panel(frame, rows[1], app, p);
        render_proc_panel(frame, rows[2], app, p);
        match app.focus {
            PanelFocus::Net => render_net_panel(frame, rows[3], app, p),
            PanelFocus::Disk => render_disk_panel(frame, rows[3], app, p),
            PanelFocus::Gpu => render_gpu_panel(frame, rows[3], app, p),
            PanelFocus::Conns => render_conns_panel(frame, rows[3], app, p),
            _ => render_sysinfo_panel(frame, rows[3], app, p),
        }
    }
}

fn panel_block<'a>(title: String, focused: bool, accent: Color, p: &ThemePalette) -> Block<'a> {
    let border_color = if focused { p.cyan } else { p.edge };
    let title_span = if focused {
        Span::styled(
            format!(" {title} "),
            Style::default()
                .bg(p.cyan)
                .fg(p.bg)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            format!(" {title} "),
            Style::default().fg(accent).add_modifier(Modifier::BOLD),
        )
    };
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color))
        .title(title_span)
        .style(Style::default().bg(p.surface).fg(p.text))
}

fn render_cpu_panel(frame: &mut Frame, area: Rect, app: &AppState, p: &ThemePalette) {
    let focused = app.focus == PanelFocus::Cpu;
    let block = panel_block("◆ CPU".to_string(), focused, p.amber, p);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref snap) = app.snapshot else {
        frame.render_widget(
            Paragraph::new("Waiting for CPU telemetry…").style(Style::default().fg(p.muted)),
            inner,
        );
        return;
    };

    let cpu = &snap.cpu;
    let width = inner.width.max(1) as usize;
    let cpu_color = p.thermal_color(cpu.total);

    let mut header_spans = vec![
        Span::styled(
            format!("{:5.1}%", cpu.total),
            Style::default().fg(cpu_color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "  {:.2} GHz  {} cores",
                cpu.freq / 1000.0,
                cpu.per_core.len()
            ),
            Style::default().fg(p.muted),
        ),
    ];
    if let Some(quota) = cpu.cgroup_cpu_quota {
        header_spans.push(Span::styled(
            format!("  (cgroup {quota:.2}c)"),
            Style::default().fg(p.violet),
        ));
    }
    if snap.sys.cpu_temp > 0.0 {
        header_spans.push(Span::styled(
            format!("  {:.1}°C", snap.sys.cpu_temp),
            Style::default().fg(if snap.sys.cpu_temp >= 80.0 {
                p.rose
            } else if snap.sys.cpu_temp >= 65.0 {
                p.amber
            } else {
                p.mint
            }),
        ));
    }

    let mut lines: Vec<Line> = vec![Line::from(header_spans)];

    // 3-row thermal-banded Braille oscilloscope
    let hist_slice: Vec<f64> = app.cpu_history.iter().copied().collect();
    let graph_rows = if inner.height >= 9 { 3 } else { 2 };
    let graph = make_braille_graph(&hist_slice, width, graph_rows);
    for (row_idx, gline) in graph.lines().enumerate() {
        let band_color = match (graph_rows, row_idx) {
            (3, 0) => p.rose,
            (3, 1) => p.amber,
            (2, 0) => p.amber,
            _ => p.mint,
        };
        lines.push(Line::from(Span::styled(
            gline.to_string(),
            Style::default().fg(band_color),
        )));
    }

    // Per-core sparkbar heatmap grid: `00 ▄ 42.1%`
    let cell_w = 12;
    let cols = ((width + 1) / cell_w).max(1);
    let mut row_spans: Vec<Span> = Vec::new();
    for (i, &load) in cpu.per_core.iter().enumerate() {
        if i > 0 && i % cols == 0 {
            lines.push(Line::from(std::mem::take(&mut row_spans)));
        } else if i % cols != 0 {
            row_spans.push(Span::raw(" "));
        }
        let cid = cpu.core_ids.get(i).copied().unwrap_or(i);
        let c_color = p.thermal_color(load);
        row_spans.push(Span::styled(
            format!("{cid:02} "),
            Style::default().fg(p.muted),
        ));
        row_spans.push(Span::styled(
            format!("{} ", spark_char(load)),
            Style::default().fg(c_color),
        ));
        row_spans.push(Span::styled(
            format!("{load:5.1}%"),
            Style::default().fg(if load >= 50.0 { c_color } else { p.text }),
        ));
    }
    if !row_spans.is_empty() {
        lines.push(Line::from(row_spans));
    }

    let scroll = app.panel_scroll(PanelFocus::Cpu);
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
}

fn render_mem_panel(frame: &mut Frame, area: Rect, app: &AppState, p: &ThemePalette) {
    let focused = app.focus == PanelFocus::Mem;
    let block = panel_block("◈ MEMORY".to_string(), focused, p.cyan, p);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref snap) = app.snapshot else {
        frame.render_widget(
            Paragraph::new("Waiting for memory telemetry…").style(Style::default().fg(p.muted)),
            inner,
        );
        return;
    };

    let mem = &snap.mem.mem;
    let swap = &snap.mem.swap;
    let bar_w = (inner.width as usize).max(4);
    let cache_buf = mem.buffers.saturating_add(mem.cached);

    let mut ram_header = vec![
        Span::styled(
            format!("RAM  {:4.1}%", mem.percent),
            Style::default()
                .fg(p.thermal_color(mem.percent))
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "  {} / {}",
                format_bytes(mem.used as f64),
                format_bytes(mem.total as f64)
            ),
            Style::default().fg(p.text),
        ),
    ];
    if mem.cgroup_limit.is_some() {
        ram_header.push(Span::styled("  (cgroup)", Style::default().fg(p.violet)));
    }

    let mut lines = vec![
        Line::from(ram_header),
        Line::from(make_stacked_mem_spans(
            mem.used, cache_buf, mem.total, bar_w, p,
        )),
        Line::from(vec![
            Span::styled("■ ", Style::default().fg(p.cyan)),
            Span::styled(
                format!("Used {}  ", format_bytes(mem.used as f64)),
                Style::default().fg(p.muted),
            ),
            Span::styled("▓ ", Style::default().fg(p.violet)),
            Span::styled(
                format!("Buf/Cache {}  ", format_bytes(cache_buf as f64)),
                Style::default().fg(p.muted),
            ),
            Span::styled(
                format!("Avail {}", format_bytes(mem.available as f64)),
                Style::default().fg(p.mint),
            ),
        ]),
        Line::raw(""),
        Line::from(vec![
            Span::styled(
                format!("SWAP {:4.1}%", swap.percent),
                Style::default().fg(p.violet).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "  {} / {}",
                    format_bytes(swap.used as f64),
                    format_bytes(swap.total as f64)
                ),
                Style::default().fg(p.text),
            ),
        ]),
        Line::from(make_gauge_spans(swap.percent, bar_w, p.violet, p.track)),
    ];

    if let Some(z) = snap.disk.zram.first() {
        lines.push(Line::from(vec![
            Span::styled(format!("{}  ", z.name), Style::default().fg(p.mint)),
            Span::styled(
                format!(
                    "{} RAM / {} orig",
                    format_bytes(z.memory_bytes as f64),
                    format_bytes(z.original_bytes as f64)
                ),
                Style::default().fg(p.muted),
            ),
        ]));
    }

    let scroll = app.panel_scroll(PanelFocus::Mem);
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
}

fn render_proc_panel(frame: &mut Frame, area: Rect, app: &AppState, p: &ThemePalette) {
    let focused = app.focus == PanelFocus::Proc;
    let sort = if app.sort_key == "memory_percent" {
        "MEM"
    } else {
        "CPU"
    };
    let mode = if app.tree_view && !app.proc_filter.is_empty() {
        "flat (filtered)"
    } else if app.tree_view {
        "tree"
    } else {
        "flat"
    };
    let count = app.displayed_procs.len();
    let total = app.snapshot.as_ref().map(|s| s.procs.len()).unwrap_or(0);
    let title = format!("▤ PROCESSES  {count}/{total}  {sort}↓  {mode}");

    let block = panel_block(title, focused, p.mint, p);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if app.displayed_procs.is_empty() {
        let msg = if app.snapshot.is_none() {
            "Waiting for the first sample…"
        } else if !app.proc_filter.is_empty() {
            "No processes match filter. Press Esc to clear."
        } else {
            "No processes in this sample."
        };
        frame.render_widget(
            Paragraph::new(msg).style(Style::default().fg(p.muted)),
            inner,
        );
        return;
    }

    let cmd_width = (inner.width as usize).saturating_sub(42).max(8);
    let header = Row::new(vec!["", "PID", "USER", "CPU%", "MEM%", "COMMAND"])
        .style(
            Style::default()
                .bg(p.panel)
                .fg(p.muted)
                .add_modifier(Modifier::BOLD),
        )
        .height(1);

    let rows: Vec<Row> = app
        .displayed_procs
        .iter()
        .enumerate()
        .map(|(i, proc_item)| {
            let selected = i == app.proc_selected_row;
            let tree_prefix = proc_item.tree_prefix.as_deref().unwrap_or("");
            let bare_name = proc_item
                .name
                .strip_prefix(tree_prefix)
                .unwrap_or(&proc_item.name);
            let display = if !proc_item.cmdline.is_empty() && proc_item.cmdline != bare_name {
                format!("{}  {}", proc_item.name, proc_item.cmdline)
            } else {
                proc_item.name.clone()
            };
            let single_line: String = display.split_whitespace().collect::<Vec<_>>().join(" ");
            let cmd = truncate_ellipsis(&single_line, cmd_width);
            let user = truncate_ellipsis(&proc_item.username, 10);
            let bg = if i % 2 == 1 { p.odd_row_bg } else { p.surface };

            let cpu_col = p.thermal_color(proc_item.cpu_percent);
            let mem_col = if proc_item.memory_percent >= 15.0 {
                p.amber
            } else {
                p.cyan
            };

            Row::new(vec![
                Cell::from(Span::styled(
                    if selected { "▸" } else { " " },
                    Style::default().fg(p.cyan),
                )),
                Cell::from(Span::styled(
                    format!("{:>6}", proc_item.pid),
                    Style::default().fg(p.muted),
                )),
                Cell::from(user),
                Cell::from(Span::styled(
                    format!(
                        "{} {:5.1}",
                        spark_char(proc_item.cpu_percent),
                        proc_item.cpu_percent
                    ),
                    Style::default().fg(cpu_col),
                )),
                Cell::from(Span::styled(
                    format!("{:5.1}", proc_item.memory_percent),
                    Style::default().fg(mem_col),
                )),
                Cell::from(cmd),
            ])
            .style(Style::default().bg(bg).fg(p.text))
        })
        .collect();

    let widths = [
        Constraint::Length(1),
        Constraint::Length(7),
        Constraint::Length(10),
        Constraint::Length(8),
        Constraint::Length(6),
        Constraint::Min(10),
    ];

    let table = Table::new(rows, widths).header(header).row_highlight_style(
        Style::default()
            .bg(p.cursor_bg)
            .fg(p.text)
            .add_modifier(Modifier::BOLD),
    );

    let mut state = TableState::default().with_selected(Some(app.proc_selected_row));
    frame.render_stateful_widget(table, inner, &mut state);
}

fn render_sysinfo_panel(frame: &mut Frame, area: Rect, app: &AppState, p: &ThemePalette) {
    let focused = app.focus == PanelFocus::Sys;
    let block = panel_block("⬡ SYSTEM".to_string(), focused, p.muted, p);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref snap) = app.snapshot else {
        frame.render_widget(
            Paragraph::new("Waiting for system telemetry…").style(Style::default().fg(p.muted)),
            inner,
        );
        return;
    };

    let sys = &snap.sys;
    let specs = &sys.specs;
    let hardware = match (&specs.vendor, &specs.product_model) {
        (Some(v), Some(m)) => format!("{v} {m}"),
        (Some(v), None) => v.clone(),
        (None, Some(m)) => m.clone(),
        (None, None) => "N/A".to_string(),
    };
    let cores = format!(
        "{} / {} phys/log",
        display_opt_usize(specs.physical_cores),
        display_opt_usize(specs.logical_cores)
    );
    let cpu_temp = if sys.cpu_temp > 0.0 {
        display_opt_f64(Some(sys.cpu_temp), "°C")
    } else {
        "N/A".to_string()
    };

    let items: Vec<(&str, String, Color)> = vec![
        ("Host", sys.hostname.clone(), p.text),
        (
            "OS",
            specs.os.clone().unwrap_or_else(|| "N/A".to_string()),
            p.text,
        ),
        ("Kernel", sys.kernel.clone(), p.muted),
        ("Model", hardware, p.text),
        (
            "CPU",
            specs.cpu_model.clone().unwrap_or_else(|| "N/A".to_string()),
            p.text,
        ),
        ("Cores", cores, p.muted),
        ("Uptime", sys.uptime.clone(), p.mint),
        (
            "Load",
            if sys.load_avg.is_empty() {
                "N/A".to_string()
            } else {
                sys.load_avg.clone()
            },
            p.cyan,
        ),
        ("Tasks", format!("{} running", sys.procs_running), p.text),
        (
            "Temp",
            cpu_temp,
            if sys.cpu_temp >= 80.0 {
                p.rose
            } else {
                p.amber
            },
        ),
        ("Battery", sys.battery.clone(), p.mint),
        (
            "FDs",
            format!("{} / {}", sys.open_fds, sys.max_fds),
            p.muted,
        ),
    ];

    let mut lines: Vec<Line> = items
        .into_iter()
        .map(|(k, v, col)| {
            Line::from(vec![
                Span::styled(format!("{k:<9}"), Style::default().fg(p.muted)),
                Span::styled(v, Style::default().fg(col)),
            ])
        })
        .collect();

    for sensor in &sys.sensors {
        if sensor.category == "CPU" && sensor.sensor_type == "temperature" {
            continue;
        }
        let val = if sensor.unit == "RPM" {
            display_opt_f64(Some(sensor.value), " RPM")
        } else {
            display_opt_f64(Some(sensor.value), &format!(" {}", sensor.unit))
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("{:<9} ", sensor.label),
                Style::default().fg(p.muted),
            ),
            Span::styled(val, Style::default().fg(p.amber)),
        ]));
    }

    if let Some(bat) = sys.battery_info.first() {
        lines.push(Line::from(vec![
            Span::styled("Power    ", Style::default().fg(p.muted)),
            Span::styled(
                format!(
                    "{}  ({}/{} Wh)",
                    display_opt_f64(bat.power_w, " W"),
                    display_opt_f64(bat.energy_now_wh, ""),
                    display_opt_f64(bat.energy_full_wh, "")
                ),
                Style::default().fg(p.text),
            ),
        ]));
    }

    let scroll = app.panel_scroll(PanelFocus::Sys);
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
}

fn render_net_panel(frame: &mut Frame, area: Rect, app: &AppState, p: &ThemePalette) {
    let focused = app.focus == PanelFocus::Net;
    let block = panel_block("⇅ NETWORK".to_string(), focused, p.cyan, p);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref snap) = app.snapshot else {
        frame.render_widget(
            Paragraph::new("Waiting for network telemetry…").style(Style::default().fg(p.muted)),
            inner,
        );
        return;
    };

    let net = &snap.net;
    let width = inner.width.max(1) as usize;
    let max_speed = app.net_max_speed.max(1024.0);
    let mut lines: Vec<Line> = Vec::new();

    for (arrow, label, cur, total, hist, color) in [
        (
            "▼",
            "RX",
            net.down,
            net.total_down,
            &app.net_down_history,
            p.cyan,
        ),
        ("▲", "TX", net.up, net.total_up, &app.net_up_history, p.mint),
    ] {
        lines.push(Line::from(vec![
            Span::styled(
                format!("{arrow} {label} {}/s", format_bytes(cur)),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  total {}", format_bytes(total as f64)),
                Style::default().fg(p.muted),
            ),
        ]));
        let pts: Vec<f64> = hist.iter().map(|&v| (v / max_speed) * 100.0).collect();
        let graph = make_braille_graph(&pts, width, 2);
        for gline in graph.lines() {
            lines.push(Line::from(Span::styled(
                gline.to_string(),
                Style::default().fg(color),
            )));
        }
    }

    lines.push(Line::from(Span::styled(
        format!("scale {}/s", format_bytes(max_speed)),
        Style::default().fg(p.muted),
    )));

    for iface in &net.interfaces {
        let (dot, state, color) = match iface.is_up {
            Some(true) => ("●", "UP", p.mint),
            Some(false) => ("○", "DOWN", p.muted),
            None => ("○", "N/A", p.muted),
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("{dot} {} {state}", iface.name),
                Style::default().fg(color),
            ),
            Span::styled(
                format!(
                    "  {}  MTU {}",
                    display_opt_u64(iface.speed_mbps, " Mbps"),
                    display_opt_u64(iface.mtu, "")
                ),
                Style::default().fg(p.muted),
            ),
        ]));
    }

    let scroll = app.panel_scroll(PanelFocus::Net);
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
}

fn render_disk_panel(frame: &mut Frame, area: Rect, app: &AppState, p: &ThemePalette) {
    let focused = app.focus == PanelFocus::Disk;
    let block = panel_block("⛁ STORAGE".to_string(), focused, p.mint, p);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref snap) = app.snapshot else {
        frame.render_widget(
            Paragraph::new("Waiting for storage telemetry…").style(Style::default().fg(p.muted)),
            inner,
        );
        return;
    };

    let disk = &snap.disk;
    let mut lines: Vec<Line> = vec![Line::from(vec![
        Span::styled("R ", Style::default().fg(p.muted)),
        Span::styled(
            format!("{}/s", format_bytes(disk.io.read_bytes)),
            Style::default().fg(p.mint).add_modifier(Modifier::BOLD),
        ),
        Span::styled("   W ", Style::default().fg(p.muted)),
        Span::styled(
            format!("{}/s", format_bytes(disk.io.write_bytes)),
            Style::default().fg(p.amber).add_modifier(Modifier::BOLD),
        ),
    ])];

    for dev in &disk.devices {
        lines.push(Line::from(vec![
            Span::styled(format!("{} ", dev.name), Style::default().fg(p.cyan)),
            Span::styled(
                dev.model.as_deref().unwrap_or(&dev.device_type).to_string(),
                Style::default().fg(p.text),
            ),
            Span::styled(
                format!(
                    " {}",
                    dev.capacity
                        .map(|c| format_bytes(c as f64))
                        .unwrap_or_else(|| "N/A".to_string())
                ),
                Style::default().fg(p.muted),
            ),
        ]));
    }

    if disk.partitions.is_empty() {
        lines.push(Line::from(Span::styled(
            "No mounted partitions",
            Style::default().fg(p.muted),
        )));
    } else {
        let bar_w = (inner.width as usize).saturating_sub(26).clamp(4, 12);
        for part in &disk.partitions {
            let m = truncate_ellipsis(&part.mount, 11);
            let col = p.thermal_color(part.percent);
            let mut spans = vec![Span::styled(
                format!("{m:<11} "),
                Style::default().fg(p.text),
            )];
            spans.extend(make_gauge_spans(part.percent, bar_w, col, p.track));
            spans.push(Span::styled(
                format!(
                    " {:4.0}% {}",
                    part.percent,
                    format_bytes(part.free as f64).replace(".0", "")
                ),
                Style::default().fg(p.muted),
            ));
            lines.push(Line::from(spans));
        }
    }

    let scroll = app.panel_scroll(PanelFocus::Disk);
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
}

fn render_gpu_panel(frame: &mut Frame, area: Rect, app: &AppState, p: &ThemePalette) {
    let focused = app.focus == PanelFocus::Gpu;
    let block = panel_block("▲ GPU".to_string(), focused, p.violet, p);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref snap) = app.snapshot else {
        frame.render_widget(
            Paragraph::new("Waiting for GPU telemetry…").style(Style::default().fg(p.muted)),
            inner,
        );
        return;
    };

    if snap.gpu.is_empty() || snap.gpu.iter().all(|g| g.name == "No GPU") {
        frame.render_widget(
            Paragraph::new("No GPU telemetry available\nCPU and memory monitoring remain active.")
                .style(Style::default().fg(p.muted)),
            inner,
        );
        return;
    }

    let bar_w = (inner.width as usize).saturating_sub(14).max(4);
    let mut lines: Vec<Line> = Vec::new();
    for (idx, gpu) in snap.gpu.iter().enumerate() {
        if idx > 0 {
            lines.push(Line::raw(""));
        }
        lines.push(Line::from(Span::styled(
            gpu.name.clone(),
            Style::default().fg(p.violet).add_modifier(Modifier::BOLD),
        )));
        if let Some(load) = gpu.load {
            let col = p.thermal_color(load);
            let mut spans = vec![Span::styled(
                format!("Load {:5.1}% ", load),
                Style::default().fg(col),
            )];
            spans.extend(make_gauge_spans(load, bar_w, col, p.track));
            lines.push(Line::from(spans));
        } else {
            lines.push(Line::from(Span::styled(
                "Load N/A",
                Style::default().fg(p.muted),
            )));
        }
        if let Some(total) = gpu.mem_total.filter(|&t| t > 0.0) {
            lines.push(Line::from(Span::styled(
                format!(
                    "VRAM {}  {} / {} MB",
                    display_opt_f64(gpu.mem_pct, "%"),
                    display_opt_f64(gpu.mem_used, ""),
                    display_opt_f64(Some(total), "")
                ),
                Style::default().fg(p.cyan),
            )));
        }
        lines.push(Line::from(vec![
            Span::styled(
                format!("Temp {}", display_opt_f64(gpu.temperature, "°C")),
                Style::default().fg(p.amber),
            ),
            Span::styled(
                format!(
                    "  {}  Fan {}",
                    display_opt_f64(gpu.power_w, " W"),
                    display_opt_f64(gpu.fan_pct, "%")
                ),
                Style::default().fg(p.muted),
            ),
        ]));
        if gpu.clock_graphics_mhz.is_some() || gpu.clock_memory_mhz.is_some() {
            lines.push(Line::from(Span::styled(
                format!(
                    "Clocks {} / {} MHz",
                    display_opt_f64(gpu.clock_graphics_mhz, ""),
                    display_opt_f64(gpu.clock_memory_mhz, "")
                ),
                Style::default().fg(p.muted),
            )));
        }
        if gpu.status != "available" {
            lines.push(Line::from(Span::styled(
                gpu.status.clone(),
                Style::default().fg(p.muted),
            )));
        }
    }

    let scroll = app.panel_scroll(PanelFocus::Gpu);
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
}

fn render_conns_panel(frame: &mut Frame, area: Rect, app: &AppState, p: &ThemePalette) {
    let focused = app.focus == PanelFocus::Conns;
    let block = panel_block("◎ LISTENING PORTS".to_string(), focused, p.muted, p);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref snap) = app.snapshot else {
        frame.render_widget(
            Paragraph::new("Waiting for listening ports…").style(Style::default().fg(p.muted)),
            inner,
        );
        return;
    };

    let mut seen = HashSet::new();
    let mut rows: Vec<Row> = Vec::new();
    for conn in &snap.conns {
        if seen.insert((conn.proto.clone(), conn.port)) {
            let bg = if rows.len() % 2 == 1 {
                p.odd_row_bg
            } else {
                p.surface
            };
            rows.push(
                Row::new(vec![
                    Cell::from(Span::styled(
                        conn.proto.clone(),
                        Style::default().fg(if conn.proto == "TCP6" {
                            p.violet
                        } else {
                            p.cyan
                        }),
                    )),
                    Cell::from(Span::styled(
                        conn.port.to_string(),
                        Style::default().fg(p.text).add_modifier(Modifier::BOLD),
                    )),
                    Cell::from(Span::styled("● LISTEN", Style::default().fg(p.mint))),
                ])
                .style(Style::default().bg(bg)),
            );
        }
    }

    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new("No listening ports").style(Style::default().fg(p.muted)),
            inner,
        );
        return;
    }

    let header = Row::new(vec!["PROTO", "PORT", "STATE"]).style(
        Style::default()
            .bg(p.panel)
            .fg(p.muted)
            .add_modifier(Modifier::BOLD),
    );
    let table = Table::new(
        rows,
        [
            Constraint::Length(10),
            Constraint::Length(12),
            Constraint::Min(10),
        ],
    )
    .header(header);
    frame.render_widget(table, inner);
}

fn centered_rect(max_w: u16, max_h: u16, area: Rect) -> Rect {
    let w = max_w.min(area.width.saturating_sub(2)).max(10);
    let h = max_h.min(area.height.saturating_sub(2)).max(6);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}

fn render_help_modal(frame: &mut Frame, area: Rect, scroll: u16, p: &ThemePalette) {
    let rect = centered_rect(76, 25, area);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(p.cyan))
        .title(Span::styled(
            " COOLER BTOP — CONTROLS ",
            Style::default()
                .bg(p.cyan)
                .fg(p.bg)
                .add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(p.panel).fg(p.text));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let pairs = [
        ("p / space", "Pause or resume sampling and graphs"),
        ("r", "Start or stop recording (up to 300 samples in memory)"),
        ("e", "Replay recorded session at the sampling interval"),
        ("[ / ]", "Step backward or forward while paused in replay"),
        ("l", "Return to live monitoring"),
        ("f / /", "Filter processes by name, command, user, or PID"),
        (
            "Enter / Esc",
            "Apply filter / clear filter and focus processes",
        ),
        ("c / m", "Sort by CPU or memory, highest first"),
        ("t", "Toggle flat list and cumulative process tree"),
        (
            "T",
            "Cycle color theme (Obsidian / Catppuccin / Nord / Gruvbox)",
        ),
        ("Enter", "Inspect the selected process (including Disk I/O)"),
        (
            "k",
            "Request SIGTERM (defaults to Cancel; verified via pidfd)",
        ),
        ("Tab / Shift+Tab", "Cycle panel focus"),
        ("Arrows / PgUp/Dn", "Scroll the focused panel or table"),
        ("g / Home", "Focus processes / scroll focused panel to top"),
        ("h / Esc", "Close help or active dialog"),
        ("q", "Quit"),
    ];
    let mut lines: Vec<Line> = pairs
        .iter()
        .map(|(k, d)| {
            Line::from(vec![
                Span::styled(
                    format!("{k:<17}"),
                    Style::default().fg(p.cyan).add_modifier(Modifier::BOLD),
                ),
                Span::styled(*d, Style::default().fg(p.text)),
            ])
        })
        .collect();
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        "Tree order uses branch totals; rows display each PID's own usage.",
        Style::default().fg(p.muted),
    )));
    lines.push(Line::from(Span::styled(
        "Live process inspection and termination are disabled during replay.",
        Style::default().fg(p.muted),
    )));
    lines.push(Line::from(Span::styled(
        "Press Esc or h to close.",
        Style::default().fg(p.mint),
    )));

    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        inner,
    );
}

fn render_details_modal(
    frame: &mut Frame,
    area: Rect,
    pid: i32,
    result: &Result<crate::process_control::ProcessDetails, String>,
    scroll: u16,
    p: &ThemePalette,
) {
    let rect = centered_rect(76, 21, area);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(p.cyan))
        .title(Span::styled(
            format!(" PROCESS — PID {pid} "),
            Style::default()
                .bg(p.cyan)
                .fg(p.bg)
                .add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(p.panel).fg(p.text));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let mut lines: Vec<Line> = match result {
        Ok(details) => details
            .rows
            .iter()
            .map(|(k, v)| {
                Line::from(vec![
                    Span::styled(format!("{k:<12}"), Style::default().fg(p.muted)),
                    Span::styled(v.clone(), Style::default().fg(p.text)),
                ])
            })
            .collect(),
        Err(msg) => vec![Line::from(Span::styled(
            msg.clone(),
            Style::default().fg(p.amber),
        ))],
    };
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        "Press Esc or Enter to close.",
        Style::default().fg(p.mint),
    )));
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        inner,
    );
}

fn render_terminate_modal(
    frame: &mut Frame,
    area: Rect,
    pid: i32,
    name: &str,
    confirm_selected: bool,
    p: &ThemePalette,
) {
    let rect = centered_rect(64, 11, area);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(p.rose))
        .title(Span::styled(
            " TERMINATE PROCESS ",
            Style::default()
                .bg(p.rose)
                .fg(p.bg)
                .add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(p.panel).fg(p.text));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let cancel_style = if !confirm_selected {
        Style::default()
            .bg(p.cyan)
            .fg(p.bg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().bg(p.surface).fg(p.muted)
    };
    let confirm_style = if confirm_selected {
        Style::default()
            .bg(p.rose)
            .fg(p.bg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().bg(p.surface).fg(p.rose)
    };

    let lines = vec![
        Line::from(vec![
            Span::styled(
                format!("PID {pid}  "),
                Style::default().fg(p.amber).add_modifier(Modifier::BOLD),
            ),
            Span::styled(name.to_string(), Style::default().fg(p.text)),
        ]),
        Line::raw(""),
        Line::from(Span::styled(
            "Send SIGTERM to this process? Unsaved work may be lost.",
            Style::default().fg(p.muted),
        )),
        Line::from(Span::styled(
            "Escape cancels; Left/Right or Tab selects, Enter submits.",
            Style::default().fg(p.muted),
        )),
        Line::raw(""),
        Line::from(vec![
            Span::styled("  Cancel  ", cancel_style),
            Span::raw("   "),
            Span::styled("  Send SIGTERM  ", confirm_style),
        ]),
    ];

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}
