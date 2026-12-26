//! On-demand subscription usage limits for the `/usage` panel.
//!
//! Opening the panel asks only the selected subscription provider for fresh
//! limits. Every read is tagged with a token carrying the panel generation, the
//! route, and the current authentication generation (never a credential); a
//! result whose token no longer matches the active panel is discarded.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::super::runtime::subscriptions::{
    LimitStatus, LimitUnit, LimitWindow, LimitsSnapshot, LimitsView, WatchHub,
};
use dx_core::error::ProviderError;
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
/// the source session, open panel, selected route, and authentication generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LimitsToken {
    pub(crate) epoch: u64,
    pub(crate) request_id: u64,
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

/// Where a limits answer is published.
#[derive(Clone)]
struct LimitsSink(Arc<WatchHub>);

impl LimitsSink {
    fn publish(&self, epoch: u64, snapshot: LimitsSnapshot) {
        self.0.publish_limits(epoch, snapshot);
    }
}

/// Owns the one in-flight limits read for the usage panel.
pub(crate) struct LimitsController {
    state: Arc<Mutex<State>>,
    sink: LimitsSink,
    timeout: Duration,
}

impl LimitsController {
    pub(crate) fn new(watches: Arc<WatchHub>) -> Self {
        Self {
            state: Arc::default(),
            sink: LimitsSink(watches),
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
        let sink = self.sink.clone();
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

            finish(&state_arc, &sink, &task_token, outcome, timeout);
        });

        state.task = Some(handle.abort_handle());
    }

    /// Discard a read when its panel closes, unless a newer panel replaced it.
    pub(crate) fn close(&self, request_id: u64) {
        let mut state = self.lock();

        if state
            .active
            .as_ref()
            .is_some_and(|token| token.request_id == request_id)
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

        self.sink.publish(
            self.sink.0.current_epoch(),
            LimitsSnapshot {
                request_id: token.request_id,
                route: Some(route.id().to_owned()),
                view: LimitsView::Unavailable {
                    reason: reason.to_owned(),
                },
            },
        );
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
        self.sink.publish(
            token.epoch,
            LimitsSnapshot {
                request_id: token.request_id,
                route: Some(token.route.id().to_owned()),
                view,
            },
        );
    }
}

enum FetchOutcome {
    Limits(RouteLimits),
    TimedOut,
}

fn finish(
    state: &Arc<Mutex<State>>,
    sink: &LimitsSink,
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
                    amount_used: None,
                    amount_limit: None,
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
                    amount_used: None,
                    amount_limit: None,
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
        FetchOutcome::Limits(RouteLimits::Litellm(info)) => (
            LimitsView::Available {
                windows: vec![litellm_budget_window(info, fetched_at)],
            },
            None,
        ),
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

    sink.publish(
        token.epoch,
        LimitsSnapshot {
            request_id: token.request_id,
            route: Some(token.route.id().to_owned()),
            view,
        },
    );
}

#[tokio::test]
async fn metrics_limits_close_racing_a_429_preserves_only_the_cooldown() {
    let watches = std::sync::Arc::new(WatchHub::new(1));
    let mut receiver = watches.subscribe_limits();
    let controller = LimitsController::new(std::sync::Arc::clone(&watches));
    let mut token = LimitsToken {
        epoch: 1,
        request_id: 1,
        route: Route::OpencodeGo,
        auth_generation: 3,
    };
    controller.open(token.clone(), None);
    receiver.borrow_and_update();
    controller.close(1);

    // The provider already replied, but close won the state lock.
    finish(
        &controller.state,
        &controller.sink,
        &token,
        FetchOutcome::Limits(RouteLimits::Failed(ProviderError::RateLimited {
            message: String::new(),
            retry_after_ms: Some(60_000),
        })),
        LIMITS_TIMEOUT,
    );
    assert!(!receiver.has_changed().unwrap());

    token.request_id = 2;
    controller.open(token.clone(), None);
    assert!(
        matches!(&receiver.borrow().value.view, LimitsView::Failed { message } if message.contains("retry after"))
    );

    token.request_id = 3;
    token.auth_generation += 1;
    controller.open(token, None);
    assert!(matches!(receiver.borrow().value.view, LimitsView::Loading));
    controller.shutdown();
}

