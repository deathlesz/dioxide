use super::{Theme, elide};
use ratatui::{
    style::Style,
    text::{Line, Span},
};

pub(super) fn strip(theme: &Theme, labels: &[&str], active: usize, width: usize) -> Line<'static> {
    strip_with_start(theme, labels, active, width).0
}

pub(super) fn strip_with_start(
    theme: &Theme,
    labels: &[&str],
    active: usize,
    width: usize,
) -> (Line<'static>, usize) {
    let Some(label) = labels.get(active) else {
        return (Line::default(), 0);
    };
    let selected = Style::default().fg(theme.accent).bg(theme.element).bold();
    let mut room = width.saturating_sub(Span::raw(*label).width() + 2);
    if width < Span::raw(*label).width() + 2 {
        return (Line::styled(elide(label, width), selected), active);
    }
    let mut start = active;
    let mut end = active + 1;
    loop {
        let before = (start, end);
        if start > 0 && Span::raw(labels[start - 1]).width() + 2 <= room {
            start -= 1;
            room -= Span::raw(labels[start]).width() + 2;
        }
        if end < labels.len() && Span::raw(labels[end]).width() + 2 <= room {
            room -= Span::raw(labels[end]).width() + 2;
            end += 1;
        }
        if before == (start, end) {
            break;
        }
    }
    (
        Line::from(
            (start..end)
                .map(|i| {
                    Span::styled(
                        format!(" {} ", labels[i]),
                        if i == active {
                            selected
                        } else {
                            Style::default().fg(theme.dim).bg(theme.raised)
                        },
                    )
                })
                .collect::<Vec<_>>(),
        ),
        start,
    )
}
