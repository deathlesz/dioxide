//! On-demand subscription usage limits for the `/usage` panel.
//!
//! Opening the panel asks only the selected subscription provider for fresh
//! limits. Every read is tagged with a token carrying the panel generation, the
//! route, and the current authentication generation (never a credential); a
//! result whose token no longer matches the active panel is discarded.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dx_core::error::ProviderError;
use dx_tui::bridge::{LimitStatus, LimitUnit, LimitWindow, LimitsSnapshot, LimitsView};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::providers::{Route, RouteLimits, RoutingProvider};

/// Upper bound for one limits read. Tests use a shorter bound so a delayed
/// fixture can exercise the timeout without slowing the suite.
#[cfg(not(test))]
pub(crate) const LIMITS_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
pub(crate) const LIMITS_TIMEOUT: Duration = Duration::from_millis(400);

/// Why an in-flight limits view was invalidated by a credential change.
pub(crate) const AUTH_CHANGED_REASON: &str = "account changed; reopen usage for current limits";
/// Why an in-flight limits view was invalidated by a model or route change.
pub(crate) const MODEL_CHANGED_REASON: &str = "model changed; reopen usage for current limits";

/// Identifies one panel-open limits read.
///
/// Carries no credential: it only lets a late answer prove it still belongs to
/// the open panel, selected route, and current authentication generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LimitsToken {
    pub(crate) panel_generation: u64,
    pub(crate) route: Route,
    pub(crate) auth_generation: u64,
}

/// Unix seconds now, used for fetch timestamps.
pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

#[derive(Default)]
struct State {
    /// The panel and read currently allowed to publish a result.
    active: Option<LimitsToken>,
    task: Option<tokio::task::AbortHandle>,
    /// Route and authentication generation pairs waiting out a provider's
    /// `Retry-After`.
    retry_after: BTreeMap<(Route, u64), Instant>,
}

/// Owns the one in-flight limits read for the usage panel.
pub(crate) struct LimitsController {
    state: Arc<Mutex<State>>,
    snapshot: watch::Sender<LimitsSnapshot>,
    timeout: Duration,
}

