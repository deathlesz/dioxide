//! Opening a session from explicit options: journal restore or allocation,
//! saved model/mode restoration, lock checks, and warnings as data.

use std::sync::Arc;

use dx_core::question::QuestionRouter;

use crate::compose::Session;
use crate::config::Settings;
use crate::instructions::Instructions;
use crate::model_select::ModelPin;
use crate::session::{LoadedSession, SessionId, SessionJournal};
use crate::skills::SkillCatalog;
use crate::state::StatePaths;
use crate::usage::UsageLedger;

pub use crate::session::SessionError;

/// Which journal a new session owner opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenTarget {
    New { lazy: bool },
    Resume(SessionId),
}

/// How an idle actor may begin a turn nobody submitted directly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IdleWake {
    /// Background notices and queued follow-ups may wake an idle session.
    #[default]
    Automatic,
    /// Only explicit caller operations start or advance turns.
    CallerDriven,
}

/// A caller's restrictions on which loaded sessions may be resumed.
///
/// These are acceptance policy, not wake behavior: a future client can allow
/// active swarms while driving turns itself, or refuse pending input while
/// still accepting automatic notices. A refused candidate is inspected without
/// mutating its journal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResumeRestrictions {
    pub refuse_active_swarm: bool,
    pub refuse_pending_input: bool,
    /// Require credentials when startup restores the saved pin instead of an override.
    pub require_saved_credentials_on_open: bool,
}

impl ResumeRestrictions {
    /// The refusal a loaded session triggers, if any.
    pub(crate) fn refusal(&self, loaded: &LoadedSession) -> Option<String> {
        if self.refuse_active_swarm
            && loaded
                .swarm
                .as_ref()
                .is_some_and(dx_core::swarm::Swarm::is_active)
        {
            return Some(
                "cannot resume session with an active swarm: finish it with `/swarm finish` \
                 in the terminal interface; this client does not resume active swarms"
                    .to_owned(),
            );
        }

        if self.refuse_pending_input && !loaded.queued.is_empty() {
            return Some(format!(
                "cannot resume session with {} pending queued input: this client does not resume pending input",
                loaded.queued.len()
            ));
        }

        None
    }
}

/// Optional frontend-facing capabilities the runtime needs.
#[derive(Default)]
pub struct Capabilities {
    /// Question routing supplied by a frontend, or `None` for the unavailable
    /// handler.
    pub questions: Option<Arc<dyn QuestionRouter>>,
    pub idle_wake: IdleWake,
    pub resume: ResumeRestrictions,
}

/// Application services bundled for composition, without CLI options.
pub struct Services {
    pub auth_sources: crate::AuthSources,
    pub catalog: Option<Arc<SkillCatalog>>,
    pub instructions: Instructions,
}

/// Everything needed to open one session owner.
pub struct OpenOptions {
    pub settings: Settings,
    pub paths: StatePaths,
    pub target: OpenTarget,
    pub explicit_model: bool,
    pub explicit_mode: bool,
    /// Write the TUI's remembered model on every applied selection and fall
    /// back to it when no model is configured. Headless runs set `false`, so
    /// they never read or write `$XDG_STATE_HOME/dx/last_model.json`.
    pub remember_model: bool,
    pub capabilities: Capabilities,
    pub services: Services,
}

/// The journal and warnings prepared before the session is composed.
pub(crate) struct PreparedJournal {
    pub(crate) journal: Arc<SessionJournal>,
    pub(crate) loaded: Option<LoadedSession>,
    pub(crate) warnings: Vec<String>,
}

pub(crate) fn map_session_error(context: String, error: SessionError) -> SessionError {
    let message = format!("{context}: {error}");

    match error {
        SessionError::InvalidId(_)
        | SessionError::InvalidInput(_)
        | SessionError::RootMismatch { .. } => SessionError::InvalidInput(message),
        SessionError::InUse(_) | SessionError::Locked(_) => SessionError::Locked(message),
        SessionError::Busy(_) => SessionError::Busy(message),
        SessionError::Closed => SessionError::Closed,
        SessionError::Provider(error) => SessionError::Provider(error),
        SessionError::Config(error) => SessionError::Config(error),
        _ => SessionError::Storage(message),
    }
}