/// Build the single budget window a LiteLLM key read renders.
///
/// A positive `max_budget` with a parseable `spend` yields a partially
/// filled percentage window; a null or zero cap (or an unparseable amount)
/// yields the uncapped form: spend shown as text with no fill.
fn litellm_budget_window(info: dx_litellm::KeyInfo, fetched_at: u64) -> LimitWindow {
    let spend_text = info
        .spend
        .map(|spend| spend.trim().to_owned())
        .filter(|spend| !spend.is_empty());
    let max_text = info
        .max_budget
        .map(|budget| budget.trim().to_owned())
        .filter(|budget| !budget.is_empty());
    let spend = spend_text
        .as_deref()
        .and_then(dx_core::usage::Decimal::parse);
    let max = max_text
        .as_deref()
        .and_then(dx_core::usage::Decimal::parse)
        .filter(|max| !max.is_zero() && *max > dx_core::usage::Decimal::zero());

    let (used_percent, remaining_percent, status) = match (spend, max) {
        (Some(spend), Some(max)) => {
            // Compare the exact amounts: 99.5 of 100 renders as a full bar but
            // is not rate limited. Rounding is for the displayed percent only.
            let percent = (spend_to_f64(spend) / spend_to_f64(max) * 100.0)
                .round()
                .clamp(0.0, 100.0) as u8;
            (
                Some(percent),
                Some(100u8.saturating_sub(percent)),
                if spend >= max {
                    LimitStatus::RateLimited
                } else {
                    LimitStatus::Ok
                },
            )
        }
        _ => (None, None, LimitStatus::Ok),
    };

    LimitWindow {
        name: "Budget".to_owned(),
        unit: LimitUnit::Usd,
        used_percent,
        remaining_percent,
        amount_used: spend_text,
        amount_limit: max_text.filter(|_| max.is_some()),
        status,
        reset_at: info.budget_reset_at,
        fetched_at,
    }
}

