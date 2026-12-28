//! Session runtime shared by dx frontends.
//!
//! Frontends and the CLI reach typed session operations through this crate. It
//! stays independent of terminals and the dx binary.

pub mod interactive;
pub mod swarm;

mod attachments;
pub mod auth;
pub mod browser;
mod catalog_cache;
pub mod chatgpt_auth;
mod child_journal;
mod children;
mod codemode;
mod compaction;
mod compose;
pub mod config;
mod driver;
mod history;
mod images;
pub mod instructions;
mod landing;
pub(crate) mod last_model;
mod listing;
mod manage;
mod metrics;
pub mod model_select;
pub mod onboarding;
mod private_state;
mod project_fs;
pub mod providers;
mod recall;
pub mod root;
pub mod runtime;
mod session;
pub mod skills;
mod spawner;
pub mod state;
mod swarm_hub;
mod system_prompt;
pub mod text;
pub mod trust;
mod usage;
mod worktrees;
pub use codemode::{
    CodemodePreflightError, preflight as codemode_preflight,
    worker_status as codemode_worker_status,
};
pub use compose::sandbox_available;
pub use dx_tools::agent_tools::{attach_spawn_facts, spawn_agents_details};
pub use last_model::remembered_model;
pub use listing::{SessionRow, session_rows};
pub use manage::{
    ExportedReasoning, PruneReport, SENSITIVE_EXPORT_WARNING, SessionDetail, SessionExportFormat,
    delete_session, export_session, is_resumable, latest_session_for_project, load_session_detail,
    prune_sessions,
};
pub use metrics::load_snapshot;
pub use model_select::ModelPin;
pub use runtime::{
    Capabilities, IdleWake, McpAction, OpenOptions, OpenTarget, Prompt, ResumeRestrictions,
    Services, SessionError, SessionEvents, SessionHandle, SkillDelivery, StartupInfo, TurnTicket,
    open,
};
pub use session::SessionId;
pub use usage::rebuild_usage;

/// Where each provider's active credential came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AuthSources {
    pub openrouter: auth::AuthSource,
    pub opencode_go: auth::AuthSource,
    pub chatgpt: auth::AuthSource,
    pub litellm: auth::AuthSource,
}

impl AuthSources {
    /// The resolved credential source for one route.
    pub fn for_route(&self, route: providers::Route) -> auth::AuthSource {
        match route {
            providers::Route::OpenRouter => self.openrouter,
            providers::Route::OpencodeGo => self.opencode_go,
            providers::Route::ChatGpt => self.chatgpt,
            providers::Route::Litellm => self.litellm,
        }
    }

    /// Whether one route's credential is configured in the resolved sources.
    pub fn route_authenticated(&self, route: providers::Route) -> bool {
        self.for_route(route) != auth::AuthSource::Missing
    }

    /// Whether any route has an active credential.
    pub fn any_authenticated(&self) -> bool {
        providers::Route::ALL
            .into_iter()
            .any(|route| self.route_authenticated(route))
    }
}

#[cfg(test)]
mod journal_read;