/// Open or allocate the journal described by `options`.
///
/// The options are updated in place with the saved model pin, restored mode
/// ceiling, swarm lock, and reasoning effort so composition builds from the
/// same values the journal will record. Warnings are returned as data rather
/// than printed or turned into exit codes.
pub(crate) async fn prepare_journal(
    options: &mut OpenOptions,
    ledger: Arc<UsageLedger>,
) -> Result<PreparedJournal, SessionError> {
    let mut warnings = Vec::new();

    match &options.target {
        OpenTarget::Resume(id) => {
            let id = id.clone();
            let project_root = options.settings.root.path.clone();
            let candidate = SessionJournal::open_candidate(
                &options.paths,
                &id,
                &project_root,
                Arc::clone(&ledger),
            )
            .await
            .map_err(|error| map_session_error(format!("cannot resume session {id}"), error))?;

            if let Some(message) = options.capabilities.resume.refusal(candidate.loaded()) {
                return Err(SessionError::Locked(format!(
                    "cannot resume session {id}: {message}"
                )));
            }

            let loaded = candidate.loaded();
            let pin = ModelPin::saved(loaded.provider.as_deref(), loaded.model.as_deref())
                .map_err(|error| {
                    SessionError::InvalidInput(format!("cannot resume session {id}: {error}"))
                })?;

            if !options.explicit_model {
                if options
                    .capabilities
                    .resume
                    .require_saved_credentials_on_open
                    && !options.services.auth_sources.route_authenticated(pin.route)
                {
                    return Err(crate::config::ConfigError::MissingCredentials(pin.route).into());
                }

                options.settings.model = Some(pin.to_string());
            }

            if !options.explicit_mode {
                options.settings.mode = options.settings.mode.most_restrictive(loaded.mode);
            }

            match crate::driver::mode::startup_target(
                loaded.mode,
                loaded.swarm.as_ref(),
                &loaded.members,
                options.settings.mode,
            ) {
                Ok(mode) => {
                    if mode != options.settings.mode {
                        warnings.push(format!(
                            "{}; keeping {} mode for session {id}",
                            crate::driver::mode::lock_message(),
                            mode.label()
                        ));
                    }

                    options.settings.mode = mode;
                }
                Err(message) => {
                    return Err(SessionError::Locked(format!(
                        "cannot resume session {id}: {message}"
                    )));
                }
            }

            if loaded.queue_paused && !loaded.queued.is_empty() {
                warnings.push(format!(
                    "{} queued follow-up(s) were restored paused; use the terminal interface \
                     to resume or discard them",
                    loaded.queued.len()
                ));
            }

            options.settings.reasoning_effort = loaded.reasoning_effort;

            let (journal, loaded) = candidate.accept().await?;

            Ok(PreparedJournal {
                journal: Arc::new(journal),
                loaded: Some(loaded),
                warnings,
            })
        }
        OpenTarget::New { lazy } => {
            // TUI start precedence: an explicit selection (CLI / DX_MODEL /
            // provider.model) already sits in `settings.model` and wins. With
            // none, the TUI falls back to its remembered pin if the pin's
            // route is authenticated; headless runs never read the file.
            if options.remember_model
                && !options.explicit_model
                && options
                    .settings
                    .model
                    .as_deref()
                    .is_none_or(|model| model.trim().is_empty())
                && let Some(pin) = crate::last_model::load_authenticated(
                    &options.paths,
                    &options.services.auth_sources,
                )
            {
                options.settings.model = Some(pin.to_string());
            }

            if *lazy {
                // The terminal interface writes nothing until the user does
                // something, so an unused session leaves no directory behind.
                let journal = SessionJournal::pending(
                    &options.paths,
                    &options.settings.root.path,
                    options.settings.model.clone(),
                    options.settings.mode,
                    options.settings.reasoning_effort,
                    None,
                    Some(ledger),
                )
                .map_err(|error| {
                    map_session_error("cannot allocate a session".to_owned(), error)
                })?;

                Ok(PreparedJournal {
                    journal: Arc::new(journal),
                    loaded: None,
                    warnings,
                })
            } else {
                let journal = SessionJournal::create(
                    &options.paths,
                    &options.settings.root.path,
                    options.settings.model.clone(),
                    options.settings.mode,
                    options.settings.reasoning_effort,
                    ledger,
                )
                .await
                .map_err(|error| map_session_error("cannot create a session".to_owned(), error))?;

                Ok(PreparedJournal {
                    journal: Arc::new(journal),
                    loaded: None,
                    warnings,
                })
            }
        }
    }
}

/// Build one session from the prepared journal and explicit options.
pub(crate) async fn compose_session(
    options: &OpenOptions,
    prepared: &PreparedJournal,
    ledger: Arc<UsageLedger>,
    catalog: Option<Arc<SkillCatalog>>,
    publisher: crate::runtime::stream::Publisher,
    emitter: dx_core::event::EventEmitter,
) -> Result<Session, SessionError> {
    let loaded = prepared.loaded.as_ref();
    let conversation = loaded
        .map(|loaded| loaded.conversation.clone())
        .unwrap_or_default();
    let projection = loaded.and_then(|loaded| loaded.projection.clone());

    let agent_env = crate::compose::AgentEnv {
        paths: options.paths.clone(),
        ledger: Some(ledger),
        events: emitter,
        publisher,
        tasks: loaded
            .map(|loaded| loaded.tasks.clone())
            .unwrap_or_default(),
        members: loaded
            .map(|loaded| loaded.members.clone())
            .unwrap_or_default(),
        swarm: loaded.and_then(|loaded| loaded.swarm.clone()),
    };

    let recall: Arc<dyn dx_tools::recall::SessionRecall> =
        Arc::new(crate::recall::JournalRecall::new(
            options.paths.clone(),
            crate::recall::RecallLimits::default(),
        ));

    let mut session = crate::compose::build(
        crate::compose::SessionInputs {
            settings: &options.settings,
            instructions: &options.services.instructions,
            questions: options.capabilities.questions.clone(),
            model: options.settings.model.clone(),
            mode: options.settings.mode,
            conversation,
            projection,
            journal: Some(Arc::clone(&prepared.journal)),
            recall: Some(recall),
            agents: Some(agent_env),
        },
        catalog,
    )
    .await
    .map_err(map_build_error)?;

    if let Some(loaded) = loaded {
        session.nested_audit = loaded.nested_audit.clone();
        session.reasoning_history = loaded.reasoning_history.clone();
        session.agent.resume_after_turn(loaded.last_turn);
    }

    Ok(session)
}

fn map_build_error(error: crate::compose::BuildError) -> SessionError {
    match error {
        crate::compose::BuildError::Config(error) => SessionError::Config(error),
        crate::compose::BuildError::Provider(error) => SessionError::Provider(error),
        crate::compose::BuildError::InvalidConfig(message) => SessionError::InvalidInput(message),
    }
}
