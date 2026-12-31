//! Ratatui rendering for the Cooler btop dashboard and modal dialogs.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Wrap,
};
use ratatui::Frame;
use std::collections::HashSet;

use super::format::{
    display_opt_f64, display_opt_u64, display_opt_usize, format_bytes, format_local_hms, make_bar,
    truncate_ellipsis, AMBER, BG, CURSOR_BG, CYAN, EDGE, MINT, MUTED, ODD_ROW_BG, PANEL, ROSE,
    SURFACE, TEXT,
};
use super::{AppState, ModalState, PanelFocus};
use crate::braille::make_braille_graph;

pub fn render_app(frame: &mut Frame, app: &AppState) {
    let area = frame.area();
    frame.render_widget(
        Block::default().style(Style::default().bg(BG).fg(TEXT)),
        area,
    );

    let has_filter = app.filter_active;
    let has_notice = app.notice.is_some();

    let mut vertical_constraints = vec![
        Constraint::Length(1), // masthead
        Constraint::Length(1), // context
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
    render_masthead(frame, chunks[idx], app);
    idx += 1;
    render_context(frame, chunks[idx], app);
    idx += 1;
    if has_notice {
        render_notice(frame, chunks[idx], app);
        idx += 1;
    }
    let dash_area = chunks[idx];
    idx += 1;
    render_dashboard(frame, dash_area, app);
    if has_filter {
        render_filter_bar(frame, chunks[idx], app);
        idx += 1;
    }
    render_footer(frame, chunks[idx]);

    match &app.modal {
        ModalState::None => {}
        ModalState::Help { scroll } => render_help_modal(frame, area, *scroll),
        ModalState::ProcDetails {
            pid,
            result,
            scroll,
        } => {
            render_details_modal(frame, area, *pid, result, *scroll);
        }
        ModalState::Terminate {
            pid,
            name,
            confirm_selected,
            ..
        } => {
            render_terminate_modal(frame, area, *pid, name, *confirm_selected);
        }
    }
}

fn render_masthead(frame: &mut Frame, area: Rect, app: &AppState) {
    let host = app
        .snapshot
        .as_ref()
        .map(|s| s.sys.hostname.as_str())
        .unwrap_or("SYSTEM MONITOR");
    let mut left_spans = vec![
        Span::styled(
            " COOLER BTOP",
            Style::default().fg(MINT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" / {host}"), Style::default().fg(MUTED)),
    ];

    if app.show_pet && area.width > 20 {
        let pet = if app.pet_tick % 8 < 6 {
            "(=^.^=) "
        } else {
            "(=-.-=) "
        };
        let left_len: usize = left_spans.iter().map(|s| s.content.chars().count()).sum();
        let pet_len = pet.chars().count();
        let pad = (area.width as usize).saturating_sub(left_len + pet_len);
        left_spans.push(Span::raw(" ".repeat(pad)));
        left_spans.push(Span::styled(pet, Style::default().fg(MINT)));
    }

    let line = Line::from(left_spans);
    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(SURFACE).fg(TEXT)),
        area,
    );
}

