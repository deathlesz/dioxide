//! Credentials: saving a key, signing in to a subscription, and logging out.
//!
//! Every credential change replaces one provider's client and reloads the
//! catalog it can see. The other provider keeps its credential and its
//! connection, so logging into Go never disconnects OpenRouter.

use dx_core::event::AgentEvent;
use dx_tui::bridge::AuthSnapshot;
use dx_tui::bridge::TuiCommand;
use tokio::sync::{mpsc, watch};

use super::Runtime;
use super::events::Events;
use super::model::{self, CatalogRun};
use crate::compose::Session;
use crate::providers::Route;

/// The credentials in effect and where each one came from.
pub(super) struct Auth {
    sources: crate::AuthSources,
    snapshot: watch::Sender<AuthSnapshot>,
    /// The sign-in link while a ChatGPT login is in progress.
    login_link: watch::Sender<Option<dx_core::Secret>>,
    /// Increments on every credential change, so a limits read started under
    /// the previous account can never publish as current.
    generation: u64,
}

impl Auth {
    pub(super) fn new(
        sources: crate::AuthSources,
        snapshot: watch::Sender<AuthSnapshot>,
        login_link: watch::Sender<Option<dx_core::Secret>>,
    ) -> Self {
        Self {
            sources,
            snapshot,
            login_link,
            generation: 0,
        }
    }

    pub(super) fn current(&self) -> AuthSnapshot {
        self.sources.snapshot()
    }

    /// The current authentication generation, never a credential.
    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    fn publish(&self) {
        let _ = self.snapshot.send(self.current());
    }

    /// Show a sign-in link, or clear it once the attempt ends.
    fn publish_login_link(&self, link: Option<&str>) {
        let _ = self.login_link.send(link.map(dx_core::Secret::new));
    }

    fn set(&mut self, route: Route, source: crate::auth::AuthSource) {
        match route {
            Route::OpenRouter => self.sources.openrouter = source,
            Route::OpencodeGo => self.sources.opencode_go = source,
            Route::ChatGpt => self.sources.chatgpt = source,
        }
        self.generation = self.generation.wrapping_add(1);
    }
}

/// The environment override for one provider, which always wins over a stored
/// key.
fn environment_key(provider: &str) -> Option<String> {
    crate::auth::environment_credential(provider).map(|(_, key)| key)
}

/// `TuiCommand::SaveApiKey`: store one provider's key and activate it.
pub(super) async fn save_api_key(
    session: &mut Session,
    runtime: &mut Runtime,
    catalog: &mut CatalogRun,
    provider: &'static str,
    key: dx_core::Secret,
    events: &Events,
) {
    let Some(route) = Route::from_id(provider).filter(|route| route.stores_api_key()) else {
        return;
    };

    match crate::auth::validate_api_key(key.expose()) {
        Ok(key) => match crate::auth::save(&crate::auth::path(&runtime.paths), provider, key) {
            Ok(()) => {
                let active = environment_key(provider).unwrap_or_else(|| key.to_owned());
                apply_credentials(session, runtime, catalog, route, Some(active), events).await;
            }
            Err(error) => {
                events
                    .send(AgentEvent::Error {
                        message: error.to_string(),
                    })
                    .await;
            }
        },
        Err(error) => {
            events
                .send(AgentEvent::Error {
                    message: error.to_string(),
                })
                .await;
        }
    }
}

/// `TuiCommand::ChatGptLogin`: run one sign-in attempt.
///
/// Returns `false` when the interface went away mid-attempt.
pub(super) async fn chatgpt_login_command(
    session: &mut Session,
    runtime: &mut Runtime,
    catalog: &mut CatalogRun,
    commands: &mut mpsc::UnboundedReceiver<TuiCommand>,
    events: &Events,
) -> bool {
    let path = crate::auth::path(&runtime.paths);
    let outcome = chatgpt_login(
        &path,
        &session.prompt_inputs.settings.proxy,
        &runtime.auth,
        commands,
        events,
    )
    .await;
    runtime.auth.publish_login_link(None);

    match outcome {
        None => {
            runtime.quit = true;
            false
        }
        Some(Ok(())) => {
            update_chatgpt(session, runtime, catalog, true, events).await;

            true
        }
        Some(Err(error)) => {
            events
                .send(AgentEvent::Warning {
                    message: error.to_string(),
                })
                .await;

            true
        }
    }
}

/// `TuiCommand::Logout`: forget the named provider's stored credential.
pub(super) async fn logout_command(
    session: &mut Session,
    runtime: &mut Runtime,
    catalog: &mut CatalogRun,
    provider: &str,
    events: &Events,
) {
    match crate::model_select::route(provider) {
        Some(Route::ChatGpt) => {
            match crate::chatgpt_auth::logout(&crate::auth::path(&runtime.paths)).await {
                Ok(()) => update_chatgpt(session, runtime, catalog, false, events).await,
                Err(error) => {
                    events
                        .send(AgentEvent::Error {
                            message: error.to_string(),
                        })
                        .await;
                }
            }
        }
        Some(route) => logout(session, runtime, catalog, route, events).await,
        None => {
            events.send(AgentEvent::Error {
                message: format!(
                    "unknown provider `{provider}`; use `openrouter`, `opencode-go`, or `chatgpt`"
                ),
            }).await;
        }
    }
}

