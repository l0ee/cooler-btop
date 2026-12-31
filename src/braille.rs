//! Unicode Braille graph renderer (2x4 dot matrix per cell).

/// Convert normalized percentages (`0.0..=100.0`) into a multi-line Unicode Braille graph.
pub fn make_braille_graph(data_points: &[f64], width: usize, height: usize) -> String {
    if data_points.is_empty() || width == 0 || height == 0 {
        return String::new();
    }

    let num_cols = width * 2;
    let max_dots = (height * 4) as i32;

    // Right-aligned window of `num_cols` dot heights, left-padded with 0.
    let mut dot_heights = vec![0i32; num_cols];
    let slice_len = data_points.len().min(num_cols);
    let pad = num_cols - slice_len;
    let start = data_points.len() - slice_len;
    for (i, &p) in data_points[start..].iter().enumerate() {
        let clamped = if p.is_finite() { p } else { 0.0 };
        let dots = ((clamped / 100.0) * (max_dots as f64)).round() as i32;
        dot_heights[pad + i] = dots.clamp(0, max_dots);
    }

    // Each Braille char is 3 UTF-8 bytes plus newline per row.
    let mut out = String::with_capacity(height * (width * 3 + 1));
    for r in 0..height {
        if r > 0 {
            out.push('\n');
        }
        let y_base = ((height - 1 - r) * 4) as i32;
        for c in 0..width {
            let dh1 = dot_heights[c * 2];
            let dh2 = dot_heights[c * 2 + 1];

            let mut bits: u32 = 0x2800;
            if dh1 > y_base + 3 {
                bits |= 1;
            }
            if dh2 > y_base + 3 {
                bits |= 8;
            }
            if dh1 > y_base + 2 {
                bits |= 2;
            }
            if dh2 > y_base + 2 {
                bits |= 16;
            }
            if dh1 > y_base + 1 {
                bits |= 4;
            }
            if dh2 > y_base + 1 {
                bits |= 32;
            }
            if dh1 > y_base {
                bits |= 64;
            }
            if dh2 > y_base {
                bits |= 128;
            }
            // SAFETY: 0x2800..=0x28FF are all valid Unicode scalar values.
            out.push(char::from_u32(bits).unwrap_or('\u{2800}'));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_or_zero_dimensions_returns_empty() {
        assert_eq!(make_braille_graph(&[], 5, 2), "");
        assert_eq!(make_braille_graph(&[50.0], 0, 2), "");
        assert_eq!(make_braille_graph(&[50.0], 5, 0), "");
    }

    #[test]
    fn full_and_zero_bars() {
        assert_eq!(make_braille_graph(&[0.0, 0.0], 1, 1), "\u{2800}");
        assert_eq!(make_braille_graph(&[100.0, 100.0], 1, 1), "\u{28ff}");
    }

    #[test]
    fn multiline_height_matches() {
        let g = make_braille_graph(&[0.0, 25.0, 50.0, 75.0, 100.0, 100.0], 3, 2);
        let lines: Vec<&str> = g.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].chars().count(), 3);
        assert_eq!(lines[1].chars().count(), 3);
    }
}