fn render_context(frame: &mut Frame, area: Rect, app: &AppState) {
    let sort = if app.sort_key == "memory_percent" {
        "MEM"
    } else {
        "CPU"
    };
    let mode = if app.tree_view && !app.proc_filter.is_empty() {
        "FLAT (filtered tree)"
    } else if app.tree_view {
        "TREE branches"
    } else {
        "FLAT"
    };
    let count = app.displayed_procs.len();
    let total = app.snapshot.as_ref().map(|s| s.procs.len()).unwrap_or(0);

    let state_label = if let Some(ridx) = app.replay_index {
        let sampled = app
            .last_sample_time
            .map(format_local_hms)
            .unwrap_or_else(|| "waiting".to_string());
        format!(
            "REPLAY {}{}/{} @ {}",
            if app.paused { "PAUSED " } else { "" },
            ridx + 1,
            app.capture.len(),
            sampled
        )
    } else {
        let base = if app.paused {
            "PAUSED".to_string()
        } else if !app.sample_error.is_empty() {
            "RETRY".to_string()
        } else if app.last_sample_time.is_some() {
            "LIVE".to_string()
        } else {
            "STARTING".to_string()
        };
        if app.recording {
            format!("{base} / REC {}/{}", app.capture.len(), app.capture_limit)
        } else {
            base
        }
    };

    let state_color = if app.paused || !app.sample_error.is_empty() {
        AMBER
    } else {
        MINT
    };
    let filter_display = if app.proc_filter.is_empty() {
        "off"
    } else {
        app.proc_filter.as_str()
    };

    let mut spans = vec![
        Span::styled(
            format!(" {state_label} {}s", app.refresh_interval),
            Style::default()
                .fg(state_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("  |  {sort} high  |  {mode}  |  {count}/{total} PIDs  |  filter: "),
            Style::default().fg(MUTED),
        ),
        Span::styled(
            filter_display,
            Style::default().fg(if app.proc_filter.is_empty() {
                MUTED
            } else {
                MINT
            }),
        ),
    ];

    if area.width >= 110 {
        let sampled = app
            .last_sample_time
            .map(format_local_hms)
            .unwrap_or_else(|| "waiting".to_string());
        spans.push(Span::styled(
            format!("  |  sampled {sampled}"),
            Style::default().fg(MUTED),
        ));
    }

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(BG).fg(MUTED)),
        area,
    );
}

fn render_notice(frame: &mut Frame, area: Rect, app: &AppState) {
    if let Some((ref msg, is_err, _)) = app.notice {
        let color = if is_err { ROSE } else { AMBER };
        frame.render_widget(
            Paragraph::new(format!(" {msg}")).style(
                Style::default()
                    .bg(PANEL)
                    .fg(color)
                    .add_modifier(Modifier::BOLD),
            ),
            area,
        );
    }
}

fn render_filter_bar(frame: &mut Frame, area: Rect, app: &AppState) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(CYAN))
        .title(Span::styled(
            " PROCESS FILTER / Enter apply / Esc clear ",
            Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(PANEL).fg(TEXT));
    let text = if app.proc_filter.is_empty() {
        Line::from(Span::styled(
            "Filter name / command / user / PID_",
            Style::default().fg(MUTED),
        ))
    } else {
        Line::from(vec![
            Span::styled(&app.proc_filter, Style::default().fg(TEXT)),
            Span::styled("_", Style::default().fg(MINT)),
        ])
    };
    frame.render_widget(Paragraph::new(text).block(block), area);
}

fn render_footer(frame: &mut Frame, area: Rect) {
    let items = [
        ("p", "Pause"),
        ("r", "Rec"),
        ("e", "Replay"),
        ("f", "Filter"),
        ("t", "Tree"),
        ("c", "CPU"),
        ("m", "Mem"),
        ("k", "Term"),
        ("Enter", "Inspect"),
        ("Tab", "Panels"),
        ("h", "Help"),
        ("q", "Quit"),
    ];
    let mut spans = vec![Span::raw(" ")];
    for (k, label) in items {
        spans.push(Span::styled(
            k,
            Style::default().fg(MINT).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            format!(" {label}  "),
            Style::default().fg(MUTED),
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(SURFACE).fg(MUTED)),
        area,
    );
}

fn render_dashboard(frame: &mut Frame, area: Rect, app: &AppState) {
    if area.width >= 110 {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(10),
                Constraint::Percentage(34),
                Constraint::Min(10),
            ])
            .split(area);

        let top = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(rows[0]);
        render_cpu_panel(frame, top[0], app);
        render_mem_panel(frame, top[1], app);

        render_proc_panel(frame, rows[1], app);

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

        render_sysinfo_panel(frame, diag_top[0], app);
        render_net_panel(frame, diag_top[1], app);
        render_disk_panel(frame, diag_top[2], app);
        render_gpu_panel(frame, diag_bot[0], app);
        render_conns_panel(frame, diag_bot[1], app);
    } else if area.width >= 70 {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(9),
                Constraint::Percentage(34),
                Constraint::Percentage(33),
                Constraint::Min(6),
            ])
            .split(area);

        let top = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(rows[0]);
        render_cpu_panel(frame, top[0], app);
        render_mem_panel(frame, top[1], app);

        render_proc_panel(frame, rows[1], app);

        let mid = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(rows[2]);
        render_sysinfo_panel(frame, mid[0], app);
        render_net_panel(frame, mid[1], app);

        let bot = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Ratio(1, 3),
                Constraint::Ratio(1, 3),
                Constraint::Ratio(1, 3),
            ])
            .split(rows[3]);
        render_disk_panel(frame, bot[0], app);
        render_gpu_panel(frame, bot[1], app);
        render_conns_panel(frame, bot[2], app);
    } else {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(7),
                Constraint::Length(7),
                Constraint::Percentage(40),
                Constraint::Min(6),
            ])
            .split(area);
        render_cpu_panel(frame, rows[0], app);
        render_mem_panel(frame, rows[1], app);
        render_proc_panel(frame, rows[2], app);
        match app.focus {
            PanelFocus::Net => render_net_panel(frame, rows[3], app),
            PanelFocus::Disk => render_disk_panel(frame, rows[3], app),
            PanelFocus::Gpu => render_gpu_panel(frame, rows[3], app),
            PanelFocus::Conns => render_conns_panel(frame, rows[3], app),
            _ => render_sysinfo_panel(frame, rows[3], app),
        }
    }
}

