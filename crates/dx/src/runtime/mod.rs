//! The session runtime: one actor per live session, a non-cloneable handle, and
//! one ordered bounded event consumer behind frontend-neutral capability types.

mod actor;
mod auth;
mod discovery;
pub mod handle;
pub mod open;
mod processes;
pub(crate) mod requests;
pub(crate) mod shutdown;
mod side;
pub mod stream;
pub mod subscriptions;

pub use handle::{Prompt, SessionEvents, SessionHandle, StartupInfo, TurnTicket, open};
pub use open::{
    Capabilities, IdleWake, OpenOptions, OpenTarget, ResumeRestrictions, Services, SessionError,
};
pub use subscriptions::{
    AgentSnapshot, AgentsSnapshot, ContextSnapshot, ProcessesSnapshot, QueueSnapshot,
    TasksSnapshot, Versioned,
};

#[cfg(test)]
pub(crate) mod tests;