impl LimitsController {
    pub(crate) fn new(snapshot: watch::Sender<LimitsSnapshot>) -> Self {
        Self {
            state: Arc::default(),
            snapshot,
            timeout: LIMITS_TIMEOUT,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Start (or share) the read for one panel open.
    ///
    /// A duplicate open for the same token shares the current read; a new
    /// panel generation, route, or authentication generation supersedes the
    /// old read. Unsupported routes and retry windows publish their state
    /// synchronously without touching the network.
    pub(crate) fn open(&self, token: LimitsToken, routing: Option<Arc<RoutingProvider>>) {
        let mut state = self.lock();

        if state.active.as_ref() == Some(&token) {
            return;
        }

        if let Some(task) = state.task.take() {
            task.abort();
        }

        state.active = Some(token.clone());

        let now = Instant::now();
        let key = (token.route, token.auth_generation);

        if let Some(until) = state.retry_after.get(&key).copied()
            && until > now
        {
            let remaining_ms = until.duration_since(now).as_millis();
            let seconds = u64::try_from(remaining_ms)
                .unwrap_or(u64::MAX)
                .div_ceil(1_000)
                .max(1);

            self.publish(
                &token,
                LimitsView::Failed {
                    message: format!(
                        "{} rate limited the limits request; retry after {seconds}s",
                        token.route.label()
                    ),
                },
            );

            return;
        }
        state.retry_after.retain(|_, until| *until > now);

        self.publish(&token, LimitsView::Loading);

        let timeout = self.timeout;
        let state_arc = Arc::clone(&self.state);
        let sender = self.snapshot.clone();
        let task_token = token.clone();
        let handle = tokio::spawn(async move {
            let outcome = match routing {
                Some(routing) => {
                    match tokio::time::timeout(timeout, routing.usage_limits(task_token.route))
                        .await
                    {
                        Ok(result) => FetchOutcome::Limits(result),
                        Err(_) => FetchOutcome::TimedOut,
                    }
                }
                None => FetchOutcome::Limits(RouteLimits::NotConnected),
            };

            finish(&state_arc, &sender, &task_token, outcome, timeout);
        });

        state.task = Some(handle.abort_handle());
    }

    /// Discard a read when its panel closes, unless a newer panel replaced it.
    pub(crate) fn close(&self, panel_generation: u64) {
        let mut state = self.lock();

        if state
            .active
            .as_ref()
            .is_some_and(|token| token.panel_generation == panel_generation)
        {
            if let Some(task) = state.task.take() {
                task.abort();
            }

            state.active = None;
        }
    }

    /// Discard an open panel's read after a model, route, or account change.
    ///
    /// The panel is labelled unavailable instead of leaving old data or a
    /// perpetual loading spinner behind.
    pub(crate) fn invalidate(&self, reason: &'static str, route: Route) {
        let mut state = self.lock();
        let Some(token) = state.active.take() else {
            return;
        };

        if let Some(task) = state.task.take() {
            task.abort();
        }

        let _ = self.snapshot.send(LimitsSnapshot {
            panel_generation: token.panel_generation,
            route: Some(route.id().to_owned()),
            view: LimitsView::Unavailable {
                reason: reason.to_owned(),
            },
        });
    }

    /// Stop any in-flight read when the driver exits.
    pub(crate) fn shutdown(&self) {
        let mut state = self.lock();

        if let Some(task) = state.task.take() {
            task.abort();
        }

        state.active = None;
    }

    fn publish(&self, token: &LimitsToken, view: LimitsView) {
        let _ = self.snapshot.send(LimitsSnapshot {
            panel_generation: token.panel_generation,
            route: Some(token.route.id().to_owned()),
            view,
        });
    }
}

enum FetchOutcome {
    Limits(RouteLimits),
    TimedOut,
}

fn finish(
    state: &Arc<Mutex<State>>,
    sender: &watch::Sender<LimitsSnapshot>,
    token: &LimitsToken,
    outcome: FetchOutcome,
    timeout: Duration,
) {
    let fetched_at = unix_now();
    let (view, retry_until) = match outcome {
        FetchOutcome::TimedOut => (
            LimitsView::Failed {
                message: format!(
                    "{} usage limits request timed out after {} ms",
                    token.route.label(),
                    timeout.as_millis()
                ),
            },
            None,
        ),
        FetchOutcome::Limits(RouteLimits::ChatGpt(usage)) => {
            let windows = usage
                .into_iter()
                .map(|w| LimitWindow {
                    name: w.name.to_owned(),
                    unit: LimitUnit::Percent,
                    used_percent: Some(w.percent_used),
                    remaining_percent: Some(100 - w.percent_used),
                    status: if w.limited {
                        LimitStatus::RateLimited
                    } else {
                        LimitStatus::Ok
                    },
                    reset_at: w.reset_at,
                    fetched_at,
                })
                .collect();
            (LimitsView::Available { windows }, None)
        }
        FetchOutcome::Limits(RouteLimits::Available(usage)) => {
            let windows = usage
                .windows
                .into_iter()
                .map(|window| LimitWindow {
                    name: window.name.to_owned(),
                    unit: LimitUnit::Percent,
                    used_percent: Some(window.percent_used),
                    remaining_percent: Some(100u8.saturating_sub(window.percent_used)),
                    status: match window.status {
                        dx_opencode::UsageWindowStatus::Ok => LimitStatus::Ok,
                        dx_opencode::UsageWindowStatus::RateLimited => LimitStatus::RateLimited,
                        dx_opencode::UsageWindowStatus::Unknown => LimitStatus::Unknown,
                    },
                    reset_at: window.resets_at,
                    fetched_at,
                })
                .collect::<Vec<_>>();

            if windows.is_empty() {
                (
                    LimitsView::Failed {
                        message: format!("{} returned no usage limit windows", token.route.label()),
                    },
                    None,
                )
            } else {
                (LimitsView::Available { windows }, None)
            }
        }
        FetchOutcome::Limits(RouteLimits::Unavailable(reason)) => (
            LimitsView::Unavailable {
                reason: reason.to_owned(),
            },
            None,
        ),
        FetchOutcome::Limits(RouteLimits::NotConnected) => (
            LimitsView::Unavailable {
                reason: format!(
                    "{} is not connected; run /login {}",
                    token.route.label(),
                    token.route.id()
                ),
            },
            None,
        ),
        FetchOutcome::Limits(RouteLimits::Failed(error)) => failed_view(token.route, error),
    };

    let mut state = state.lock().unwrap_or_else(|poison| poison.into_inner());

    // A received Retry-After applies to this credential even if its panel
    // closed before publication. A late reply must not shorten a newer wait.
    if let Some(until) = retry_until {
        state
            .retry_after
            .entry((token.route, token.auth_generation))
            .and_modify(|current| *current = (*current).max(until))
            .or_insert(until);
    }

    if state.active.as_ref() != Some(token) {
        return;
    }

    state.task = None;

    let _ = sender.send(LimitsSnapshot {
        panel_generation: token.panel_generation,
        route: Some(token.route.id().to_owned()),
        view,
    });
}

#[tokio::test]
async fn metrics_limits_close_racing_a_429_preserves_only_the_cooldown() {
    let (sender, mut receiver) = watch::channel(LimitsSnapshot::default());
    let controller = LimitsController::new(sender.clone());
    let mut token = LimitsToken {
        panel_generation: 1,
        route: Route::OpencodeGo,
        auth_generation: 3,
    };
    controller.open(token.clone(), None);
    receiver.borrow_and_update();
    controller.close(1);

    // The provider already replied, but close won the state lock.
    finish(
        &controller.state,
        &sender,
        &token,
        FetchOutcome::Limits(RouteLimits::Failed(ProviderError::RateLimited {
            message: String::new(),
            retry_after_ms: Some(60_000),
        })),
        LIMITS_TIMEOUT,
    );
    assert!(!receiver.has_changed().unwrap());

    token.panel_generation = 2;
    controller.open(token.clone(), None);
    assert!(
        matches!(&receiver.borrow().view, LimitsView::Failed { message } if message.contains("retry after"))
    );

    token.panel_generation = 3;
    token.auth_generation += 1;
    controller.open(token, None);
    assert!(matches!(receiver.borrow().view, LimitsView::Loading));
    controller.shutdown();
}

/// Map a provider failure onto a fixed panel message with no response body or
/// raw provider text.
fn failed_view(route: Route, error: ProviderError) -> (LimitsView, Option<Instant>) {
    let label = route.label();

    match error.unclassified() {
        ProviderError::RateLimited { retry_after_ms, .. } => {
            let wait = retry_after_ms.map(Duration::from_millis);
            let message = match wait {
                Some(wait) if !wait.is_zero() => {
                    let seconds = u64::try_from(wait.as_millis())
                        .unwrap_or(u64::MAX)
                        .div_ceil(1_000)
                        .max(1);

                    format!("{label} rate limited the limits request; retry after {seconds}s")
                }
                _ => format!("{label} rate limited the limits request; try again later"),
            };
            let until = wait.and_then(|wait| Instant::now().checked_add(wait));

            (LimitsView::Failed { message }, until)
        }
        ProviderError::Auth(_) if route == Route::ChatGpt => (
            LimitsView::Failed {
                message: "ChatGPT rejected the usage token or workspace".to_owned(),
            },
            None,
        ),
        ProviderError::Auth(_) => (
            LimitsView::Failed {
                message: format!(
                    "{label} rejected the credential for usage limits; run /login {}",
                    route.id()
                ),
            },
            None,
        ),
        ProviderError::MissingCredentials => (
            LimitsView::Unavailable {
                reason: format!("{label} is not connected; run /login {}", route.id()),
            },
            None,
        ),
        ProviderError::Upstream { status: 403, .. } => (
            LimitsView::Failed {
                message: format!("{label} usage limits require an active subscription"),
            },
            None,
        ),
        ProviderError::Upstream { status, .. } => (
            LimitsView::Failed {
                message: format!("{label} usage limits request failed (HTTP {status})"),
            },
            None,
        ),
        ProviderError::MalformedStream(_) => (
            LimitsView::Failed {
                message: format!("{label} usage limits response was invalid"),
            },
            None,
        ),
        _ => (
            LimitsView::Failed {
                message: format!("{label} usage limits request failed"),
            },
            None,
        ),
    }
}
