//! Full-screen terminal frontend for dx.
//!
//! The TUI consumes the same [`dx_core::event::AgentEvent`] stream as the
//! headless renderers. It never calls the provider or tools directly; it forwards
//! prompts and cancellations over [`bridge::TuiCommand`] and answers structured
//! questions through [`question::TuiQuestionRouter`].

mod activity;
mod board;
pub mod bridge;
pub mod clipboard;
pub mod commands;
pub mod edit;
pub mod files;
mod fuzzy;
pub mod images;
mod input;
pub mod markdown;
pub mod notify;
pub mod question;
pub mod run;
mod session;
pub use session::{BrowserOpener, SystemBrowser, open_browser, spawn_session};
pub mod spinner;
pub mod state;
pub mod terminal;
pub mod theme;
pub mod transcript;
pub mod ui;

pub use board::{Board, open_board};
pub use bridge::{
    AuthKind, AuthSnapshot, CatalogSnapshot, ContextSnapshot, McpAction, McpActions, McpLifecycle,
    McpServerRow, McpSnapshot, ModelRow, TuiBridge, TuiCommand, TuiEndpoints, bridge,
};
pub use clipboard::{ClipboardError, ClipboardImage, ClipboardImageSource, SystemClipboard};
pub use commands::{COMMANDS, CommandSpec, Completion, ValueSpec, suggestions};
pub use markdown::{RenderedLine, render as render_markdown};
pub use notify::{Notifier, RecordingNotifier, SystemNotifier};
pub use question::{PendingQuestion, TuiQuestionRouter};
pub use run::{AskOutcome, DriverEnd, TuiConfig, TuiError, ask, run as run_tui, run_with_services};
pub use state::{
    AppState, DownView, Entry, Header, MemberView, PostView, PromptRoute, SwarmView, UsageTotals,
    format_age, now_seconds, route_prompt,
};
pub use terminal::TerminalGuard;
pub use theme::Theme;
pub use ui::{TranscriptLayout, render};