fn panel_block<'a>(title: String, focused: bool, accent: ratatui::style::Color) -> Block<'a> {
    let border_color = if focused { MINT } else { EDGE };
    let title_color = if focused { MINT } else { accent };
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color))
        .title(Span::styled(
            format!(" {title} "),
            Style::default()
                .fg(title_color)
                .add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(SURFACE).fg(TEXT))
}

fn render_cpu_panel(frame: &mut Frame, area: Rect, app: &AppState) {
    let focused = app.focus == PanelFocus::Cpu;
    let block = panel_block("CPU / COMPUTE".to_string(), focused, AMBER);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref snap) = app.snapshot else {
        frame.render_widget(
            Paragraph::new("Waiting for CPU telemetry").style(Style::default().fg(MUTED)),
            inner,
        );
        return;
    };

    let cpu = &snap.cpu;
    let width = inner.width.max(1) as usize;
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(
            format!("{:5.1}%", cpu.total),
            Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "  {:.2} GHz  /  {} cores",
                cpu.freq / 1000.0,
                cpu.per_core.len()
            ),
            Style::default().fg(MUTED),
        ),
    ]));

    let hist_slice: Vec<f64> = app.cpu_history.iter().copied().collect();
    let graph = make_braille_graph(&hist_slice, width, 2);
    for gline in graph.lines() {
        lines.push(Line::from(Span::styled(
            gline.to_string(),
            Style::default().fg(AMBER),
        )));
    }

    lines.push(Line::from(Span::styled(
        "CORE LOAD",
        Style::default().fg(MUTED),
    )));
    let cols = ((width + 1) / 10).max(1);
    let mut row_spans: Vec<Span> = Vec::new();
    for (i, &load) in cpu.per_core.iter().enumerate() {
        if i > 0 && i % cols == 0 {
            lines.push(Line::from(std::mem::take(&mut row_spans)));
        } else if i % cols != 0 {
            row_spans.push(Span::raw(" "));
        }
        let cid = cpu.core_ids.get(i).copied().unwrap_or(i);
        row_spans.push(Span::styled(
            format!("{cid:02} "),
            Style::default().fg(MUTED),
        ));
        row_spans.push(Span::styled(
            format!("{load:5.1}%"),
            Style::default().fg(if load >= 50.0 { AMBER } else { TEXT }),
        ));
    }
    if !row_spans.is_empty() {
        lines.push(Line::from(row_spans));
    }

    let scroll = app.panel_scroll(PanelFocus::Cpu);
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
}

