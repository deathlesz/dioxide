//! Retry policy shared by every provider pump.

use std::time::Duration;

use dx_core::error::{ProviderError, ProviderFailure};
use dx_core::provider::ProviderEvent;
use tokio::sync::mpsc;

use crate::wire::WireHooks;

/// Requests one chat completion may send, including the first one.
pub const MAX_ATTEMPTS: u32 = 5;

/// Longest single wait a retry will sit out.
///
/// A provider asking for more than this is telling the caller to come back
/// later, so reporting the error is more useful than holding the turn open.
pub const MAX_RETRY_WAIT: Duration = Duration::from_secs(120);

/// First fallback backoff when a retryable failure names no usable wait.
pub const BASE_BACKOFF: Duration = Duration::from_millis(500);

/// Ceiling on fallback exponential backoff.
pub const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// The retry limits one provider client applies.
///
/// Production uses [`RetryPolicy::default`]. Tests can shrink the schedule so
/// loopback retries run immediately without waiting out a real backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Attempts including the first one.
    pub max_attempts: u32,
    /// Longest wait a retry will sit out, including a provider `Retry-After`.
    pub max_retry_wait: Duration,
    /// First exponential backoff when no wait was named.
    pub base_backoff: Duration,
    /// Ceiling on the exponential backoff before jitter.
    pub max_backoff: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: MAX_ATTEMPTS,
            max_retry_wait: MAX_RETRY_WAIT,
            base_backoff: BASE_BACKOFF,
            max_backoff: MAX_BACKOFF,
        }
    }
}

/// Where a request failed, which decides which failures can be retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryStage {
    /// An HTTP rejection arrived before the response stream was accepted.
    Rejected,
    /// Response headers arrived but the stream failed before completion.
    MidStream,
}

/// Whether a status is a transient upstream failure worth retrying.
///
/// `500` is included because providers commonly surface transient internal
/// errors through it, but a retry can duplicate generation and billing when the
/// provider failed after it had already started generating.
pub fn retryable_status(status: u16) -> bool {
    matches!(status, 500 | 502 | 503 | 504 | 529)
}

/// Decide how long to wait before another attempt, using fresh jitter.
///
/// `attempt` is the number of attempts already made, so the first rejection
/// arrives as `1`.
pub fn retry_delay_for(
    error: &ProviderError,
    attempt: u32,
    hooks: WireHooks,
    stage: RetryStage,
    policy: RetryPolicy,
) -> Option<Duration> {
    retry_delay_with(error, attempt, hooks, stage, policy, random_jitter())
}

/// Decide how long to wait before another attempt with an explicit jitter
/// sample in `[0, 1)`, so tests can reproduce a delay exactly.
pub fn retry_delay_with(
    error: &ProviderError,
    attempt: u32,
    hooks: WireHooks,
    stage: RetryStage,
    policy: RetryPolicy,
    jitter: f64,
) -> Option<Duration> {
    if attempt >= policy.max_attempts {
        return None;
    }

    let unclassified = error.unclassified();

    // A provider-specific refusal class carries its own retry decision. The
    // OpenRouter in-flight budget is classified QuotaExhausted for diagnostics
    // but is transient, so it is handled before the non-transient gate.
    if matches!(unclassified, ProviderError::PaymentRequired { .. }) {
        let retry_after_ms = hooks.retry_wait?(error)?;

        return wait_within(Duration::from_millis(retry_after_ms), policy);
    }

    if error.category().is_some_and(non_transient) {
        return None;
    }

    match unclassified {
        ProviderError::RateLimited { retry_after_ms, .. } => {
            provider_or_backoff(*retry_after_ms, attempt, policy, jitter)
        }
        ProviderError::Upstream {
            status,
            retry_after_ms,
            ..
        } if retryable_status(*status) => {
            provider_or_backoff(*retry_after_ms, attempt, policy, jitter)
        }
        ProviderError::Transport(_) | ProviderError::IncompleteStream(_)
            if stage == RetryStage::MidStream =>
        {
            Some(backoff_delay(attempt, policy, jitter))
        }
        ProviderError::StreamFailure { kind, .. }
            if stage == RetryStage::MidStream && transient_stream_failure(kind) =>
        {
            Some(backoff_delay(attempt, policy, jitter))
        }
        _ => hooks
            .retry_wait
            .and_then(|hook| hook(error))
            .and_then(|retry_after_ms| wait_within(Duration::from_millis(retry_after_ms), policy)),
    }
}