/// Run one ChatGPT sign-in, forwarding the browser and paste commands it needs.
async fn chatgpt_login(
    path: &std::path::Path,
    proxy: &dx_http::ProxyPolicy,
    auth: &Auth,
    commands: &mut mpsc::UnboundedReceiver<TuiCommand>,
    events: &Events,
) -> Option<Result<(), crate::chatgpt_auth::Error>> {
    use crate::chatgpt_auth::{self, Error};
    let attempt = match chatgpt_auth::begin(path.to_owned()).await {
        Ok(attempt) => attempt,
        Err(error) => return Some(Err(error)),
    };
    let url = attempt.url.to_string();
    auth.publish_login_link(Some(&url));
    let (paste, receiver) = mpsc::channel(1);
    let finish = attempt.finish(path.to_owned(), receiver, proxy);
    tokio::pin!(finish);

    loop {
        tokio::select! {
            biased;
            command = commands.recv() => match command {
                Some(TuiCommand::ChatGptCancel) => return Some(Err(Error::Cancelled)),
                Some(TuiCommand::ChatGptOpenBrowser) => {
                    if chatgpt_auth::open_browser(&url).await.is_err() {
                        events.send(AgentEvent::Warning { message: "could not launch the browser; open the sign-in link manually.".into() }).await;
                    }
                }
                Some(TuiCommand::ChatGptPaste(value)) => {
                    let _ = paste.try_send(value);
                }
                Some(TuiCommand::Quit) | None => return None,
                _ => {}
            },
            result = &mut finish => return Some(result),
        }
    }
}

async fn update_chatgpt(
    session: &mut Session,
    runtime: &mut Runtime,
    catalog: &mut CatalogRun,
    connected: bool,
    events: &Events,
) {
    let Some(routing) = session.routing.clone() else {
        return;
    };
    if let Err(error) = routing.set_chatgpt(&crate::auth::path(&runtime.paths), connected) {
        events
            .send(AgentEvent::Error {
                message: error.to_string(),
            })
            .await;
        return;
    }
    session.has_credentials = routing.has_credentials();
    runtime.auth.set(
        Route::ChatGpt,
        if connected {
            crate::auth::AuthSource::Stored
        } else {
            crate::auth::AuthSource::Missing
        },
    );
    runtime.auth.publish();
    runtime.limits.invalidate(
        crate::metrics::limits::AUTH_CHANGED_REASON,
        session.selected_route(),
    );
    catalog.publish_pending();
    if session.has_credentials {
        model::seed_catalog(session, catalog, &runtime.lifecycle, events).await;
        catalog.restart(session);
    } else {
        catalog.publish_unauthenticated(session, &runtime.lifecycle);
    }
    events
        .send(AgentEvent::Warning {
            message: if connected {
                crate::chatgpt_auth::CONNECTED.into()
            } else {
                crate::chatgpt_auth::SIGNED_OUT.into()
            },
        })
        .await;
}

/// Forget one provider's stored key; an environment key keeps it connected.
///
/// The credentials file is written off the driver task, so a ChatGPT refresh
/// holding its lock across network I/O cannot stall the interface.
async fn logout(
    session: &mut Session,
    runtime: &mut Runtime,
    catalog: &mut CatalogRun,
    route: Route,
    events: &Events,
) {
    if let Err(error) =
        crate::auth::remove_async(&crate::auth::path(&runtime.paths), route.id()).await
    {
        events
            .send(AgentEvent::Error {
                message: error.to_string(),
            })
            .await;

        return;
    }

    let environment = environment_key(route.id());

    apply_credentials(session, runtime, catalog, route, environment, events).await;

    if let Some((variable, _)) = crate::auth::environment_credential(route.id()) {
        events
            .send(AgentEvent::Warning {
                message: format!("{variable} is set, so the session stays connected"),
            })
            .await;
    }
}

/// Swap one provider's credential and reload the catalog it can see.
///
/// Only the affected provider's client is rebuilt; the other keeps its
/// credential and its connection.
async fn apply_credentials(
    session: &mut Session,
    runtime: &mut Runtime,
    catalog: &mut CatalogRun,
    route: Route,
    api_key: Option<String>,
    events: &Events,
) {
    // A credential change re-routes the session, so a warming window opened
    // under the old route must not fire a request on the new one.
    runtime.warming.reset().await;

    if let Err(error) = session.set_credential(route, api_key.as_deref()) {
        events
            .send(AgentEvent::Error {
                message: format!("cannot switch credentials: {error}"),
            })
            .await;

        return;
    }

    // The login modal shows the source of the provider it is about to save a key
    // for, so the snapshot follows every login and logout.
    let environment = environment_key(route.id()).is_some();
    let source = match (&api_key, environment) {
        (Some(_), true) => crate::auth::AuthSource::Environment,
        (Some(_), false) => crate::auth::AuthSource::Stored,
        (None, _) => crate::auth::AuthSource::Missing,
    };

    if route == Route::ChatGpt {
        return;
    }

    runtime.auth.set(route, source);
    runtime.auth.publish();
    runtime.limits.invalidate(
        crate::metrics::limits::AUTH_CHANGED_REASON,
        session.selected_route(),
    );
    catalog.publish_pending();
    runtime.boundary.model = None;

    if session.has_credentials {
        model::seed_catalog(session, catalog, &runtime.lifecycle, events).await;
        catalog.restart(session);
    } else {
        catalog.publish_unauthenticated(session, &runtime.lifecycle);
    }
}