fn render_mem_panel(frame: &mut Frame, area: Rect, app: &AppState) {
    let focused = app.focus == PanelFocus::Mem;
    let block = panel_block("MEMORY / RAM + SWAP".to_string(), focused, CYAN);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref snap) = app.snapshot else {
        frame.render_widget(
            Paragraph::new("Waiting for memory telemetry").style(Style::default().fg(MUTED)),
            inner,
        );
        return;
    };

    let mem = &snap.mem.mem;
    let swap = &snap.mem.swap;
    let bar_w = (inner.width as usize).saturating_sub(2).max(1);

    let lines = vec![
        Line::from(vec![
            Span::styled(
                format!("RAM  {:4.1}%", mem.percent),
                Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "  {} / {}",
                    format_bytes(mem.used as f64),
                    format_bytes(mem.total as f64)
                ),
                Style::default().fg(TEXT),
            ),
        ]),
        Line::from(Span::styled(
            format!("[{}]", make_bar(mem.percent, bar_w)),
            Style::default().fg(CYAN),
        )),
        Line::from(Span::styled(
            format!("Available {}", format_bytes(mem.available as f64)),
            Style::default().fg(MUTED),
        )),
        Line::from(Span::styled(
            format!(
                "Buffers {}  Cache {}",
                format_bytes(mem.buffers as f64),
                format_bytes(mem.cached as f64)
            ),
            Style::default().fg(MUTED),
        )),
        Line::from(vec![
            Span::styled(
                format!("SWAP {:4.1}%", swap.percent),
                Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "  {} / {}",
                    format_bytes(swap.used as f64),
                    format_bytes(swap.total as f64)
                ),
                Style::default().fg(TEXT),
            ),
        ]),
        Line::from(Span::styled(
            format!("[{}]", make_bar(swap.percent, bar_w)),
            Style::default().fg(CYAN),
        )),
    ];

    let scroll = app.panel_scroll(PanelFocus::Mem);
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
}

fn render_proc_panel(frame: &mut Frame, area: Rect, app: &AppState) {
    let focused = app.focus == PanelFocus::Proc;
    let sort = if app.sort_key == "memory_percent" {
        "MEM"
    } else {
        "CPU"
    };
    let mode = if app.tree_view && !app.proc_filter.is_empty() {
        "FLAT (filtered tree)"
    } else if app.tree_view {
        "TREE branches"
    } else {
        "FLAT"
    };
    let count = app.displayed_procs.len();
    let total = app.snapshot.as_ref().map(|s| s.procs.len()).unwrap_or(0);
    let title = format!("PROCESSES / {count} of {total} / {sort} high / {mode}");

    let block = panel_block(title, focused, MUTED);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if app.displayed_procs.is_empty() {
        let msg = if app.snapshot.is_none() {
            "Waiting for the first sample"
        } else if !app.proc_filter.is_empty() {
            "No processes match. Esc clears the filter."
        } else {
            "No processes in this sample."
        };
        frame.render_widget(Paragraph::new(msg).style(Style::default().fg(MUTED)), inner);
        return;
    }

    let cmd_width = (inner.width as usize).saturating_sub(36).max(8);
    let header = Row::new(vec!["PID", "USER", "CPU%", "MEM%", "COMMAND"])
        .style(
            Style::default()
                .bg(PANEL)
                .fg(MUTED)
                .add_modifier(Modifier::BOLD),
        )
        .height(1);

    let rows: Vec<Row> = app
        .displayed_procs
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let tree_prefix = p.tree_prefix.as_deref().unwrap_or("");
            let bare_name = p.name.strip_prefix(tree_prefix).unwrap_or(&p.name);
            let display = if !p.cmdline.is_empty() && p.cmdline != bare_name {
                format!("{} | {}", p.name, p.cmdline)
            } else {
                p.name.clone()
            };
            let single_line: String = display.split_whitespace().collect::<Vec<_>>().join(" ");
            let cmd = truncate_ellipsis(&single_line, cmd_width);
            let user = truncate_ellipsis(&p.username, 10);
            let bg = if i % 2 == 1 { ODD_ROW_BG } else { SURFACE };

            Row::new(vec![
                Cell::from(p.pid.to_string()),
                Cell::from(user),
                Cell::from(Span::styled(
                    format!("{:6.1}", p.cpu_percent),
                    Style::default().fg(AMBER),
                )),
                Cell::from(Span::styled(
                    format!("{:5.1}", p.memory_percent),
                    Style::default().fg(CYAN),
                )),
                Cell::from(cmd),
            ])
            .style(Style::default().bg(bg).fg(TEXT))
        })
        .collect();

    let widths = [
        Constraint::Length(7),
        Constraint::Length(10),
        Constraint::Length(7),
        Constraint::Length(6),
        Constraint::Min(10),
    ];

    let table = Table::new(rows, widths).header(header).row_highlight_style(
        Style::default()
            .bg(CURSOR_BG)
            .fg(MINT)
            .add_modifier(Modifier::BOLD),
    );

    let mut state = TableState::default().with_selected(Some(app.proc_selected_row));
    frame.render_stateful_widget(table, inner, &mut state);
}

