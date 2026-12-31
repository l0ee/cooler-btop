//! Shared formatting helpers and Cooler color palette.

use ratatui::style::Color;
use std::time::{SystemTime, UNIX_EPOCH};

pub const BG: Color = Color::Rgb(0x0b, 0x10, 0x14);
pub const SURFACE: Color = Color::Rgb(0x12, 0x1a, 0x20);
pub const PANEL: Color = Color::Rgb(0x1a, 0x25, 0x2b);
pub const EDGE: Color = Color::Rgb(0x29, 0x36, 0x3d);
pub const TEXT: Color = Color::Rgb(0xe8, 0xef, 0xec);
pub const MUTED: Color = Color::Rgb(0x8a, 0x9b, 0x9f);
pub const MINT: Color = Color::Rgb(0xa3, 0xe6, 0xba);
pub const AMBER: Color = Color::Rgb(0xef, 0xb0, 0x78);
pub const CYAN: Color = Color::Rgb(0x82, 0xc9, 0xd7);
pub const ROSE: Color = Color::Rgb(0xde, 0x93, 0x8a);
pub const CURSOR_BG: Color = Color::Rgb(0x29, 0x3e, 0x35);
pub const ODD_ROW_BG: Color = Color::Rgb(0x15, 0x1f, 0x25);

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
    }
}
