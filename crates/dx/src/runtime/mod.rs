//! The session runtime: one actor per live session, a non-cloneable handle, and
//! one ordered bounded event consumer behind frontend-neutral capability types.

mod actor;
mod discovery;
pub mod handle;
pub mod open;
pub(crate) mod shutdown;
pub mod stream;
pub mod subscriptions;

pub use handle::{Prompt, SessionEvents, SessionHandle, TurnTicket};
pub use open::{Capabilities, IdleWake, OpenOptions, OpenTarget, Services, SessionError};
pub use subscriptions::{
    AgentSnapshot, AgentsSnapshot, ContextSnapshot, ProcessesSnapshot, QueueSnapshot,
    TasksSnapshot, Versioned,
};

#[cfg(test)]
mod tests;