fn render_sysinfo_panel(frame: &mut Frame, area: Rect, app: &AppState) {
    let focused = app.focus == PanelFocus::Sys;
    let block = panel_block("SYSTEM / HOST".to_string(), focused, MUTED);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref snap) = app.snapshot else {
        frame.render_widget(
            Paragraph::new("Waiting for system telemetry").style(Style::default().fg(MUTED)),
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
        "{} / {} physical/logical",
        display_opt_usize(specs.physical_cores),
        display_opt_usize(specs.logical_cores)
    );
    let cpu_temp = if sys.cpu_temp > 0.0 {
        display_opt_f64(Some(sys.cpu_temp), " C")
    } else {
        "N/A".to_string()
    };

    let items: Vec<(&str, String, bool)> = vec![
        ("Host", sys.hostname.clone(), false),
        (
            "OS",
            specs.os.clone().unwrap_or_else(|| "N/A".to_string()),
            false,
        ),
        ("Kernel", sys.kernel.clone(), false),
        ("Hardware", hardware, false),
        (
            "Chassis",
            format!(
                "{} / {}",
                specs.chassis.as_deref().unwrap_or("N/A"),
                specs.architecture.as_deref().unwrap_or("N/A")
            ),
            false,
        ),
        (
            "CPU",
            specs.cpu_model.clone().unwrap_or_else(|| "N/A".to_string()),
            false,
        ),
        ("Cores", cores, false),
        (
            "BIOS",
            format!(
                "{} / {}",
                specs.bios_version.as_deref().unwrap_or("N/A"),
                specs.bios_date.as_deref().unwrap_or("N/A")
            ),
            false,
        ),
        ("Uptime", sys.uptime.clone(), false),
        (
            "Load",
            if sys.load_avg.is_empty() {
                "N/A".to_string()
            } else {
                sys.load_avg.clone()
            },
            false,
        ),
        ("Tasks", format!("{} running", sys.procs_running), false),
        ("CPU temp", cpu_temp, true),
        ("Battery", sys.battery.clone(), false),
        ("FDs", format!("{} / {}", sys.open_fds, sys.max_fds), false),
    ];

    let mut lines: Vec<Line> = items
        .into_iter()
        .map(|(k, v, amber)| {
            Line::from(vec![
                Span::styled(format!("{k:<9}"), Style::default().fg(MUTED)),
                Span::styled(v, Style::default().fg(if amber { AMBER } else { TEXT })),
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
            Span::styled(format!("{:<9} ", sensor.label), Style::default().fg(MUTED)),
            Span::styled(val, Style::default().fg(AMBER)),
        ]));
    }

    if let Some(bat) = sys.battery_info.first() {
        lines.push(Line::from(vec![
            Span::styled("Battery W ", Style::default().fg(MUTED)),
            Span::styled(
                display_opt_f64(bat.power_w, " W"),
                Style::default().fg(TEXT),
            ),
            Span::styled("  Energy ", Style::default().fg(MUTED)),
            Span::styled(
                format!(
                    "{} / {} Wh",
                    display_opt_f64(bat.energy_now_wh, ""),
                    display_opt_f64(bat.energy_full_wh, "")
                ),
                Style::default().fg(TEXT),
            ),
        ]));
    }

    let scroll = app.panel_scroll(PanelFocus::Sys);
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
}

