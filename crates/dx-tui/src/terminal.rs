use std::io;
use std::thread::ThreadId;

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
};
use ratatui::crossterm::execute;

type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static>;

/// The panic hook installed for one terminal guard, and the hook it replaced.
#[derive(Clone)]
struct PanicHookRestore {
    previous: std::sync::Arc<std::sync::Mutex<Option<PanicHook>>>,
}

impl PanicHookRestore {
    fn install(mouse: bool, ui_thread: ThreadId) -> Self {
        let previous = std::panic::take_hook();
        let previous = std::sync::Arc::new(std::sync::Mutex::new(Some(previous)));
        let for_hook = std::sync::Arc::clone(&previous);

        std::panic::set_hook(Box::new(move |info| {
            if !is_ui_thread(std::thread::current().id(), ui_thread) {
                // The logging subscriber writes to the log file, so a
                // background panic reaches the developer without ever
                // touching the screen; with no subscriber it is swallowed,
                // which is still better than corrupting the interface the user
                // is looking at.
                tracing::error!(
                    target: "dx::tui",
                    "panic outside the interface thread"
                );

                return;
            }

            let _ = execute!(io::stdout(), DisableBracketedPaste);
            if mouse {
                let _ = execute!(io::stdout(), DisableMouseCapture);
            }

            if let Some(previous) = for_hook
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .as_ref()
            {
                previous(info);
            }
        }));

        Self { previous }
    }

    fn restore(&self) {
        // Replacing the hook while unwinding aborts the process, so leave it
        // for an unwind and restore it only on normal exits.
        if std::thread::panicking() {
            return;
        }

        let previous = self
            .previous
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();

        if let Some(previous) = previous {
            std::panic::set_hook(previous);
        }
    }
}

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
    hook: PanicHookRestore,
}

impl TerminalGuard {
    pub fn enter(mouse: bool) -> io::Result<Self> {
        match ratatui::try_init() {
            Ok(terminal) => {
                let _ = execute!(io::stdout(), EnableBracketedPaste);
                if mouse {
                    let _ = execute!(io::stdout(), EnableMouseCapture);
                }
                let hook = PanicHookRestore::install(mouse, std::thread::current().id());

                Ok(Self {
                    terminal,
                    mouse,
                    restored: false,
                    hook,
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
        self.hook.restore();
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

/// Render already sanitized cells, padding by terminal columns rather than bytes.
pub fn aligned_rows<const N: usize>(rows: &[[String; N]], separators: [&str; N]) -> String {
    let width = |s: &str| ratatui::text::Span::raw(s).width();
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

#[cfg(test)]
mod tests {
    #[test]
    fn aligns_wide_and_combining_text_by_terminal_cells() {
        let rows = [
            ["界".to_owned(), "x".to_owned()],
            ["e\u{301}".to_owned(), "y".to_owned()],
        ];
        assert_eq!(
            super::aligned_rows(&rows, ["  ", ""]),
            "界  x\ne\u{301}   y\n"
        );
    }

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{PanicHookRestore, is_ui_thread};

    #[test]
    fn hook_cleanup_during_unwind_preserves_the_original_panic() {
        if std::env::var_os("DX_TEST_HOOK_UNWIND").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "terminal::tests::hook_cleanup_during_unwind_preserves_the_original_panic",
                ])
                .env("DX_TEST_HOOK_UNWIND", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "the unwind path did not exit cleanly: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "the unwind test did not run: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }

        struct Cleanup(PanicHookRestore);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                self.0.restore();
            }
        }

        let panic = std::panic::catch_unwind(|| {
            let _guard = Cleanup(PanicHookRestore::install(
                false,
                std::thread::current().id(),
            ));
            panic!("original");
        })
        .unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"original"));
    }

    #[test]
    fn restoring_the_guard_restores_the_previous_panic_hook() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let saved = std::panic::take_hook();

        std::panic::set_hook(Box::new(move |_info| {
            counter.fetch_add(1, Ordering::SeqCst);
        }));

        struct Cleanup(Option<super::PanicHook>);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::panic::take_hook();
                if let Some(previous) = self.0.take() {
                    std::panic::set_hook(previous);
                }
            }
        }

        let cleanup = Cleanup(Some(saved));
        let restore = PanicHookRestore::install(false, std::thread::current().id());

        // While our wrapper is installed, a worker-thread panic is logged and
        // does not reach the previous hook.
        let worker = std::thread::spawn(|| {
            let _ = std::panic::catch_unwind(|| panic!("background panic"));
        });
        let _ = worker.join();
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        restore.restore();

        let worker = std::thread::spawn(|| {
            let _ = std::panic::catch_unwind(|| panic!("worker after restore"));
        });
        let _ = worker.join();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the previous hook runs again after the guard is restored"
        );

        drop(cleanup);
    }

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
