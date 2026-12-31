//! Shared formatting helpers, Obsidian Telemetry palette, and thermal gauge builders.

use ratatui::style::{Color, Style};
use ratatui::text::Span;
use std::time::{SystemTime, UNIX_EPOCH};

// Obsidian Telemetry Instrument palette
pub const BG: Color = Color::Rgb(0x09, 0x0d, 0x14);
pub const SURFACE: Color = Color::Rgb(0x0f, 0x16, 0x21);
pub const PANEL: Color = Color::Rgb(0x16, 0x20, 0x30);
pub const EDGE: Color = Color::Rgb(0x23, 0x32, 0x47);
pub const TRACK: Color = Color::Rgb(0x26, 0x34, 0x4a);
pub const TEXT: Color = Color::Rgb(0xe6, 0xed, 0xf7);
pub const MUTED: Color = Color::Rgb(0x7d, 0x90, 0xaa);
pub const MINT: Color = Color::Rgb(0x34, 0xd3, 0x99);
pub const CYAN: Color = Color::Rgb(0x38, 0xbd, 0xf8);
pub const AMBER: Color = Color::Rgb(0xfb, 0xbf, 0x24);
pub const ROSE: Color = Color::Rgb(0xfb, 0x71, 0x85);
pub const VIOLET: Color = Color::Rgb(0xa7, 0x8b, 0xfa);
pub const CURSOR_BG: Color = Color::Rgb(0x19, 0x32, 0x49);
pub const ODD_ROW_BG: Color = Color::Rgb(0x12, 0x1b, 0x28);

/// Map a 0..=100 utilization percentage to the thermal signal ramp.
pub fn thermal_color(percent: f64) -> Color {
    let p = if percent.is_finite() { percent } else { 0.0 };
    if p >= 80.0 {
        ROSE
    } else if p >= 50.0 {
        AMBER
    } else if p >= 20.0 {
        CYAN
    } else {
        MINT
    }
}

/// Map a 0..=100 percentage to a single-cell vertical sparkbar glyph.
pub fn spark_char(percent: f64) -> char {
    const SPARKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let p = if percent.is_finite() {
        percent.clamp(0.0, 100.0)
    } else {
        0.0
    };
    let idx = ((p / 100.0) * 7.0).round() as usize;
    SPARKS[idx.min(7)]
}

pub fn format_bytes(value: f64) -> String {
    if !value.is_finite() {
        return "N/A".to_string();
    }
    let mut v = value;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if v.abs() < 1024.0 {
            return format!("{v:.1}{unit}");
        }
        v /= 1024.0;
    }
    format!("{v:.1}PB")
}

pub fn make_bar(percent: f64, width: usize) -> String {
    const BLOCKS: [char; 9] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];
    if width == 0 {
        return String::new();
    }
    let pct = if percent.is_finite() {
        percent.clamp(0.0, 100.0)
    } else {
        0.0
    };
    let filled = (pct / 100.0) * (width as f64);
    let full = (filled as usize).min(width);
    let mut out = String::with_capacity(width * 3);
    for _ in 0..full {
        out.push('█');
    }
    if full < width {
        let partial = (((filled - full as f64) * 8.0) as usize).min(7);
        out.push(BLOCKS[partial]);
        for _ in 0..(width - full - 1) {
            out.push(' ');
        }
    }
    out
}

/// Build a sleek gauge with thermal-colored fill and dimmed `░` remaining track.
pub fn make_gauge_spans(percent: f64, width: usize, active_color: Color) -> Vec<Span<'static>> {
    const BLOCKS: [char; 9] = ['░', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];
    if width == 0 {
        return Vec::new();
    }
    let pct = if percent.is_finite() {
        percent.clamp(0.0, 100.0)
    } else {
        0.0
    };
    let filled = (pct / 100.0) * (width as f64);
    let full = (filled as usize).min(width);
    let mut spans = Vec::with_capacity(3);
    if full > 0 {
        spans.push(Span::styled(
            "█".repeat(full),
            Style::default().fg(active_color),
        ));
    }
    if full < width {
        let partial = (((filled - full as f64) * 8.0) as usize).min(7);
        if partial > 0 {
            spans.push(Span::styled(
                BLOCKS[partial].to_string(),
                Style::default().fg(active_color),
            ));
            let rem = width - full - 1;
            if rem > 0 {
                spans.push(Span::styled("░".repeat(rem), Style::default().fg(TRACK)));
            }
        } else {
            let rem = width - full;
            spans.push(Span::styled("░".repeat(rem), Style::default().fg(TRACK)));
        }
    }
    spans
}

/// Build a stacked RAM composition bar: Active Used (cyan) + Buffers/Cache (violet) + Free track.
pub fn make_stacked_mem_spans(
    used_bytes: u64,
    buffers_cache_bytes: u64,
    total_bytes: u64,
    width: usize,
) -> Vec<Span<'static>> {
    if width == 0 || total_bytes == 0 {
        return vec![Span::styled("░".repeat(width), Style::default().fg(TRACK))];
    }
    let used_cells = (((used_bytes as f64 / total_bytes as f64).clamp(0.0, 1.0)) * width as f64)
        .round() as usize;
    let used_cells = used_cells.min(width);
    let max_cache = width.saturating_sub(used_cells);
    let cache_cells = (((buffers_cache_bytes as f64 / total_bytes as f64).clamp(0.0, 1.0))
        * width as f64)
        .round() as usize;
    let cache_cells = cache_cells.min(max_cache);
    let free_cells = width.saturating_sub(used_cells + cache_cells);

    let mut spans = Vec::with_capacity(3);
    if used_cells > 0 {
        spans.push(Span::styled(
            "█".repeat(used_cells),
            Style::default().fg(CYAN),
        ));
    }
    if cache_cells > 0 {
        spans.push(Span::styled(
            "▓".repeat(cache_cells),
            Style::default().fg(VIOLET),
        ));
    }
    if free_cells > 0 {
        spans.push(Span::styled(
            "░".repeat(free_cells),
            Style::default().fg(TRACK),
        ));
    }
    spans
}

pub fn display_opt_f64(value: Option<f64>, suffix: &str) -> String {
    match value {
        Some(v) if v.is_finite() => {
            if (v - v.round()).abs() < 1e-9 {
                format!("{}{suffix}", v.round() as i64)
            } else {
                format!("{v:.1}{suffix}")
            }
        }
        _ => "N/A".to_string(),
    }
}

pub fn display_opt_usize(value: Option<usize>) -> String {
    match value {
        Some(v) => v.to_string(),
        None => "N/A".to_string(),
    }
}

pub fn display_opt_u64(value: Option<u64>, suffix: &str) -> String {
    match value {
        Some(v) => format!("{v}{suffix}"),
        None => "N/A".to_string(),
    }
}

pub fn format_local_hms(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let res = unsafe { libc::localtime_r(&secs, &mut tm) };
    if res.is_null() {
        return "--:--:--".to_string();
    }
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

pub fn truncate_ellipsis(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_and_bars() {
        assert_eq!(format_bytes(512.0), "512.0B");
        assert_eq!(format_bytes(1024.0), "1.0KB");
        assert_eq!(format_bytes(f64::NAN), "N/A");
        assert_eq!(make_bar(0.0, 4), "    ");
        assert_eq!(make_bar(100.0, 4), "████");
        assert_eq!(make_bar(50.0, 4).chars().count(), 4);
        assert_eq!(spark_char(0.0), '▁');
        assert_eq!(spark_char(100.0), '█');
        assert_eq!(thermal_color(10.0), MINT);
        assert_eq!(thermal_color(90.0), ROSE);
    }
}
