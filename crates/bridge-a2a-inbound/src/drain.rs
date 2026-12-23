//! Graceful admission drain gate for `a2a-bridge serve`.
//!
//! Coordinates `POST /admin/drain` (rejecting new work with HTTP 503 while letting in-flight work
//! finish) with clean server shutdown. Uses `Ordering::SeqCst` around `active_admissions` and
//! `draining` so an admission check can never slip past `begin_drain()` unobserved.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Process-local admission gate shared between `InboundServer` handlers and `serve`'s graceful
/// shutdown future.
pub struct DrainController {
    draining: AtomicBool,
    exit_when_drained: AtomicBool,
    watcher_started: AtomicBool,
    active_admissions: AtomicUsize,
    shutdown: CancellationToken,
    idle_notify: Notify,
}

impl Default for DrainController {
    fn default() -> Self {
        Self::new()
    }
}

impl DrainController {
    pub fn new() -> Self {
        Self {
            draining: AtomicBool::new(false),
            exit_when_drained: AtomicBool::new(false),
            watcher_started: AtomicBool::new(false),
            active_admissions: AtomicUsize::new(0),
            shutdown: CancellationToken::new(),
            idle_notify: Notify::new(),
        }
    }

    /// Attempt to admit a new piece of work (unary/streaming turn, batch, or compaction).
    ///
    /// Increments `active_admissions` BEFORE checking `draining` (both `SeqCst`) so any concurrent
    /// `begin_drain()` either sees this admission in `active_admissions` or this caller sees
    /// `draining == true` and rolls back immediately.
    pub fn try_admit(self: &Arc<Self>) -> Option<AdmissionGuard> {
        self.active_admissions.fetch_add(1, Ordering::SeqCst);
        if self.draining.load(Ordering::SeqCst) {
            let prev = self.active_admissions.fetch_sub(1, Ordering::SeqCst);
            if prev == 1 {
                self.idle_notify.notify_waiters();
            }
            return None;
        }
        Some(AdmissionGuard {
            controller: Arc::clone(self),
        })
    }

    /// Enter draining mode. Once draining is set, new `try_admit()` calls return `None`.
    /// Setting `exit_when_drained = true` is sticky (cannot be cleared back to `false`).
    pub fn begin_drain(&self, exit_when_drained: bool) {
        self.draining.store(true, Ordering::SeqCst);
        if exit_when_drained {
            self.exit_when_drained.store(true, Ordering::SeqCst);
        }
        self.idle_notify.notify_waiters();
    }

    /// Atomically claim the single drain-watcher slot for firing `shutdown` once drained.
    pub fn try_claim_watcher(&self) -> bool {
        !self.watcher_started.swap(true, Ordering::SeqCst)
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    pub fn exit_when_drained(&self) -> bool {
        self.exit_when_drained.load(Ordering::SeqCst)
    }

    pub fn active_admissions(&self) -> usize {
        self.active_admissions.load(Ordering::SeqCst)
    }

    /// Cancellation token fired once `exit_when_drained` is set and all active work has drained.
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// Trigger graceful shutdown (idempotent).
    pub fn trigger_shutdown(&self) {
        self.shutdown.cancel();
    }

    /// Notified whenever `active_admissions` drops to 0 or `begin_drain()` is called.
    pub fn idle_notify(&self) -> &Notify {
        &self.idle_notify
    }
}

/// RAII token representing one admitted turn, stream, batch, or compaction. Dropping it decrements
/// `active_admissions` and wakes any drain watcher when the count reaches zero.
pub struct AdmissionGuard {
    controller: Arc<DrainController>,
}

impl AdmissionGuard {
    /// Mint a linked guard for a spawned task that outlives the HTTP handler (e.g. an SSE producer
    /// or detached compaction task) after admission has already been granted.
    pub fn child(&self) -> Self {
        self.controller
            .active_admissions
            .fetch_add(1, Ordering::SeqCst);
        Self {
            controller: Arc::clone(&self.controller),
        }
    }
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        let prev = self
            .controller
            .active_admissions
            .fetch_sub(1, Ordering::SeqCst);
        if prev == 1 {
            self.controller.idle_notify.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_guard_tracks_parent_and_child_and_blocks_after_drain() {
        let ctrl = Arc::new(DrainController::new());
        assert!(!ctrl.is_draining());
        assert_eq!(ctrl.active_admissions(), 0);

        let g1 = ctrl.try_admit().expect("admitted before drain");
        assert_eq!(ctrl.active_admissions(), 1);
        let g2 = g1.child();
        assert_eq!(ctrl.active_admissions(), 2);

        ctrl.begin_drain(false);
        assert!(ctrl.is_draining());
        assert!(!ctrl.exit_when_drained());
        assert!(ctrl.try_admit().is_none(), "draining must reject new work");
        assert_eq!(
            ctrl.active_admissions(),
            2,
            "rejected admission must roll back count"
        );

        drop(g1);
        assert_eq!(ctrl.active_admissions(), 1);
        drop(g2);
        assert_eq!(ctrl.active_admissions(), 0);

        // Sticky exit_when_drained transition.
        ctrl.begin_drain(true);
        assert!(ctrl.exit_when_drained());
        ctrl.begin_drain(false);
        assert!(ctrl.exit_when_drained());
    }
}