/// Categories that describe a permanent refusal waiting cannot clear.
fn non_transient(category: ProviderFailure) -> bool {
    matches!(
        category,
        ProviderFailure::QuotaExhausted
            | ProviderFailure::CreditsExhausted
            | ProviderFailure::PolicyBlocked
    )
}

/// Remote stream failures that a fresh request can reasonably clear.
fn transient_stream_failure(kind: &str) -> bool {
    matches!(kind, "rate_limited" | "server_error" | "generation_failed")
}

fn provider_or_backoff(
    retry_after_ms: Option<u64>,
    attempt: u32,
    policy: RetryPolicy,
    jitter: f64,
) -> Option<Duration> {
    match retry_after_ms {
        Some(retry_after_ms) => wait_within(Duration::from_millis(retry_after_ms), policy),
        None => Some(backoff_delay(attempt, policy, jitter)),
    }
}

fn wait_within(delay: Duration, policy: RetryPolicy) -> Option<Duration> {
    (delay <= policy.max_retry_wait).then_some(delay)
}

/// Bounded exponential backoff with equal jitter.
///
/// The base doubles per failed attempt up to `max_backoff`, split into a fixed
/// half plus up to the other half scaled by `jitter`. The result never drops to
/// zero, so parallel callers receiving the same rejection do not retry in lock
/// step, and it stays inside the configured wait cap.
pub fn backoff_delay(attempt: u32, policy: RetryPolicy, jitter: f64) -> Duration {
    let ceiling = policy
        .base_backoff
        .saturating_mul(1_u32 << attempt.saturating_sub(1).min(16))
        .min(policy.max_backoff)
        .min(policy.max_retry_wait);
    let half = ceiling / 2;
    let spread = Duration::from_millis((half.as_millis() as f64 * jitter.clamp(0.0, 1.0)) as u64);

    (half + spread).min(ceiling)
}

/// A jitter sample in `[0, 1)` without taking a dependency on a random crate.
fn random_jitter() -> f64 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(NEXT.fetch_add(1, Ordering::Relaxed));

    (hasher.finish() >> 11) as f64 / (1_u64 << 53) as f64
}

/// One line naming the failure, the attempt, and the wait.
pub fn retry_warning(
    error: &ProviderError,
    attempt: u32,
    delay: Duration,
    policy: RetryPolicy,
) -> String {
    let reason = match error.unclassified() {
        ProviderError::RateLimited { .. } => "rate limited by the provider".to_owned(),
        ProviderError::PaymentRequired { .. } => {
            "the provider's in-flight payment budget is exhausted".to_owned()
        }
        ProviderError::Upstream { status, .. } => format!("the provider returned HTTP {status}"),
        ProviderError::Transport(_)
        | ProviderError::IncompleteStream(_)
        | ProviderError::StreamFailure { .. } => "the provider stream failed".to_owned(),
        _ => "the provider rejected the request".to_owned(),
    };

    format!(
        "{reason}; retry {attempt}/{max} in {}",
        describe(delay),
        max = policy.max_attempts
    )
}

/// Wait out one retry delay, or give up as soon as the consumer is gone.
pub async fn wait_for_retry(
    sender: &mpsc::Sender<Result<ProviderEvent, ProviderError>>,
    delay: Duration,
) -> Result<(), ProviderError> {
    tokio::select! {
        () = sender.closed() => Err(ProviderError::Cancelled),
        () = tokio::time::sleep(delay) => Ok(()),
    }
}

