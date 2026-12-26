//! Per-connection admission control for one MCP server generation.
//!
//! A stop closes admission immediately, so no handle can start a new call
//! while the admitted calls are still finishing. Every clone of a server's
//! [`McpTool`](crate::McpTool) shares one generation's [`Admission`], and a
//! resumed connection gets a fresh, open admission.

use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::watch;

/// The admission state for one server connection generation.
///
/// Cloning shares the same gate. Once closed, it never reopens; a resumed
/// connection gets a new generation with its own gate.
#[derive(Clone)]
pub struct Admission {
    inner: Arc<Inner>,
}

struct Inner {
    state: Mutex<State>,
    /// Number of active permits, mirrored in a watch channel so `drained`
    /// waits for the zero predicate without polling or holding the lock.
    active: watch::Sender<usize>,
}

struct State {
    open: bool,
    active: usize,
}

/// Permission to run one call against the connection.
///
/// The permit holds a shared reference to its generation's counter and
/// releases its slot when dropped, including when a call returns early,
/// times out, fails, or has its future dropped.
pub struct Permit {
    inner: Arc<Inner>,
}

impl Default for Admission {
    fn default() -> Self {
        Self::new()
    }
}

impl Admission {
    /// Create an open generation.
    pub fn new() -> Self {
        let (active, _) = watch::channel(0);
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    open: true,
                    active: 0,
                }),
                active,
            }),
        }
    }

    /// Admit one call, or return `None` when this generation is closed.
    ///
    /// Checking the open flag and incrementing the active count happen under
    /// one short synchronous lock, so a close cannot interleave between them.
    pub fn try_enter(&self) -> Option<Permit> {
        let mut state = self.lock();
        if !state.open {
            return None;
        }

        state.active += 1;
        self.inner.active.send_replace(state.active);

        Some(Permit {
            inner: Arc::clone(&self.inner),
        })
    }

    /// Stop admitting new calls. Admitted calls keep their permits.
    pub fn close(&self) {
        let mut state = self.lock();
        state.open = false;
    }

    /// Wait until every admitted call has released its permit.
    ///
    /// The watch channel mirrors the active count; subscribing before reading
    /// the predicate means a release racing with this wait cannot be missed.
    pub async fn drained(&self) {
        let mut active = self.inner.active.subscribe();

        loop {
            if *active.borrow_and_update() == 0 {
                return;
            }

            if active.changed().await.is_err() {
                return;
            }
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.lock().open
    }

    /// The number of calls currently holding an admission permit.
    pub fn active(&self) -> usize {
        self.lock().active
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        debug_assert!(state.active > 0);
        state.active -= 1;
        self.inner.active.send_replace(state.active);
    }
}

#[cfg(test)]
mod tests {
    use super::Admission;

    #[tokio::test]
    async fn admission_gate_bounds_active_calls_and_closes_irreversibly() {
        let gate = Admission::new();
        let first = gate.try_enter().expect("an open gate admits a call");

        assert!(gate.is_open());

        let drain = {
            let gate = gate.clone();
            tokio::spawn(async move { gate.drained().await })
        };

        tokio::task::yield_now().await;
        assert!(!drain.is_finished(), "draining waits for the held permit");

        gate.close();
        assert!(gate.try_enter().is_none());
        assert!(!drain.is_finished(), "closing does not release a permit");

        drop(first);
        tokio::time::timeout(std::time::Duration::from_secs(1), drain)
            .await
            .expect("the last permit releases the drain")
            .expect("the drain task joins");

        assert!(gate.try_enter().is_none(), "a closed gate never reopens");
        assert!(!gate.is_open());
        gate.drained().await;
    }
}
