//! Turning one finished clipboard copy into the status line the user sees.

use crate::clipboard::TextCopyOutcome;
use crate::state::AppState;

/// Report one finished copy, falling back to the terminal's own escape
/// sequence when every system clipboard refused it.
pub(super) fn finish_copy(
    state: &mut AppState,
    completion: crate::clipboard::CopyCompletion,
    terminal_copy: impl FnOnce(&str) -> Result<crate::clipboard::CopyMethod, String>,
) {
    let lines = completion.text.lines().count().max(1);
    let mut note = String::new();
    let result = match completion.result {
        Ok(TextCopyOutcome::Copied(method)) => Ok(method),
        Ok(TextCopyOutcome::TerminalFallback { failures }) => {
            note = summarise_failures(&failures);
            terminal_copy(&completion.text).map_err(|error| {
                failures
                    .into_iter()
                    .chain([error])
                    .collect::<Vec<_>>()
                    .join("; ")
            })
        }
        Err(error) => Err(error),
    };
    state.set_status(match result {
        Ok(method) => format!("copied {lines} line(s) via {method}{note}"),
        Err(error) => format!("copy failed: {error}"),
    });
}

/// Keep a fallback reason short enough for the status line.
fn summarise_failures(failures: &[String]) -> String {
    let joined = failures.join("; ");

    if joined.is_empty() {
        return String::new();
    }

    let mut summary = joined.chars().take(120).collect::<String>();

    if summary.len() < joined.len() {
        summary.push('…');
    }

    format!(" ({summary})")
}