fn spend_to_f64(amount: dx_core::usage::Decimal) -> f64 {
    amount.render().parse::<f64>().unwrap_or(0.0)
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
        ProviderError::Upstream { status: 403, .. } if route != Route::Litellm => (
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

#[tokio::test]
async fn metrics_limits_supported_route_publishes_windows_and_ignores_closed_panel() {
    use dx_openai::test_support::{FakeServer, Reply};
    use tokio::sync::Notify;

    let supported = |rolling: u8| {
        format!(
            r#"{{"usage":{{
                "rolling":{{"status":"ok","percent":{rolling},"resetsAt":"2026-11-21T15:00:00.000Z"}},
                "weekly":{{"status":"rate-limited","percent":100,"resetsAt":"2026-11-23T00:00:00.000Z"}},
                "monthly":{{"status":"ok","percent":50}}
            }}}}"#
        )
    };
    let first_gate = std::sync::Arc::new(Notify::new());
    let second_gate = std::sync::Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        Reply::json(supported(30)).with_gate(std::sync::Arc::clone(&first_gate)),
        Reply::json(supported(5)).with_gate(std::sync::Arc::clone(&second_gate)),
    ])
    .await;
    let routing = std::sync::Arc::new(RoutingProvider::for_loopback_opencode_go(
        server.base_url(),
        "test-key",
    ));
    let watches = std::sync::Arc::new(WatchHub::new(1));
    let mut receiver = watches.subscribe_limits();
    let controller = LimitsController::new(std::sync::Arc::clone(&watches));
    let token = LimitsToken {
        epoch: 1,
        request_id: 1,
        route: Route::OpencodeGo,
        auth_generation: 0,
    };

    controller.open(token.clone(), Some(std::sync::Arc::clone(&routing)));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let snapshot = receiver.borrow_and_update().clone();
            if snapshot.value.request_id == 1 && matches!(snapshot.value.view, LimitsView::Loading)
            {
                return;
            }
            receiver.changed().await.expect("limits watcher stays open");
        }
    })
    .await
    .expect("loading limits published");
    server.wait_for_requests(1).await;

    controller.open(token.clone(), Some(std::sync::Arc::clone(&routing)));
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert_eq!(server.requests().len(), 1, "duplicate open shares the read");

    first_gate.notify_one();
    server.wait_for_served(1).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let snapshot = receiver.borrow_and_update().clone();
            if snapshot.value.request_id == 1
                && matches!(snapshot.value.view, LimitsView::Available { .. })
            {
                let LimitsView::Available { windows } = snapshot.value.view else {
                    unreachable!();
                };
                assert_eq!(
                    windows
                        .iter()
                        .map(|window| window.name.as_str())
                        .collect::<Vec<_>>(),
                    ["rolling", "weekly", "monthly"]
                );
                assert_eq!(windows[0].used_percent, Some(30));
                assert_eq!(windows[0].remaining_percent, Some(70));
                assert_eq!(windows[0].status, LimitStatus::Ok);
                assert_eq!(windows[1].remaining_percent, Some(0));
                assert_eq!(windows[1].status, LimitStatus::RateLimited);
                assert_eq!(windows[2].remaining_percent, Some(50));
                assert_eq!(windows[2].reset_at, None);
                return;
            }
            receiver.changed().await.expect("limits watcher stays open");
        }
    })
    .await
    .expect("supported windows published");

    let second = LimitsToken {
        epoch: 1,
        request_id: 2,
        route: Route::OpencodeGo,
        auth_generation: 0,
    };
    controller.open(second, Some(std::sync::Arc::clone(&routing)));
    server.wait_for_requests(2).await;
    controller.close(2);
    second_gate.notify_one();
    server.wait_for_served(2).await;
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(
        !matches!(
            &receiver.borrow().value,
            value if value.request_id == 2 && matches!(value.view, LimitsView::Available { .. })
        ),
        "a response for a closed panel must not be published"
    );
    controller.shutdown();
}

#[tokio::test]
async fn metrics_limits_timeout_is_bounded_and_reports_failure() {
    use dx_openai::test_support::{FakeServer, Reply};
    use tokio::sync::Notify;

    let gate = std::sync::Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        Reply::json(r#"{"usage":{"rolling":{"status":"ok","percent":10}}}"#)
            .with_gate(std::sync::Arc::clone(&gate)),
    ])
    .await;
    let routing = std::sync::Arc::new(RoutingProvider::for_loopback_opencode_go(
        server.base_url(),
        "test-key",
    ));
    let watches = std::sync::Arc::new(WatchHub::new(1));
    let mut receiver = watches.subscribe_limits();
    let controller = LimitsController {
        state: std::sync::Arc::default(),
        sink: LimitsSink(std::sync::Arc::clone(&watches)),
        timeout: Duration::from_millis(50),
    };
    controller.open(
        LimitsToken {
            epoch: 1,
            request_id: 1,
            route: Route::OpencodeGo,
            auth_generation: 0,
        },
        Some(routing),
    );
    server.wait_for_requests(1).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let snapshot = receiver.borrow_and_update().clone();
            if let LimitsView::Failed { message } = &snapshot.value.view {
                assert!(message.contains("timed out"), "{message}");
                return;
            }
            receiver.changed().await.expect("limits watcher stays open");
        }
    })
    .await
    .expect("timeout failure published");
    gate.notify_one();
    server.wait_for_served(1).await;
    controller.shutdown();
}