fn render_net_panel(frame: &mut Frame, area: Rect, app: &AppState) {
    let focused = app.focus == PanelFocus::Net;
    let block = panel_block("NETWORK / TRAFFIC".to_string(), focused, CYAN);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref snap) = app.snapshot else {
        frame.render_widget(
            Paragraph::new("Waiting for network telemetry").style(Style::default().fg(MUTED)),
            inner,
        );
        return;
    };

    let net = &snap.net;
    let width = inner.width.max(1) as usize;
    let max_speed = app.net_max_speed.max(1024.0);
    let mut lines: Vec<Line> = Vec::new();

    for (label, cur, total, hist, color) in [
        (
            "DOWN",
            net.down,
            net.total_down,
            &app.net_down_history,
            CYAN,
        ),
        ("UP  ", net.up, net.total_up, &app.net_up_history, MINT),
    ] {
        lines.push(Line::from(vec![
            Span::styled(
                format!("{label} {}/s", format_bytes(cur)),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  /  {} total", format_bytes(total as f64)),
                Style::default().fg(MUTED),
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
        format!("Shared scale {}/s", format_bytes(max_speed)),
        Style::default().fg(MUTED),
    )));

    for iface in &net.interfaces {
        let state = match iface.is_up {
            Some(true) => "UP",
            Some(false) => "DOWN",
            None => "N/A",
        };
        let color = if state == "UP" { MINT } else { MUTED };
        lines.push(Line::from(vec![
            Span::styled(
                format!("{} {state}", iface.name),
                Style::default().fg(color),
            ),
            Span::styled(
                format!(
                    "  {}  MTU {}",
                    display_opt_u64(iface.speed_mbps, " Mbps"),
                    display_opt_u64(iface.mtu, "")
                ),
                Style::default().fg(MUTED),
            ),
        ]));
    }

    let scroll = app.panel_scroll(PanelFocus::Net);
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
}

fn render_disk_panel(frame: &mut Frame, area: Rect, app: &AppState) {
    let focused = app.focus == PanelFocus::Disk;
    let block = panel_block("STORAGE / DISKS".to_string(), focused, MUTED);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref snap) = app.snapshot else {
        frame.render_widget(
            Paragraph::new("Waiting for storage telemetry").style(Style::default().fg(MUTED)),
            inner,
        );
        return;
    };

    let disk = &snap.disk;
    let mut lines: Vec<Line> = vec![Line::from(vec![
        Span::styled(
            format!("READ {}/s", format_bytes(disk.io.read_bytes)),
            Style::default().fg(CYAN),
        ),
        Span::styled(
            format!("  WRITE {}/s", format_bytes(disk.io.write_bytes)),
            Style::default().fg(MINT),
        ),
    ])];

    for dev in &disk.devices {
        lines.push(Line::from(vec![
            Span::styled(format!("{}  ", dev.name), Style::default().fg(MUTED)),
            Span::styled(
                dev.model.as_deref().unwrap_or(&dev.device_type).to_string(),
                Style::default().fg(TEXT),
            ),
            Span::styled(
                format!(
                    "  {}",
                    dev.capacity
                        .map(|c| format_bytes(c as f64))
                        .unwrap_or_else(|| "N/A".to_string())
                ),
                Style::default().fg(MUTED),
            ),
        ]));
    }
    for z in &disk.zram {
        lines.push(Line::from(vec![
            Span::styled(format!("{}  ", z.name), Style::default().fg(MINT)),
            Span::styled(
                format!(
                    "{} RAM / {} data",
                    format_bytes(z.memory_bytes as f64),
                    format_bytes(z.original_bytes as f64)
                ),
                Style::default().fg(MUTED),
            ),
        ]));
    }

    if disk.partitions.is_empty() {
        lines.push(Line::from(Span::styled(
            "No mounted partitions",
            Style::default().fg(MUTED),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            format!(
                "{:<12} {:<6} {:>7} {:>7} {:>5}",
                "MOUNT", "FS", "USED", "FREE", "USE%"
            ),
            Style::default().fg(MUTED).add_modifier(Modifier::BOLD),
        )));
        for p in &disk.partitions {
            let m = truncate_ellipsis(&p.mount, 12);
            let fs = truncate_ellipsis(p.filesystem.as_deref().unwrap_or("N/A"), 6);
            let used = format_bytes(p.used as f64).replace(".0", "");
            let free = format_bytes(p.free as f64).replace(".0", "");
            lines.push(Line::from(Span::styled(
                format!("{m:<12} {fs:<6} {used:>7} {free:>7} {:>4.0}%", p.percent),
                Style::default().fg(TEXT),
            )));
        }
    }

    let scroll = app.panel_scroll(PanelFocus::Disk);
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
}

