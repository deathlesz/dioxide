//! Process-wide exit codes for CLI commands.

/// The command completed.
pub const SUCCESS: i32 = 0;

/// A runtime failure: provider error, unusable configuration file, I/O error.
pub const FAILURE: i32 = 1;

/// Invalid usage or configuration.
pub const USAGE: i32 = 2;