#[tokio::test]
async fn metrics_limits_redacts_failures_and_isolates_account_cooldowns() {
    use dx_openai::test_support::{FakeServer, Reply};

    let server = FakeServer::start(vec![
        Reply::status(401, r#"{"error":{"message":"RAW-BODY-CANARY-401"}}"#),
        Reply::status(429, r#"{"error":{"message":"RAW-BODY-CANARY-429"}}"#)
            .with_header("Retry-After", "60"),
        Reply::json(r#"{"usage":{"rolling":{"status":"ok","percent":20}}}"#),
    ])
    .await;
    let routing = |key| {
        Arc::new(RoutingProvider::for_loopback_opencode_go(
            server.base_url(),
            key,
        ))
    };
    let watches = Arc::new(WatchHub::new(1));
    let mut receiver = watches.subscribe_limits();
    let controller = LimitsController::new(watches);
    let mut token = LimitsToken {
        epoch: 1,
        request_id: 0,
        route: Route::OpencodeGo,
        auth_generation: 1,
    };
    for diagnostic in ["rejected the credential", "retry after", "retry after"] {
        token.request_id += 1;
        controller.open(token.clone(), Some(routing("test-key")));
        let failed = tokio::time::timeout(
            Duration::from_secs(5),
            receiver.wait_for(|snapshot| {
                snapshot.value.request_id == token.request_id
                    && matches!(snapshot.value.view, LimitsView::Failed { .. })
            }),
        )
        .await
        .expect("limits failure")
        .expect("watch stays open");
        let LimitsView::Failed { message } = &failed.value.view else {
            unreachable!()
        };
        assert!(message.contains(diagnostic), "{message}");
        assert!(!message.contains("CANARY"));
    }
    assert_eq!(server.requests().len(), 2, "cooldown suppresses a read");
    controller.invalidate(AUTH_CHANGED_REASON, token.route);
    token.auth_generation += 1;
    token.request_id += 1;
    controller.open(token.clone(), Some(routing("replacement-key")));
    tokio::time::timeout(
        Duration::from_secs(5),
        receiver.wait_for(|snapshot| {
            snapshot.value.request_id == token.request_id
                && matches!(snapshot.value.view, LimitsView::Available { .. })
        }),
    )
    .await
    .expect("new account can read limits")
    .expect("watch stays open");
    let requests = server.requests();
    assert_eq!(
        requests[2].authorization.as_deref(),
        Some("Bearer replacement-key")
    );
    assert_eq!(requests[2].method, "GET");
    assert_eq!(requests[2].path, "/v1/usage");
    assert!(
        requests[2]
            .header("user-agent")
            .is_some_and(|value| value.starts_with("dx/"))
    );
    controller.shutdown();
}

#[tokio::test]
async fn metrics_limits_stale_completion_cannot_acquire_a_new_epoch() {
    let watches = Arc::new(WatchHub::new(1));
    let mut receiver = watches.subscribe_limits();
    let controller = LimitsController::new(Arc::clone(&watches));
    let token = LimitsToken {
        epoch: 1,
        request_id: 1,
        route: Route::OpencodeGo,
        auth_generation: 1,
    };
    controller.open(token.clone(), None);
    receiver.borrow_and_update();
    watches.set_epoch(2);
    finish(
        &controller.state,
        &controller.sink,
        &token,
        FetchOutcome::TimedOut,
        LIMITS_TIMEOUT,
    );
    assert!(
        !receiver.has_changed().unwrap(),
        "old read replaced the new epoch: {:?}",
        receiver.borrow()
    );
    controller.shutdown();
}

#[cfg(test)]
mod litellm_tests {
    use super::litellm_budget_window;
    use crate::runtime::subscriptions::{LimitStatus, LimitUnit, LimitWindow, LimitsView};
    use dx_litellm::KeyInfo;

    fn info(spend: Option<&str>, max_budget: Option<&str>) -> KeyInfo {
        KeyInfo {
            spend: spend.map(str::to_owned),
            max_budget: max_budget.map(str::to_owned),
            budget_reset_at: Some(1_750_000_000),
        }
    }

    #[test]
    fn a_capped_budget_renders_a_partially_filled_usd_bar() {
        let window = litellm_budget_window(info(Some("2.5"), Some("10")), 7);

        assert_eq!(
            window,
            LimitWindow {
                name: "Budget".to_owned(),
                unit: LimitUnit::Usd,
                used_percent: Some(25),
                remaining_percent: Some(75),
                amount_used: Some("2.5".to_owned()),
                amount_limit: Some("10".to_owned()),
                status: LimitStatus::Ok,
                reset_at: Some(1_750_000_000),
                fetched_at: 7,
            }
        );
    }

    #[test]
    fn spend_over_budget_clamps_the_bar_at_full_and_rate_limited() {
        let window = litellm_budget_window(info(Some("12.5"), Some("10")), 7);

        assert_eq!(window.used_percent, Some(100));
        assert_eq!(window.remaining_percent, Some(0));
        assert_eq!(window.status, LimitStatus::RateLimited);
        assert_eq!(window.amount_used.as_deref(), Some("12.5"));
        assert_eq!(window.amount_limit.as_deref(), Some("10"));
    }

    #[test]
    fn a_near_budget_spend_rounds_the_bar_but_stays_ok() {
        let window = litellm_budget_window(info(Some("99.5"), Some("100")), 7);

        assert_eq!(window.used_percent, Some(100));
        assert_eq!(window.remaining_percent, Some(0));
        assert_eq!(window.status, LimitStatus::Ok);
        assert_eq!(window.amount_used.as_deref(), Some("99.5"));
        assert_eq!(window.amount_limit.as_deref(), Some("100"));
    }

    #[test]
    fn exactly_spending_the_budget_is_rate_limited() {
        let window = litellm_budget_window(info(Some("100"), Some("100")), 7);

        assert_eq!(window.used_percent, Some(100));
        assert_eq!(window.status, LimitStatus::RateLimited);
    }

    #[test]
    fn a_null_or_zero_max_budget_renders_uncapped_with_spend_only() {
        for max_budget in [None, Some("0"), Some("0.0")] {
            let window = litellm_budget_window(info(Some("1.25"), max_budget), 7);

            assert_eq!(window.name, "Budget");
            assert_eq!(window.unit, LimitUnit::Usd);
            assert_eq!(window.used_percent, None, "{max_budget:?}");
            assert_eq!(window.remaining_percent, None, "{max_budget:?}");
            assert_eq!(window.amount_used.as_deref(), Some("1.25"));
            assert_eq!(window.amount_limit, None, "{max_budget:?}");
            assert_eq!(window.status, LimitStatus::Ok);
            assert_eq!(window.reset_at, Some(1_750_000_000));
        }
    }

    #[test]
    fn missing_spend_keeps_the_budget_text_without_a_bar() {
        let window = litellm_budget_window(info(None, Some("10")), 7);

        assert_eq!(window.used_percent, None);
        assert_eq!(window.remaining_percent, None);
        assert_eq!(window.amount_used, None);
        assert_eq!(window.amount_limit.as_deref(), Some("10"));
    }

    #[test]
    fn a_key_info_failure_uses_the_fixed_usage_limits_message() {
        let (view, _) = super::failed_view(
            crate::providers::Route::Litellm,
            dx_core::error::ProviderError::Upstream {
                status: 500,
                message: "LiteLLM key info request failed".to_owned(),
                retry_after_ms: None,
            },
        );

        match view {
            LimitsView::Failed { message } => {
                assert_eq!(message, "LiteLLM usage limits request failed (HTTP 500)");
            }
            other => panic!("unexpected view: {other:?}"),
        }
    }
}
