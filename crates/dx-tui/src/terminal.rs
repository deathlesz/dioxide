use std::io;
use std::thread::ThreadId;

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
};
use ratatui::crossterm::execute;

/// Owns the alternate-screen terminal and restores it on every exit path.
///
/// `ratatui::try_init` installs a panic hook that restores the terminal, and
/// `Drop` covers normal returns and errors. When mouse capture is requested,
/// a wrapper hook disables it before the ratatui restore hook runs.
///
/// Only the thread that entered the terminal may restore it. Tokio catches
/// panics in spawned tasks and keeps the process running, so a child agent or
/// forwarder panicking on a worker thread would otherwise leave the dashboard
/// drawing into a restored, cooked-mode screen while the default hook prints
/// over it. Those panics are logged instead, and the terminal is untouched.
pub struct TerminalGuard {
    terminal: DefaultTerminal,
    mouse: bool,
    restored: bool,
}

impl TerminalGuard {
    pub fn enter(mouse: bool) -> io::Result<Self> {
        match ratatui::try_init() {
            Ok(terminal) => {
                let _ = execute!(io::stdout(), EnableBracketedPaste);
                if mouse {
                    let _ = execute!(io::stdout(), EnableMouseCapture);
                }
                let previous = std::panic::take_hook();
                let ui_thread = std::thread::current().id();

                std::panic::set_hook(Box::new(move |info| {
                    if !is_ui_thread(std::thread::current().id(), ui_thread) {
                        // The logging subscriber writes to the log file, so a
                        // background panic reaches the developer without ever
                        // touching the screen; with no subscriber it is
                        // swallowed, which is still better than corrupting the
                        // interface the user is looking at.
                        tracing::error!(
                            target: "dx::tui",
                            "panic outside the interface thread: {info}"
                        );

                        return;
                    }

                    let _ = execute!(io::stdout(), DisableBracketedPaste);
                    if mouse {
                        let _ = execute!(io::stdout(), DisableMouseCapture);
                    }
                    previous(info);
                }));

                Ok(Self {
                    terminal,
                    mouse,
                    restored: false,
                })
            }
            Err(error) => {
                // Raw mode may already be enabled when a later step fails.
                ratatui::restore();

                Err(error)
            }
        }
    }

    pub fn terminal(&mut self) -> &mut DefaultTerminal {
        &mut self.terminal
    }

    pub fn restore(&mut self) {
        if self.restored {
            return;
        }

        if self.mouse {
            let _ = execute!(io::stdout(), DisableMouseCapture);
        }

        let _ = execute!(io::stdout(), DisableBracketedPaste);
        ratatui::restore();
        self.restored = true;
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Whether the panicking thread is the one that entered the terminal.
fn is_ui_thread(current: ThreadId, ui: ThreadId) -> bool {
    current == ui
}

#[cfg(test)]
mod tests {
    use super::is_ui_thread;

    #[test]
    fn only_the_thread_that_entered_the_terminal_restores_it() {
        let ui = std::thread::current().id();
        let worker = std::thread::spawn(|| std::thread::current().id())
            .join()
            .expect("worker thread");

        assert!(is_ui_thread(ui, ui));
        assert!(!is_ui_thread(worker, ui));
        assert!(!is_ui_thread(ui, worker));
    }
}