fn describe(delay: Duration) -> String {
    if delay.subsec_millis() == 0 {
        format!("{}s", delay.as_secs())
    } else {
        format!("{}ms", delay.as_millis())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dx_core::error::{ProviderError, ProviderFailure};

    use super::{
        MAX_ATTEMPTS, MAX_RETRY_WAIT, RetryPolicy, RetryStage, backoff_delay, retry_delay_with,
    };
    use crate::wire::WireHooks;

    fn rate_limited(retry_after_ms: Option<u64>) -> ProviderError {
        ProviderError::RateLimited {
            message: "slow down".to_owned(),
            retry_after_ms,
        }
    }

    fn upstream(status: u16, retry_after_ms: Option<u64>) -> ProviderError {
        ProviderError::Upstream {
            status,
            message: "busy".to_owned(),
            retry_after_ms,
        }
    }

    fn delay(
        error: &ProviderError,
        attempt: u32,
        stage: RetryStage,
        jitter: f64,
    ) -> Option<Duration> {
        retry_delay_with(
            error,
            attempt,
            WireHooks::default(),
            stage,
            RetryPolicy::default(),
            jitter,
        )
    }

    #[test]
    fn retry_waits_are_decided_by_class_stage_and_header() {
        type Case = (
            ProviderError,
            u32,
            RetryStage,
            Option<Duration>,
            &'static str,
        );

        let cases: Vec<Case> = vec![
            (
                rate_limited(Some(1_000)),
                1,
                RetryStage::Rejected,
                Some(Duration::from_secs(1)),
                "a 429 with a header waits",
            ),
            (
                rate_limited(Some(120_000)),
                1,
                RetryStage::Rejected,
                Some(MAX_RETRY_WAIT),
                "a 120-second wait is still within the cap",
            ),
            (
                rate_limited(Some(121_000)),
                1,
                RetryStage::Rejected,
                None,
                "an over-cap wait is reported instead of retried",
            ),
            (
                rate_limited(Some(u64::MAX)),
                1,
                RetryStage::Rejected,
                None,
                "a saturated wait is rejected",
            ),
            (
                rate_limited(None),
                1,
                RetryStage::Rejected,
                Some(Duration::from_millis(250)),
                "a 429 without a header falls back to backoff",
            ),
            (
                rate_limited(Some(1_000)),
                MAX_ATTEMPTS,
                RetryStage::Rejected,
                None,
                "the attempt budget has run out",
            ),
            (
                rate_limited(None).classified(Some(ProviderFailure::QuotaExhausted)),
                1,
                RetryStage::Rejected,
                None,
                "a quota refusal is never retried",
            ),
            (
                rate_limited(None).classified(Some(ProviderFailure::PolicyBlocked)),
                1,
                RetryStage::Rejected,
                None,
                "a policy refusal is never retried",
            ),
            (
                upstream(500, Some(1_000)),
                1,
                RetryStage::Rejected,
                Some(Duration::from_secs(1)),
                "a transient 500 honors its header",
            ),
            (
                upstream(502, None),
                1,
                RetryStage::Rejected,
                Some(Duration::from_millis(250)),
                "a transient 502 falls back to backoff",
            ),
            (
                upstream(503, Some(1_000)),
                1,
                RetryStage::Rejected,
                Some(Duration::from_secs(1)),
                "a transient 503 honors its header",
            ),
            (
                upstream(504, None),
                1,
                RetryStage::Rejected,
                Some(Duration::from_millis(250)),
                "a transient 504 falls back to backoff",
            ),
            (
                upstream(529, None),
                1,
                RetryStage::Rejected,
                Some(Duration::from_millis(250)),
                "a transient 529 falls back to backoff",
            ),
            (
                upstream(501, Some(1_000)),
                1,
                RetryStage::Rejected,
                None,
                "a non-transient 5xx is not retried",
            ),
            (
                ProviderError::Auth("bad key".to_owned()),
                1,
                RetryStage::Rejected,
                None,
                "a rejected credential is not retried",
            ),
            (
                ProviderError::Transport("reset".to_owned()),
                1,
                RetryStage::Rejected,
                None,
                "a pre-stream transport failure is not retried",
            ),
            (
                ProviderError::Transport("reset".to_owned()),
                1,
                RetryStage::MidStream,
                Some(Duration::from_millis(250)),
                "a mid-stream transport failure is retried",
            ),
            (
                ProviderError::IncompleteStream("end".to_owned()),
                1,
                RetryStage::MidStream,
                Some(Duration::from_millis(250)),
                "a mid-stream incomplete response is retried",
            ),
            (
                ProviderError::MalformedStream("bad".to_owned()),
                1,
                RetryStage::MidStream,
                None,
                "a malformed stream is not retried",
            ),
            (
                ProviderError::StreamFailure {
                    kind: "server_error",
                    message: "provider failed",
                },
                1,
                RetryStage::MidStream,
                Some(Duration::from_millis(250)),
                "a transient remote stream failure is retried",
            ),
            (
                ProviderError::StreamFailure {
                    kind: "rate_limited",
                    message: "slow down",
                },
                1,
                RetryStage::MidStream,
                Some(Duration::from_millis(250)),
                "a mid-stream rate limit is retried",
            ),
            (
                ProviderError::StreamFailure {
                    kind: "content_filter",
                    message: "blocked",
                },
                1,
                RetryStage::MidStream,
                None,
                "a non-transient remote stream failure is not retried",
            ),
            (
                ProviderError::PaymentRequired {
                    message: "no budget".to_owned(),
                    retry_after_ms: Some(1_000),
                    limit_source: Some("a_provider_limit".to_owned()),
                },
                1,
                RetryStage::Rejected,
                None,
                "a payment refusal is only retried when the provider's hook says so",
            ),
        ];

        for (error, attempt, stage, expected, label) in cases {
            assert_eq!(
                delay(&error, attempt, stage, 0.0),
                expected,
                "{label}: {error:?}"
            );
        }

        assert_eq!(MAX_RETRY_WAIT, Duration::from_secs(120));
    }

    #[test]
    fn a_route_hook_can_retry_its_own_transient_refusal() {
        fn retry_wait(error: &ProviderError) -> Option<u64> {
            match error.unclassified() {
                ProviderError::PaymentRequired {
                    retry_after_ms,
                    limit_source,
                    ..
                } if limit_source.as_deref() == Some("openrouter_in_flight_budget") => {
                    *retry_after_ms
                }
                _ => None,
            }
        }

        let hooks = WireHooks {
            retry_wait: Some(retry_wait),
            ..WireHooks::default()
        };
        let in_flight = ProviderError::PaymentRequired {
            message: "busy".to_owned(),
            retry_after_ms: Some(2_000),
            limit_source: Some("openrouter_in_flight_budget".to_owned()),
        }
        .classified(Some(ProviderFailure::QuotaExhausted));

        assert_eq!(
            retry_delay_with(
                &in_flight,
                1,
                hooks,
                RetryStage::Rejected,
                RetryPolicy::default(),
                0.0,
            ),
            Some(Duration::from_secs(2))
        );
    }

    #[test]
    fn fallback_backoff_is_exponential_bounded_and_jittered() {
        let policy = RetryPolicy::default();

        assert_eq!(backoff_delay(1, policy, 0.0), Duration::from_millis(250));
        assert_eq!(backoff_delay(1, policy, 0.5), Duration::from_millis(375));
        assert_eq!(backoff_delay(1, policy, 1.0), Duration::from_millis(500));
        assert_eq!(backoff_delay(2, policy, 0.0), Duration::from_millis(500));
        assert_eq!(backoff_delay(3, policy, 0.0), Duration::from_millis(1_000));
        assert_eq!(backoff_delay(4, policy, 0.0), Duration::from_millis(2_000));
        assert_eq!(
            backoff_delay(20, policy, 0.0),
            Duration::from_millis(15_000)
        );
        assert_eq!(backoff_delay(20, policy, 1.0), Duration::from_secs(30));
        assert!(backoff_delay(20, policy, 1.0) <= policy.max_backoff);
    }
}