fn render_gpu_panel(frame: &mut Frame, area: Rect, app: &AppState) {
    let focused = app.focus == PanelFocus::Gpu;
    let block = panel_block("GPU / ACCELERATOR".to_string(), focused, MUTED);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref snap) = app.snapshot else {
        frame.render_widget(
            Paragraph::new("Waiting for GPU telemetry").style(Style::default().fg(MUTED)),
            inner,
        );
        return;
    };

    if snap.gpu.is_empty() || snap.gpu.iter().all(|g| g.name == "No GPU") {
        frame.render_widget(
            Paragraph::new("No GPU telemetry available\nCPU and memory monitoring remain active.")
                .style(Style::default().fg(MUTED)),
            inner,
        );
        return;
    }

    let bar_w = (inner.width as usize).saturating_sub(13).max(1);
    let mut lines: Vec<Line> = Vec::new();
    for (idx, gpu) in snap.gpu.iter().enumerate() {
        if idx > 0 {
            lines.push(Line::raw(""));
        }
        lines.push(Line::from(Span::styled(
            gpu.name.clone(),
            Style::default().fg(MINT).add_modifier(Modifier::BOLD),
        )));
        if let Some(load) = gpu.load {
            lines.push(Line::from(vec![
                Span::styled(format!("Load {load:5.1}% "), Style::default().fg(MINT)),
                Span::styled(make_bar(load, bar_w), Style::default().fg(MINT)),
            ]));
        } else {
            lines.push(Line::from(Span::styled(
                "Load N/A",
                Style::default().fg(MUTED),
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
                Style::default().fg(CYAN),
            )));
        } else {
            lines.push(Line::from(Span::styled(
                "VRAM N/A",
                Style::default().fg(MUTED),
            )));
        }
        lines.push(Line::from(vec![
            Span::styled(
                format!("Temp {}", display_opt_f64(gpu.temperature, " C")),
                Style::default().fg(AMBER),
            ),
            Span::styled(
                format!(
                    "  Power {}  Fan {}",
                    display_opt_f64(gpu.power_w, " W"),
                    display_opt_f64(gpu.fan_pct, "%")
                ),
                Style::default().fg(MUTED),
            ),
        ]));
        lines.push(Line::from(Span::styled(
            format!(
                "Clocks {} / {} MHz",
                display_opt_f64(gpu.clock_graphics_mhz, ""),
                display_opt_f64(gpu.clock_memory_mhz, "")
            ),
            Style::default().fg(MUTED),
        )));
        if gpu.status != "available" {
            lines.push(Line::from(Span::styled(
                gpu.status.clone(),
                Style::default().fg(MUTED),
            )));
        }
    }

    let scroll = app.panel_scroll(PanelFocus::Gpu);
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), inner);
}

