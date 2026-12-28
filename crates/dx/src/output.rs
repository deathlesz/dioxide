//! CLI-only text presentation.

use unicode_width::UnicodeWidthStr;

/// Render already sanitized cells, padding by terminal columns rather than bytes.
pub fn aligned_rows<const N: usize>(rows: &[[String; N]], separators: [&str; N]) -> String {
    let width = |s: &str| s.width();
    let mut widths = [0; N];
    for row in rows {
        for (max, cell) in widths.iter_mut().zip(row).take(N - 1) {
            *max = (*max).max(width(cell));
        }
    }
    let mut out = String::new();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            out.push_str(cell);
            if i + 1 < N {
                out.extend(std::iter::repeat_n(' ', widths[i] - width(cell)));
                out.push_str(separators[i]);
            }
        }
        out.push('\n');
    }
    out
}

/// Compact age of a unix-seconds stamp for CLI listings.
pub fn format_age(at: u64, now: u64) -> String {
    let elapsed = now.saturating_sub(at);

    match elapsed {
        0..=59 => "just now".to_owned(),
        60..=3_599 => format!("{}m", elapsed / 60),
        3_600..=86_399 => format!("{}h", elapsed / 3_600),
        86_400..=604_799 => format!("{}d", elapsed / 86_400),
        _ => format!("{}w", elapsed / 604_800),
    }
}

#[cfg(test)]
mod tests {
    use super::{aligned_rows, format_age};

    #[test]
    fn aligns_wide_and_combining_text_by_terminal_cells() {
        let rows = [
            ["界".to_owned(), "x".to_owned()],
            ["e\u{301}".to_owned(), "y".to_owned()],
        ];
        assert_eq!(aligned_rows(&rows, ["  ", ""]), "界  x\ne\u{301}   y\n");
    }

    #[test]
    fn formats_relative_age_by_display_unit() {
        let now = 2_000_000;
        assert_eq!(format_age(now, now), "just now");
        assert_eq!(format_age(now - 120, now), "2m");
        assert_eq!(format_age(now - 7_200, now), "2h");
        assert_eq!(format_age(now - 172_800, now), "2d");
        assert_eq!(format_age(now - 1_209_600, now), "2w");
    }
}