fn render_conns_panel(frame: &mut Frame, area: Rect, app: &AppState) {
    let focused = app.focus == PanelFocus::Conns;
    let block = panel_block("NETWORK / LISTENING PORTS".to_string(), focused, MUTED);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(ref snap) = app.snapshot else {
        frame.render_widget(
            Paragraph::new("Waiting for listening ports").style(Style::default().fg(MUTED)),
            inner,
        );
        return;
    };

    let mut seen = HashSet::new();
    let mut rows: Vec<Row> = Vec::new();
    for conn in &snap.conns {
        if seen.insert((conn.proto.clone(), conn.port)) {
            let bg = if rows.len() % 2 == 1 {
                ODD_ROW_BG
            } else {
                SURFACE
            };
            rows.push(
                Row::new(vec![
                    Cell::from(conn.proto.clone()),
                    Cell::from(conn.port.to_string()),
                    Cell::from("LISTEN"),
                ])
                .style(Style::default().bg(bg).fg(TEXT)),
            );
        }
    }

    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new("No listening ports").style(Style::default().fg(MUTED)),
            inner,
        );
        return;
    }

    let header = Row::new(vec!["PROTO", "LOCAL PORT", "STATE"]).style(
        Style::default()
            .bg(PANEL)
            .fg(MUTED)
            .add_modifier(Modifier::BOLD),
    );
    let table = Table::new(
        rows,
        [
            Constraint::Length(10),
            Constraint::Length(14),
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

fn render_help_modal(frame: &mut Frame, area: Rect, scroll: u16) {
    let rect = centered_rect(76, 24, area);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(MINT))
        .title(Span::styled(
            " COOLER BTOP / FIELD GUIDE ",
            Style::default().fg(MINT).add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(SURFACE).fg(TEXT));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let pairs = [
        ("p / space", "Pause or resume sampling and graphs"),
        ("r", "Start/stop recording (up to 300 samples in memory)"),
        ("e", "Replay recording at the sampling interval"),
        ("[ / ]", "Step backward/forward and pause replay"),
        ("l", "Return to live monitoring"),
        ("f / /", "Filter by name, command, user or PID"),
        (
            "Enter / Esc",
            "Apply filter / clear filter and return to processes",
        ),
        ("c / m", "Sort CPU / memory, highest first"),
        ("t", "Toggle flat list / process tree"),
        ("Enter", "Inspect the selected process"),
        ("k", "Request SIGTERM; confirmation defaults to Cancel"),
        ("Tab / Shift+Tab", "Next / previous panel"),
        ("Arrows / PgUp/Dn", "Scroll the focused panel or table"),
        ("g / Home", "Focus processes / scroll focused panel to top"),
        ("h / Esc", "Close help or a dialog"),
        ("q", "Quit"),
    ];
    let mut lines: Vec<Line> = pairs
        .iter()
        .map(|(k, d)| {
            Line::from(vec![
                Span::styled(format!("{k:<17}"), Style::default().fg(MINT)),
                Span::styled(*d, Style::default().fg(TEXT)),
            ])
        })
        .collect();
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        "Tree order uses branch totals; cells show each PID's own usage.",
        Style::default().fg(MUTED),
    )));
    lines.push(Line::from(Span::styled(
        "Replay shows recorded timestamps; live inspection and termination are disabled.",
        Style::default().fg(MUTED),
    )));
    lines.push(Line::from(Span::styled(
        "Press Esc or h to close.",
        Style::default().fg(MINT),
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
) {
    let rect = centered_rect(76, 20, area);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(MINT))
        .title(Span::styled(
            format!(" PROCESS / PID {pid} "),
            Style::default().fg(MINT).add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(SURFACE).fg(TEXT));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let mut lines: Vec<Line> = match result {
        Ok(details) => details
            .rows
            .iter()
            .map(|(k, v)| {
                Line::from(vec![
                    Span::styled(format!("{k:<12}"), Style::default().fg(MUTED)),
                    Span::styled(v.clone(), Style::default().fg(TEXT)),
                ])
            })
            .collect(),
        Err(msg) => vec![Line::from(Span::styled(
            msg.clone(),
            Style::default().fg(AMBER),
        ))],
    };
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        "Press Esc or Enter to close.",
        Style::default().fg(MINT),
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
) {
    let rect = centered_rect(64, 11, area);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(AMBER))
        .title(Span::styled(
            " TERMINATE PROCESS? ",
            Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(SURFACE).fg(TEXT));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let cancel_style = if !confirm_selected {
        Style::default()
            .bg(CURSOR_BG)
            .fg(MINT)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().bg(PANEL).fg(MUTED)
    };
    let confirm_style = if confirm_selected {
        Style::default()
            .bg(AMBER)
            .fg(BG)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().bg(PANEL).fg(AMBER)
    };

    let lines = vec![
        Line::from(vec![
            Span::styled(
                format!("PID {pid}  "),
                Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
            ),
            Span::styled(name.to_string(), Style::default().fg(TEXT)),
        ]),
        Line::raw(""),
        Line::from(Span::styled(
            "Send SIGTERM to this process? Unsaved work may be lost.",
            Style::default().fg(MUTED),
        )),
        Line::from(Span::styled(
            "Escape cancels; use Left/Right/Tab to choose, Enter to submit.",
            Style::default().fg(MUTED),
        )),
        Line::raw(""),
        Line::from(vec![
            Span::styled("  [ Cancel ]  ", cancel_style),
            Span::raw("   "),
            Span::styled("  [ Send SIGTERM ]  ", confirm_style),
        ]),
    ];

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}
