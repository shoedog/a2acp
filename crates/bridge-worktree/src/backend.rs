use crate::custody::{
    probe_custody_record_presence, probe_custody_record_state, CustodyRecordPresenceV1,
    PreservationReasonV1, WorktreeCustodyStateKindV1,
};
use crate::custody_writer::{
    observed_identity, planned_identity, CustodyWriteRefusalV1, DeletionAuthorizationV1,
    MaterializedIdentitiesV1, PreservationOutcomeV1, RemovalRecordV1, WorktreeCustodianV1,
};
use crate::provider::{CustodyAddOutcomeV1, CustodyAddTargetV1, WorktreeProvider};
use crate::provider_path::{
    resolve_worktree, sidecar_path, validate_bound_worktree, write_sidecar, ResolvedWorktree,
    WorktreeConfig, WorktreeSidecar,
};
use bridge_core::diagnostics::{DiagnosticCode, DiagnosticFailureClass, DiagnosticRedactor};
use bridge_core::domain::{Part, SessionSpec};
use bridge_core::error::BridgeError;
use bridge_core::execution_policy::{BoundSessionSpecV1, BoundedCauseV1, FrozenCheckoutEffectV1};
use bridge_core::fs_custody::{
    open_options_create_new_owner_private, pinned_root_unchanged, CustodyPublicationV1,
    PinnedDirectoryV1, RegularChildRefV1,
};
use bridge_core::ids::SessionId;
use bridge_core::orch::{AgentSessionCaps, ReconcileOutcome};
use bridge_core::permission::TurnMeta;
use bridge_core::ports::{
    AgentBackend, BackendCleanupDispositionV1, BackendObservers, BackendResourceFlightV1,
    BackendStream, CheckoutPreservationReasonV1, CheckoutPreservationV1, CheckoutSettlementV1,
    DiagnosticObserver, RichEventSink, WorkflowCheckoutOutcomeV1,
};
use bridge_core::preparation_flight::{
    BoundedPreparationTransferReasonV1, PreparationClockV1, PreparationFlightIdV1,
    PreparationFlightStateV1,
};
use bridge_core::resource_flight::BoundedRecoveryReasonV1;
use bridge_core::retained_resource_flight::CleanupDeadlineTransferV1;
use bridge_core::terminal_evidence::{AcpChildLiveness, EvidenceCapability};
use bridge_core::SessionCwd;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{oneshot, watch, Mutex, Notify};

const FAILED_CONFIGURE_RETRY_INITIAL: Duration = Duration::from_secs(1);
const FAILED_CONFIGURE_RETRY_MAX: Duration = Duration::from_secs(30);
const MAX_WORKTREE_CONFIGURES_IN_FLIGHT: u64 = 64;
const PREPARATION_FLIGHT_RECORD_SUFFIX: &str = ".preparation-flight.v1.json";
const PREPARATION_FLIGHT_RECORD_SCHEMA_V1: u16 = 1;
const PREPARATION_CALLER_PRESENT: u8 = 0;
const PREPARATION_CALLER_DEPARTED: u8 = 1;
const PREPARATION_CALLER_COMMITTED: u8 = 2;
const PREPARATION_ACTION_BOUND_MS: u64 = 30_000;
const PREPARATION_CONTROL_BOUND_MS: u64 = 31_000;

mod agent_backend_impl;
mod preparation_flight;
mod removal;

pub use preparation_flight::WorktreeIdentity;
use preparation_flight::*;
use removal::*;

pub struct WorktreeBackend {
    inner: Arc<dyn AgentBackend>,
    provider: Arc<dyn WorktreeProvider>,
    cfg: WorktreeConfig,
    allowed_root: Option<SessionCwd>,
    identity: WorktreeIdentity,
    map: Arc<Mutex<HashMap<String, WtState>>>,
    /// Claimed flights outlive an observing configure future. A normal terminal publication
    /// releases an entry; a terminal-publication debt remains joinable until cleanup or retirement
    /// reports it.
    preparation_flights: Arc<StdMutex<HashMap<String, Arc<ActivePreparationFlightV1>>>>,
    /// A pre-effect transfer moves the exact active owner here. T3 inventories/recovers these
    /// handles; this slice deliberately supplies no production consumer.
    preparation_recovery_flights:
        Arc<StdMutex<HashMap<String, Arc<TransferredPreparationFlightV1>>>>,
    preparation_control_root: Arc<PreparationControlRootV1>,
    #[cfg(test)]
    preparation_test_hooks: Arc<PreparationFlightTestHooks>,
    #[cfg(test)]
    preparation_test_bound: Arc<StdMutex<Option<PreparationBoundV1>>>,
    cleanup_cells: Arc<StdMutex<HashMap<String, Arc<CleanupCell>>>>,
    sealed: Arc<AtomicBool>,
    configure_inflight: AtomicU64,
    configure_settled: Notify,
    next_claim: AtomicU64,
    next_configure_admission: AtomicU64,
    next_cleanup_flight: Arc<AtomicU64>,
    /// Mints the monotonic custody-disposition identity stamped on a cleanup flight (slice 2c1,
    /// P3). Backend-wide rather than per cell so the ordering between two sessions' disposition
    /// changes is total and reportable, which is what makes a wrong-join reproducible in a test
    /// rather than merely improbable.
    next_checkout_disposition: Arc<AtomicU64>,
    notify: Arc<Notify>,
    #[cfg(test)]
    retirement_joined_cell_count: AtomicU64,
    #[cfg(test)]
    retirement_joined_cell: Notify,
    #[cfg(test)]
    cleanup_waiting_reservation_count: Arc<AtomicU64>,
    #[cfg(test)]
    cleanup_waiting_reservation: Arc<Notify>,
    #[cfg(test)]
    cleanup_waiting_preparation_count: Arc<AtomicU64>,
    #[cfg(test)]
    cleanup_waiting_preparation: Arc<Notify>,
    #[cfg(test)]
    cleanup_flight_started_count: AtomicU64,
    #[cfg(test)]
    cleanup_flight_started: Notify,
    #[cfg(test)]
    configure_admitted: Notify,
    #[cfg(test)]
    failed_configure_retry_now: Arc<Notify>,
    // Test-only arming for the existing `fs_custody` parent-sync fault seam.
    // It is consumed after the authorizing replace, so the tombstone parent sync is the
    // exact publication operation that fails.
    #[cfg(test)]
    removal_tombstone_parent_sync_fault: Arc<AtomicUsize>,
}

impl WorktreeBackend {
    pub fn new(
        inner: Arc<dyn AgentBackend>,
        provider: Arc<dyn WorktreeProvider>,
        cfg: WorktreeConfig,
        allowed_root: Option<SessionCwd>,
        identity: WorktreeIdentity,
    ) -> Self {
        #[cfg(test)]
        let preparation_test_hooks = Arc::new(PreparationFlightTestHooks::default());
        let preparation_control_root = Arc::new(PreparationControlRootV1::new(
            PathBuf::from(&cfg.root),
            #[cfg(test)]
            preparation_test_hooks.clone(),
        ));
        Self {
            inner,
            provider,
            cfg,
            allowed_root,
            identity,
            next_checkout_disposition: Arc::new(AtomicU64::new(1)),
            preparation_recovery_flights: Arc::new(StdMutex::new(HashMap::new())),
            preparation_control_root,
            #[cfg(test)]
            preparation_test_bound: Arc::new(StdMutex::new(None)),
            map: Arc::new(Mutex::new(HashMap::new())),
            preparation_flights: Arc::new(StdMutex::new(HashMap::new())),
            #[cfg(test)]
            preparation_test_hooks,
            cleanup_cells: Arc::new(StdMutex::new(HashMap::new())),
            sealed: Arc::new(AtomicBool::new(false)),
            configure_inflight: AtomicU64::new(0),
            configure_settled: Notify::new(),
            next_claim: AtomicU64::new(1),
            next_configure_admission: AtomicU64::new(1),
            next_cleanup_flight: Arc::new(AtomicU64::new(1)),
            notify: Arc::new(Notify::new()),
            #[cfg(test)]
            retirement_joined_cell_count: AtomicU64::new(0),
            #[cfg(test)]
            retirement_joined_cell: Notify::new(),
            #[cfg(test)]
            cleanup_waiting_reservation_count: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            cleanup_waiting_reservation: Arc::new(Notify::new()),
            #[cfg(test)]
            cleanup_waiting_preparation_count: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            cleanup_waiting_preparation: Arc::new(Notify::new()),
            #[cfg(test)]
            cleanup_flight_started_count: AtomicU64::new(0),
            #[cfg(test)]
            cleanup_flight_started: Notify::new(),
            #[cfg(test)]
            configure_admitted: Notify::new(),
            #[cfg(test)]
            failed_configure_retry_now: Arc::new(Notify::new()),
            #[cfg(test)]
            removal_tombstone_parent_sync_fault: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn admit_configure(&self, session: &SessionId) -> Result<ConfigureAdmission<'_>, BridgeError> {
        let configure_id = self
            .next_configure_admission
            .fetch_add(1, Ordering::Relaxed);
        let key = session.as_str().to_owned();
        let cell = {
            let mut cells = self
                .cleanup_cells
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            // Retirement publishes `sealed` while holding this same lock.
            // Once admission observes an open backend here, retirement must
            // observe its count/cell; once retirement seals here, no new
            // configure can publish a cell behind its snapshot.
            if self.sealed.load(Ordering::SeqCst) {
                return Err(BridgeError::SessionExpired);
            }
            if self.configure_inflight.load(Ordering::SeqCst) >= MAX_WORKTREE_CONFIGURES_IN_FLIGHT {
                return Err(BridgeError::AgentOverloaded);
            }
            if cells.values().any(|cell| {
                cell.lifecycle
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .failed_configure_cleanup_pending
            }) {
                // A failed configuration has live partial cleanup state and an
                // owned retry flight. Fail closed before allocating another
                // worktree; recovery success evicts that cell and reopens
                // admission.
                return Err(BridgeError::AgentOverloaded);
            }
            let cell = cells
                .entry(key.clone())
                .or_insert_with(|| Arc::new(CleanupCell::new()))
                .clone();
            let mut lifecycle = cell
                .lifecycle
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if lifecycle.cleanup_started {
                return Err(BridgeError::SessionExpired);
            }
            lifecycle.configuring += 1;
            lifecycle.active_configures.insert(configure_id);
            self.configure_inflight.fetch_add(1, Ordering::SeqCst);
            drop(lifecycle);
            cell
        };
        #[cfg(test)]
        self.configure_admitted.notify_waiters();
        Ok(ConfigureAdmission {
            owner: self,
            count: &self.configure_inflight,
            notify: &self.configure_settled,
            id: configure_id,
            session: key,
            session_id: session.clone(),
            cell,
            cells: self.cleanup_cells.clone(),
            cleanup_on_drop: false,
        })
    }

    #[cfg(test)]
    async fn wait_for_retirement_joined_cell(&self) {
        while self.retirement_joined_cell_count.load(Ordering::SeqCst) == 0 {
            self.retirement_joined_cell.notified().await;
        }
    }

    #[cfg(test)]
    async fn wait_for_cleanup_waiting_reservation(&self) {
        while self
            .cleanup_waiting_reservation_count
            .load(Ordering::SeqCst)
            == 0
        {
            self.cleanup_waiting_reservation.notified().await;
        }
    }

    #[cfg(test)]
    async fn wait_for_cleanup_waiting_preparation(&self) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while self
                .cleanup_waiting_preparation_count
                .load(Ordering::SeqCst)
                == 0
            {
                self.cleanup_waiting_preparation.notified().await;
            }
        })
        .await
        .expect("cleanup test timed out waiting to join a committed preparation flight");
    }

    #[cfg(test)]
    fn preparation_flight_debt_for_test(&self, session: &SessionId) -> Option<BridgeError> {
        let owner = self
            .preparation_flights
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(session.as_str())
            .cloned()?;
        let completion = owner.completion();
        let completed = completion.borrow().clone();
        completed.and_then(Result::err)
    }

    #[cfg(test)]
    fn arm_preparation_bound_for_test(&self, clock: PreparationClockV1) {
        *self
            .preparation_test_bound
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(PreparationBoundV1 { clock });
    }

    #[cfg(test)]
    fn preparation_guard_for_test(
        &self,
        session: &SessionId,
    ) -> Option<Arc<MaterializationPreparationFlightV1>> {
        self.preparation_flights
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(session.as_str())
            .map(|owner| owner.flight.clone())
    }

    #[cfg(test)]
    async fn observe_preparation_bound_for_test(&self, session: &SessionId) -> bool {
        let Some(owner) = self
            .preparation_flights
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(session.as_str())
            .cloned()
        else {
            return false;
        };
        let Some((operation, reason)) = owner.flight.expired_pre_barrier() else {
            return false;
        };
        transfer_preparation_flight(
            &self.preparation_flights,
            &self.preparation_recovery_flights,
            session.as_str(),
            &owner,
            operation,
            reason,
        )
        .await
        .expect("test transfer publishes its durable terminal record")
    }

    #[cfg(test)]
    fn transferred_preparation_for_test(
        &self,
        session: &SessionId,
    ) -> Option<Arc<TransferredPreparationFlightV1>> {
        self.preparation_recovery_flights
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(session.as_str())
            .cloned()
    }

    #[cfg(test)]
    async fn join_transferred_preparation_runner_for_test(&self, session: &SessionId) {
        let recovery = self
            .transferred_preparation_for_test(session)
            .expect("the transferred owner remains recovery-inventoriable");
        let runner = recovery
            .owner
            .runner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
            .expect("recovery owns the exact runner handle");
        runner
            .await
            .expect("the released preparation runner must not panic");
    }

    #[cfg(test)]
    async fn wait_for_cleanup_flight_started(&self) {
        while self.cleanup_flight_started_count.load(Ordering::SeqCst) == 0 {
            let started = self.cleanup_flight_started.notified();
            if self.cleanup_flight_started_count.load(Ordering::SeqCst) == 0 {
                started.await;
            }
        }
    }

    #[cfg(test)]
    async fn wait_for_configure_inflight(&self, expected: u64) {
        while self.configure_inflight.load(Ordering::SeqCst) < expected {
            let admitted = self.configure_admitted.notified();
            if self.configure_inflight.load(Ordering::SeqCst) < expected {
                admitted.await;
            }
        }
    }

    #[cfg(test)]
    fn trigger_failed_configure_retry(&self) {
        self.failed_configure_retry_now.notify_one();
    }

    #[cfg(test)]
    fn cleanup_join_count(&self, session: &SessionId) -> u64 {
        let cell = self
            .cleanup_cells
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(session.as_str())
            .cloned();
        cell.and_then(|cell| {
            cell.flight
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_ref()
                .map(|flight| flight.joined_waiters)
        })
        .unwrap_or(0)
    }

    #[cfg(test)]
    fn cleanup_flight_strength(&self, session: &SessionId) -> Option<CleanupStrength> {
        let cell = self
            .cleanup_cells
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(session.as_str())
            .cloned()?;
        let strength = cell
            .flight
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|flight| flight.strength);
        strength
    }

    #[cfg(test)]
    fn cleanup_flight_report(&self, session: &SessionId) -> Option<CleanupReportReceiver> {
        let cell = self
            .cleanup_cells
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(session.as_str())
            .cloned()?;
        let report = cell
            .flight
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|flight| flight.report.clone());
        report
    }

    /// Mark a mapped checkout custody-discriminated.
    ///
    /// Test-only on purpose: in slice 2b1 no production path constructs a protected entry (the
    /// writer and its routing are 2b2's), so the discriminator arm of the gate would otherwise be
    /// unreachable and untested until then. Tests that need the *disk* arm instead write a real
    /// custody record beside the checkout and leave the discriminator legacy.
    #[cfg(test)]
    async fn mark_checkout_protected_for_test(&self, session: &SessionId) {
        let mut map = self.map.lock().await;
        match map.get_mut(session.as_str()) {
            Some(WtState::Ready(entry))
            | Some(WtState::Reserving { entry, .. })
            | Some(WtState::Retained { entry, .. }) => {
                entry.custody = WtCustodyV1::Protected;
            }
            None => panic!("no worktree entry is mapped for {}", session.as_str()),
        }
    }

    /// The inverse: force a mapped checkout back to the legacy discriminator.
    ///
    /// Test-only, and needed to ISOLATE the S7 publication-cell arm of the gate. The gate fails
    /// closed on three independent grounds; a test that wants to prove the cell arm works must
    /// first remove the other two, or it cannot tell which one refused.
    #[cfg(test)]
    async fn mark_entry_legacy_for_test(&self, session: &SessionId) {
        let mut map = self.map.lock().await;
        match map.get_mut(session.as_str()) {
            Some(WtState::Ready(entry))
            | Some(WtState::Reserving { entry, .. })
            | Some(WtState::Retained { entry, .. }) => {
                entry.custody = WtCustodyV1::Legacy;
            }
            None => panic!("no worktree entry is mapped for {}", session.as_str()),
        }
    }

    #[cfg(test)]
    async fn mapped_worktree_path_for_test(&self, session: &SessionId) -> Option<String> {
        match self.map.lock().await.get(session.as_str()) {
            Some(WtState::Ready(entry))
            | Some(WtState::Reserving { entry, .. })
            | Some(WtState::Retained { entry, .. }) => Some(entry.worktree_path.clone()),
            None => None,
        }
    }

    #[cfg(test)]
    fn cleanup_cell_count(&self) -> usize {
        self.cleanup_cells
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }

    #[cfg(test)]
    fn fail_next_capability_tombstone_parent_sync_for_test(&self) {
        self.removal_tombstone_parent_sync_fault
            .store(1, Ordering::SeqCst);
    }

    #[cfg(test)]
    fn arm_deletion_admission_barrier_for_test(
        &self,
        session: &SessionId,
    ) -> Arc<DeletionAdmissionBarrier> {
        let barrier = self.cleanup_cells.lock().unwrap()[session.as_str()]
            .deletion_admission_barrier
            .clone();
        barrier.armed.store(true, Ordering::SeqCst);
        barrier
    }

    #[cfg(test)]
    fn arm_removal_projection_barrier_for_test(
        &self,
        session: &SessionId,
    ) -> Arc<DeletionAdmissionBarrier> {
        let barrier = self.cleanup_cells.lock().unwrap()[session.as_str()]
            .removal_projection_barrier
            .clone();
        barrier.armed.store(true, Ordering::SeqCst);
        barrier
    }
    fn claim_cleanup_cell(
        &self,
        session: &SessionId,
        allow_new_when_sealed: bool,
    ) -> Option<Arc<CleanupCell>> {
        let mut cells = self
            .cleanup_cells
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let cell = match cells.get(session.as_str()).cloned() {
            Some(cell) => cell,
            None if self.sealed.load(Ordering::SeqCst) && !allow_new_when_sealed => return None,
            None => {
                let cell = Arc::new(CleanupCell::new());
                cells.insert(session.as_str().to_owned(), cell.clone());
                cell
            }
        };
        cell.lifecycle
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .cleanup_started = true;
        Some(cell)
    }

    async fn entry_for_cleanup(
        map: &Mutex<HashMap<String, WtState>>,
        notify: &Notify,
        session: &SessionId,
    ) -> Option<WtEntry> {
        let mut map = map.lock().await;
        match map.get(session.as_str()) {
            Some(WtState::Ready(entry)) => Some(entry.clone()),
            // CLONE, never pop — exactly like `Ready`. A retained entry is this checkout's last
            // in-memory owner; popping it would reproduce the very defect the state exists to fix.
            Some(WtState::Retained { entry, .. }) => Some(entry.clone()),
            Some(WtState::Reserving { entry, .. }) => {
                let entry = entry.clone();
                map.remove(session.as_str());
                notify.notify_waiters();
                Some(entry)
            }
            None => None,
        }
    }

    async fn cleanup_session(
        &self,
        session: &SessionId,
        strength: CleanupStrength,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.cleanup_session_with_sealed_admission(session, strength, false)
            .await
    }

    /// Raise a session's checkout disposition MONOTONICALLY and mint a fresh epoch when it
    /// actually changes. The only writer of `CleanupLifecycle::checkout_disposition`.
    ///
    /// Returns `None` when the backend is sealed and the session has no cell — retirement is
    /// already draining, and creating a cell there would resurrect one the sealing just retired.
    async fn raise_checkout_disposition(
        &self,
        session: &SessionId,
        disposition: CheckoutDispositionV1,
        reason: Option<PreservationReasonV1>,
    ) -> Option<Arc<CleanupCell>> {
        let cell = {
            let mut cells = self
                .cleanup_cells
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            match cells.get(session.as_str()).cloned() {
                Some(cell) => cell,
                None if self.sealed.load(Ordering::SeqCst) => return None,
                None => {
                    let cell = Arc::new(CleanupCell::new());
                    cells.insert(session.as_str().to_owned(), cell.clone());
                    cell
                }
            }
        };
        let deletion_admission = cell.deletion_admission.lock().await;
        {
            let mut lifecycle = cell
                .lifecycle
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if disposition > lifecycle.checkout_disposition {
                lifecycle.checkout_disposition = disposition;
                lifecycle.disposition_epoch = self
                    .next_checkout_disposition
                    .fetch_add(1, Ordering::SeqCst);
            }
            if lifecycle.preservation_reason.is_none() {
                lifecycle.preservation_reason = reason;
            }
        }
        drop(deletion_admission);
        Some(cell)
    }

    /// Is the cell's checkout disposition still exactly the generation this flight was started
    /// for? (slice 2c2, P5 second half.)
    ///
    /// **This is the epoch earning its keep.** `start_or_join_cleanup` reads the disposition
    /// synchronously and the flight then awaits — the configure drain, the per-session state
    /// mutex, the inner teardown — so a `Preserve` raised in that window would otherwise be
    /// invisible to a flight already carrying `DeleteAuthorized`. Re-reading `(disposition,
    /// epoch)` immediately before the mint turns "the state mutex happens to serialize them" into
    /// a checked invariant. Comparing the epoch as well as the enum is what makes it hold once a
    /// third disposition exists: with `Preserve` raised and then the cell evicted and rebuilt,
    /// enum equality alone can be true across two different generations.
    fn deletion_generation_is_current(
        cell: &CleanupCell,
        disposition: CheckoutDispositionV1,
        disposition_epoch: u64,
    ) -> bool {
        let lifecycle = cell
            .lifecycle
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        lifecycle.checkout_disposition == disposition
            && lifecycle.disposition_epoch == disposition_epoch
    }

    async fn cleanup_session_with_sealed_admission(
        &self,
        session: &SessionId,
        strength: CleanupStrength,
        allow_new_when_sealed: bool,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.cleanup_session_reported(session, strength, allow_new_when_sealed)
            .await
            .result
    }

    /// The disposition-bearing cleanup entry. `cleanup_session_with_sealed_admission` is the
    /// result-only projection of it, kept so the ~40 existing call sites are untouched.
    async fn cleanup_session_reported(
        &self,
        session: &SessionId,
        strength: CleanupStrength,
        allow_new_when_sealed: bool,
    ) -> CleanupReportV1 {
        let requested = strength;
        loop {
            let Some((flight_strength, report)) =
                self.start_or_join_cleanup(session, requested, allow_new_when_sealed)
            else {
                return CleanupReportV1::ok(CheckoutCleanupDispositionV1::NotNeeded);
            };
            let report = wait_for_cleanup_report(report).await;
            match &report.result {
                Err(_) => return report,
                Ok(_) if flight_strength >= requested => return report,
                Ok(_) => {
                    // A stronger request joined a weaker in-flight cleanup.
                    // The completed weaker report is shared first; loop once
                    // to install/join the monotonic upgrade.
                }
            }
        }
    }

    fn start_or_join_cleanup(
        &self,
        session: &SessionId,
        requested: CleanupStrength,
        allow_new_when_sealed: bool,
    ) -> Option<CleanupFlightHandle> {
        // Acquire the cell synchronously and move every cleanup dependency into
        // a task before the caller's first await. Dropping the report waiter
        // therefore detaches, rather than cancels, the cleanup flight.
        let cell = self.claim_cleanup_cell(session, allow_new_when_sealed)?;
        // The checkout disposition is read (never lowered) from the cell under its lifecycle
        // lock, so a flight always serves the cell's CURRENT generation. Only
        // `raise_checkout_disposition` writes it, and only upward.
        let (disposition, disposition_epoch, preservation_reason) = {
            let lifecycle = cell
                .lifecycle
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            (
                lifecycle.checkout_disposition,
                lifecycle.disposition_epoch,
                lifecycle.preservation_reason,
            )
        };
        let mut slot = cell
            .flight
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut requested = requested;
        if let Some(existing) = slot.as_mut() {
            let completed = existing.report.borrow().clone();
            if completed.as_ref().is_some_and(|report| !report.is_ok()) {
                requested = requested.max(existing.strength);
            }
            // The disposition half of the join key (P3). A flight may only be joined by a request
            // of the SAME disposition generation: serving a preserve request from a reclaim
            // flight (or the reverse) hands the caller an answer about work that was not done.
            let same_disposition = existing.disposition == disposition
                && existing.disposition_epoch == disposition_epoch;
            let reusable = same_disposition
                && match &completed {
                    None => existing.strength >= requested,
                    Some(report) if report.is_ok() => existing.strength >= requested,
                    Some(_) => false,
                };
            if reusable {
                #[cfg(test)]
                {
                    existing.joined_waiters += 1;
                }
                return Some((existing.strength, existing.report.clone()));
            }
        }

        let inner = self.inner.clone();
        let provider = self.provider.clone();
        let map = self.map.clone();
        let notify = self.notify.clone();
        let preparation_flights = self.preparation_flights.clone();
        let worker_session = session.clone();
        let session_key = session.as_str().to_owned();
        let flight_id = self.next_cleanup_flight.fetch_add(1, Ordering::Relaxed);
        let next_cleanup_flight = self.next_cleanup_flight.clone();
        #[cfg(test)]
        let cleanup_waiting_reservation_count = self.cleanup_waiting_reservation_count.clone();
        #[cfg(test)]
        let cleanup_waiting_reservation = self.cleanup_waiting_reservation.clone();
        #[cfg(test)]
        let cleanup_waiting_preparation_count = self.cleanup_waiting_preparation_count.clone();
        #[cfg(test)]
        let cleanup_waiting_preparation = self.cleanup_waiting_preparation.clone();
        #[cfg(test)]
        let failed_configure_retry_now = self.failed_configure_retry_now.clone();
        #[cfg(test)]
        let removal_tombstone_parent_sync_fault = self.removal_tombstone_parent_sync_fault.clone();
        let (report_tx, report_rx) = watch::channel(None);
        *slot = Some(CleanupFlightSlot {
            id: flight_id,
            strength: requested,
            disposition,
            disposition_epoch,
            report: report_rx.clone(),
            #[cfg(test)]
            joined_waiters: 0,
        });
        #[cfg(test)]
        {
            self.cleanup_flight_started_count
                .fetch_add(1, Ordering::SeqCst);
            self.cleanup_flight_started.notify_waiters();
        }
        drop(slot);

        let worker = tokio::spawn({
            let worker_cell = cell.clone();
            let inner = inner.clone();
            let provider = provider.clone();
            let map = map.clone();
            let notify = notify.clone();
            let preparation_flights = preparation_flights.clone();
            let worker_session = worker_session.clone();
            #[cfg(test)]
            let cleanup_waiting_reservation_count = cleanup_waiting_reservation_count.clone();
            #[cfg(test)]
            let cleanup_waiting_reservation = cleanup_waiting_reservation.clone();
            #[cfg(test)]
            let cleanup_waiting_preparation_count = cleanup_waiting_preparation_count.clone();
            #[cfg(test)]
            let cleanup_waiting_preparation = cleanup_waiting_preparation.clone();
            #[cfg(test)]
            let removal_tombstone_parent_sync_fault = removal_tombstone_parent_sync_fault.clone();
            async move {
                Self::run_cleanup_flight(
                    worker_cell,
                    inner,
                    provider,
                    map,
                    notify,
                    preparation_flights,
                    worker_session,
                    requested,
                    disposition,
                    disposition_epoch,
                    preservation_reason,
                    #[cfg(test)]
                    cleanup_waiting_reservation_count,
                    #[cfg(test)]
                    cleanup_waiting_reservation,
                    #[cfg(test)]
                    cleanup_waiting_preparation_count,
                    #[cfg(test)]
                    cleanup_waiting_preparation,
                    #[cfg(test)]
                    removal_tombstone_parent_sync_fault,
                )
                .await
            }
        });
        let cleanup_cells = self.cleanup_cells.clone();
        let sealed = self.sealed.clone();
        let reporter_cell = cell;
        tokio::spawn(async move {
            let mut worker = worker;
            let mut current_flight_id = flight_id;
            let mut current_report_tx = report_tx;
            let mut retry_delay = FAILED_CONFIGURE_RETRY_INITIAL;
            loop {
                let report = match worker.await {
                    Ok(result) => result,
                    Err(_) => CleanupReportV1 {
                        result: Err(BridgeError::agent_crashed("worktree cleanup task failed")),
                        checkout: CheckoutCleanupDispositionV1::RemovalFailed,
                    },
                };
                let retry_failed_configure = !report.is_ok()
                    && reporter_cell
                        .lifecycle
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .failed_configure_cleanup_pending;
                if report.is_ok() {
                    // Successful component state is needed only through this
                    // flight. A stale reporter may notify its own waiters, but
                    // only the exact current flight can finalize shared state.
                    // Failed configuration additionally requires Release
                    // strength before its marker can clear.
                    let mut cells = cleanup_cells
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    let owns_cell = cells
                        .get(&session_key)
                        .is_some_and(|current| Arc::ptr_eq(current, &reporter_cell));
                    let may_finalize = if owns_cell {
                        let slot = reporter_cell
                            .flight
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        match slot.as_ref() {
                            Some(current) if current.id == current_flight_id => {
                                let mut lifecycle = reporter_cell
                                    .lifecycle
                                    .lock()
                                    .unwrap_or_else(|error| error.into_inner());
                                let required_release = lifecycle.failed_configure_cleanup_pending;
                                let satisfied = !required_release
                                    || current.strength >= CleanupStrength::Release;
                                if satisfied {
                                    lifecycle.failed_configure_cleanup_pending = false;
                                }
                                satisfied
                            }
                            _ => false,
                        }
                    } else {
                        false
                    };
                    if may_finalize && !sealed.load(Ordering::SeqCst) {
                        debug_assert!(cells
                            .get(&session_key)
                            .is_some_and(|current| Arc::ptr_eq(current, &reporter_cell)));
                        cells.remove(&session_key);
                        notify.notify_waiters();
                    }
                }
                current_report_tx.send_replace(Some(report));
                if !retry_failed_configure {
                    break;
                }

                // A failed configuration has no caller-owned session after it
                // returns. Keep one process-scoped retry owner in the same
                // cleanup cell. Explicit release/retirement can replace this
                // completed failed slot first; the id check then hands off to
                // that newer owner instead of running a duplicate cleanup.
                #[cfg(test)]
                tokio::select! {
                    _ = tokio::time::sleep(retry_delay) => {}
                    _ = failed_configure_retry_now.notified() => {}
                }
                #[cfg(not(test))]
                tokio::time::sleep(retry_delay).await;

                let (next_report_tx, next_report_rx) = watch::channel(None);
                let next_flight_id = next_cleanup_flight.fetch_add(1, Ordering::Relaxed);
                // The RETRY state carries the disposition too (P3). Re-reading the cell rather
                // than reusing this loop's captured value is the point: a preservation raised
                // while a failed-configure retry was sleeping must govern the next attempt, and
                // hardcoding `Reclaim` here would silently downgrade a preserved checkout on the
                // one path that re-spawns a flight without any caller.
                let (retry_disposition, retry_epoch, retry_reason) = {
                    let lifecycle = reporter_cell
                        .lifecycle
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    (
                        lifecycle.checkout_disposition,
                        lifecycle.disposition_epoch,
                        lifecycle.preservation_reason,
                    )
                };
                {
                    let mut slot = reporter_cell
                        .flight
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    if slot.as_ref().map(|flight| flight.id) != Some(current_flight_id) {
                        break;
                    }
                    *slot = Some(CleanupFlightSlot {
                        id: next_flight_id,
                        strength: CleanupStrength::Release,
                        disposition: retry_disposition,
                        disposition_epoch: retry_epoch,
                        report: next_report_rx,
                        #[cfg(test)]
                        joined_waiters: 0,
                    });
                }
                current_flight_id = next_flight_id;
                current_report_tx = next_report_tx;
                worker = tokio::spawn({
                    let worker_cell = reporter_cell.clone();
                    let inner = inner.clone();
                    let provider = provider.clone();
                    let map = map.clone();
                    let notify = notify.clone();
                    let preparation_flights = preparation_flights.clone();
                    let worker_session = worker_session.clone();
                    #[cfg(test)]
                    let cleanup_waiting_reservation_count =
                        cleanup_waiting_reservation_count.clone();
                    #[cfg(test)]
                    let cleanup_waiting_reservation = cleanup_waiting_reservation.clone();
                    #[cfg(test)]
                    let cleanup_waiting_preparation_count =
                        cleanup_waiting_preparation_count.clone();
                    #[cfg(test)]
                    let cleanup_waiting_preparation = cleanup_waiting_preparation.clone();
                    #[cfg(test)]
                    let removal_tombstone_parent_sync_fault =
                        removal_tombstone_parent_sync_fault.clone();
                    async move {
                        Self::run_cleanup_flight(
                            worker_cell,
                            inner,
                            provider,
                            map,
                            notify,
                            preparation_flights,
                            worker_session,
                            CleanupStrength::Release,
                            retry_disposition,
                            retry_epoch,
                            retry_reason,
                            #[cfg(test)]
                            cleanup_waiting_reservation_count,
                            #[cfg(test)]
                            cleanup_waiting_reservation,
                            #[cfg(test)]
                            cleanup_waiting_preparation_count,
                            #[cfg(test)]
                            cleanup_waiting_preparation,
                            #[cfg(test)]
                            removal_tombstone_parent_sync_fault,
                        )
                        .await
                    }
                });
                retry_delay = retry_delay
                    .saturating_mul(2)
                    .min(FAILED_CONFIGURE_RETRY_MAX);
            }
        });
        Some((requested, report_rx))
    }

    async fn cleanup_session_observed(
        &self,
        session: &SessionId,
        strength: CleanupStrength,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        let (started_code, _completed_code, failed_code) = strength.transition_codes();
        // Select/start the observer-free cleanup flight synchronously before
        // the first diagnostic await. If the journal write or its caller is
        // canceled, dropping this report receiver only detaches observation;
        // it cannot suppress or restart cleanup.
        let cleanup = self.start_or_join_cleanup(session, strength, false);
        let started_observation = record_cleanup_transition(
            observer.as_ref(),
            bridge_core::diagnostics::PhaseStatus::Started,
            started_code,
        )
        .await;
        let report = match cleanup {
            Some((flight_strength, report)) => {
                let report = wait_for_cleanup_report(report).await;
                if report.is_ok() && flight_strength < strength {
                    self.cleanup_session_reported(session, strength, false)
                        .await
                } else {
                    report
                }
            }
            None => CleanupReportV1::ok(CheckoutCleanupDispositionV1::NotNeeded),
        };
        started_observation?;
        // The typed disposition's FIRST truthful projection (2b1 sol-1 / D-1). Before this slice a
        // gate refusal published `worktree.teardown.released` — the same bytes a real removal
        // publishes — so no observer anywhere could distinguish "cleaned" from "deliberately
        // retained". The terminal code now names what happened to the checkout.
        let result = report.result.clone();
        let (status, terminal_code) = if report.is_ok() {
            (
                bridge_core::diagnostics::PhaseStatus::Completed,
                report.checkout.completed_code(strength),
            )
        } else {
            (bridge_core::diagnostics::PhaseStatus::Failed, failed_code)
        };
        let observation = record_cleanup_transition(observer.as_ref(), status, terminal_code).await;
        match (result, observation) {
            (Err(primary), _) => Err(primary),
            (Ok(_), Err(observation)) => Err(observation),
            (Ok(disposition), Ok(())) => Ok(disposition),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_cleanup_flight(
        cell: Arc<CleanupCell>,
        inner: Arc<dyn AgentBackend>,
        provider: Arc<dyn WorktreeProvider>,
        map: Arc<Mutex<HashMap<String, WtState>>>,
        notify: Arc<Notify>,
        preparation_flights: Arc<StdMutex<HashMap<String, Arc<ActivePreparationFlightV1>>>>,
        session: SessionId,
        strength: CleanupStrength,
        disposition: CheckoutDispositionV1,
        disposition_epoch: u64,
        preservation_reason: Option<PreservationReasonV1>,
        #[cfg(test)] cleanup_waiting_reservation_count: Arc<AtomicU64>,
        #[cfg(test)] cleanup_waiting_reservation: Arc<Notify>,
        #[cfg(test)] cleanup_waiting_preparation_count: Arc<AtomicU64>,
        #[cfg(test)] cleanup_waiting_preparation: Arc<Notify>,
        #[cfg(test)] removal_tombstone_parent_sync_fault: Arc<AtomicUsize>,
    ) -> CleanupReportV1 {
        // Configure admission is published synchronously, before its first
        // git/inner await. Cleanup claims the same cell and waits for every
        // already-admitted configure to settle, closing the pre-reservation
        // configure-after-release window for git and pass-through sessions.
        loop {
            let settled = cell.configure_settled.notified();
            let configuring = cell
                .lifecycle
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .configuring;
            if configuring == 0 {
                break;
            }
            #[cfg(test)]
            {
                cleanup_waiting_reservation_count.fetch_add(1, Ordering::SeqCst);
                cleanup_waiting_reservation.notify_waiters();
            }
            settled.await;
        }

        // A false cancellation sample commits the detached runner before it enters the
        // custody cells. Its reservation carries the only retained identities that can later
        // mint a preservation claim, so cleanup must join that runner before `entry_for_cleanup`
        // can pop the reservation. A pre-sample departure is deliberately not joined: it cannot
        // have started a custody or provider effect.
        let preparation_completion = {
            let flights = preparation_flights
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            flights.get(session.as_str()).and_then(|owner| {
                let completion = owner.completion();
                if owner.flight.committed()
                    || completion.borrow().as_ref().is_some_and(Result::is_err)
                {
                    Some(completion)
                } else {
                    None
                }
            })
        };
        if let Some(completion) = preparation_completion {
            #[cfg(test)]
            {
                cleanup_waiting_preparation_count.fetch_add(1, Ordering::SeqCst);
                cleanup_waiting_preparation.notify_waiters();
            }
            if let Err(error) = wait_for_preparation_completion(completion).await {
                let state = cell.state.lock().await;
                return CleanupReportV1::settled(
                    CheckoutCleanupDispositionV1::NotNeeded,
                    state.inner_disposition,
                    Some(error),
                );
            }
        }

        // This mutex is the per-session single-flight boundary. A stronger
        // release waits for an in-flight forget, then performs only the missing
        // stronger inner step; concurrent equal requests join the completed
        // component state.
        let mut state = cell.state.lock().await;
        if let Err(error) = inner.resource_flight_v1() {
            return CleanupReportV1::settled(
                CheckoutCleanupDispositionV1::NotNeeded,
                state.inner_disposition,
                Some(error),
            );
        }
        let mut first_error = None;
        // A reserving configure may not have invoked the inner backend yet. Let
        // it publish Ready (or remove its failed reservation) before teardown,
        // otherwise configure could resurrect inner state after release.
        if state.entry.is_none() {
            state.entry = Self::entry_for_cleanup(map.as_ref(), notify.as_ref(), &session).await;
        }
        let entry = state.entry.clone();

        // ---- R2f1b §5.1 step 6 PRESERVATION BARRIER (slice 2c1) -----------------------------
        // "Only then may session cancel or a resource signal occur." For a worktree-backed
        // session the resource signal is the inner `forget_session_checked` /
        // `release_session_checked` immediately below, and this is the one place every entry in
        // the R-11 fan-in reaches it — `ConfigureAdmission::Drop`, both configure rollbacks,
        // `retire`, forget/release/observed, `BindingGuard::Drop`, `ExpiryClaim`'s three entry
        // APIs, the eleven direct `release_session` sites, workflow cold cleanup, controller
        // retire. Placing the barrier here is therefore the ordering guarantee for every caller
        // that does NOT signal on its own first; callers that DO signal first (the executor's two
        // cold `cancel_observed` sites and its preflight) must call
        // `AgentBackend::preserve_checkout_v1` themselves, and that is what the barrier method
        // exists for.
        //
        // It runs only under a `Preserve` disposition, and that is §5.1's own rule, not a
        // shortcut: "a node-local success is NOT a checkout disposition — it settles the node
        // session but leaves its checkout `LiveProtected` under a workflow-level disposition
        // flight". A context-free entry (a reaper, a `Drop`) has no workflow outcome to consult,
        // so terminalizing a live checkout from one would decide a disposition nobody asked for.
        // Those entries still cannot delete: the gate below refuses and the report says
        // `Retained`.
        // ---- DURABLE DISPOSITION RE-DERIVATION (slice 2c2, P5) ------------------------------
        // The cell's disposition is in-memory and the reporter evicts the cell on the first `Ok`
        // report — which a gate refusal is — so a later flight would otherwise start from
        // `Reclaim` and report `Retained` for a checkout whose record says `Preserved`. Once the
        // cell is gone the RECORD is the authoritative disposition source; the flight takes the
        // stronger of the two, so this can raise a disposition and can never lower one.
        let (durable_disposition, durable_state) = match entry.as_ref() {
            Some(entry) => durable_checkout_disposition(&entry.worktree_path),
            None => (CheckoutDispositionV1::Reclaim, None),
        };
        let disposition = disposition.max(durable_disposition);

        let mut barrier = None;
        if disposition == CheckoutDispositionV1::Preserve {
            if let Some(entry) = entry.as_ref() {
                let reason = preservation_reason.unwrap_or(PreservationReasonV1::Cancellation);
                barrier = Some(preserve_entry_checkout(entry, reason).await);
            }
        }

        if state.inner_strength.is_none_or(|done| done < strength) {
            let inner_result = match strength {
                CleanupStrength::Forget => inner.forget_session_checked(&session).await,
                CleanupStrength::Release => inner.release_session_checked(&session).await,
            };
            match inner_result {
                Ok(disposition) => {
                    state.inner_strength = Some(strength);
                    state.inner_disposition = state.inner_disposition.combine(disposition);
                }
                Err(error) => first_error = Some(error),
            }
        }

        // ---- R2f1b §5.1 DELETION CAPABILITY (slice 2c2) --------------------------------------
        // "Globally healthy workflow success is the only automatic deletion path." Reaching this
        // block requires the cell's checkout disposition to be exactly `DeleteAuthorized`, and the
        // ONLY writer of that value is `settle_workflow_checkout_v1(GloballyHealthy)` — no
        // context-free entry (`ExpiryClaim`, either `Drop`, the reaper, controller retire) has a
        // workflow outcome to declare, so none can raise it, and the durable re-derivation above
        // can only raise the disposition to `Preserve`, never lower it to here.
        //
        // It runs AFTER the inner teardown, unchanged from the V2 order: the session must be
        // released before its checkout can be removed.
        //
        // The gate below is deliberately NOT consulted on this path, and that is the substitution
        // the capability makes: the gate is the context-free refusal for callers that have no
        // authority, and this caller's authority is a `DeletionCapabilityV1` minted by a CAS under
        // both custody cells over reverified identities. The cells are held for the whole
        // mint→remove→tombstone window, which is a STRICTER mutual exclusion than the gate's own
        // removal window — every deletion-side caller fails closed against the same cell while it
        // runs. Any outcome that did not remove the checkout falls through to the gate, which
        // refuses on the custody evidence exactly as before.
        let mut capability_removal = None;
        // 3s repair R1 (both review lenses): the admission guard must OUTLIVE the mint block and
        // span the map PROJECTION below — released at block scope, a queued preservation writer
        // could run between the tombstone and the map clear and observe the stale entry.
        let mut deletion_admission_guard = None;
        if disposition == CheckoutDispositionV1::DeleteAuthorized && first_error.is_none() {
            if let Some(entry) = entry.as_ref() {
                // Keep the same guard a preservation raise takes from the epoch validation through
                // the custody-cell CAS. A preserve is therefore ordered either before this check
                // or after the mint; it cannot change the generation in the old blind window.
                let guard = cell.deletion_admission.lock().await;
                deletion_admission_guard = Some(guard);
                if Self::deletion_generation_is_current(&cell, disposition, disposition_epoch) {
                    #[cfg(test)]
                    cell.pause_deletion_mint_for_test().await;
                    let outcome = authorize_and_remove_checkout(
                        &provider,
                        entry,
                        #[cfg(test)]
                        removal_tombstone_parent_sync_fault.clone(),
                    )
                    .await;
                    tracing::info!(
                        session = session.as_str(),
                        worktree_path = entry.worktree_path,
                        outcome = ?outcome,
                        "R2f1b workflow-level deletion capability settled"
                    );
                    capability_removal = Some(outcome);
                } else {
                    tracing::info!(
                        session = session.as_str(),
                        worktree_path = entry.worktree_path,
                        "R2f1b deletion authority is stale: the checkout disposition changed \
                         generation after this flight started"
                    );
                }
            }
        }
        // A removal that did NOT complete falls through to the gate below — release admission now
        // so the gate path adds no new nesting. A COMPLETED removal keeps the guard until its
        // projection lands (the map clear + `state.entry = None`), so no preservation writer can
        // observe the pre-projection map.
        if !capability_removal
            .as_ref()
            .is_some_and(|o| o.checkout_is_gone())
        {
            deletion_admission_guard = None;
        }
        #[cfg(test)]
        if capability_removal
            .as_ref()
            .is_some_and(|o| o.checkout_is_gone())
        {
            cell.pause_removal_projection_for_test().await;
        }
        if let Some(outcome) = capability_removal.as_ref().filter(|o| o.checkout_is_gone()) {
            let checkout = match outcome {
                CapabilityRemovalV1::Removed => CheckoutCleanupDispositionV1::Removed,
                CapabilityRemovalV1::RemovedRecordAmbiguous(detail) => {
                    tracing::warn!(
                        session = session.as_str(),
                        detail,
                        "the checkout was removed but its `Removed` tombstone is unverified"
                    );
                    CheckoutCleanupDispositionV1::RemovedRecordAmbiguous(detail.clone())
                }
                CapabilityRemovalV1::MintRefused(_)
                | CapabilityRemovalV1::MintAmbiguous(_)
                | CapabilityRemovalV1::RemovalFailed(_) => {
                    unreachable!("only gone capability outcomes enter this branch")
                }
            };
            // The checkout is provably gone: `remove_v2` verified target and registration absence
            // before the tombstone was attempted. Clear the map entry with the SAME still-same
            // check the V2 removal path uses (`Retained` included, so 2c1's "removal clears
            // `Retained` once protection lifts" arm composes with a capability-driven removal),
            // and mark the flight's component state done so no later flight re-runs a removal for
            // a checkout that no longer exists.
            state.provider_removed = true;
            state.sidecar_removed = true;
            let mut map = map.lock().await;
            let still_same = match map.get(session.as_str()) {
                Some(WtState::Ready(current)) | Some(WtState::Retained { entry: current, .. }) => {
                    let entry = entry
                        .as_ref()
                        .expect("the capability path requires an entry");
                    current.canonical_source == entry.canonical_source
                        && current.worktree_path == entry.worktree_path
                }
                _ => false,
            };
            if still_same {
                map.remove(session.as_str());
                notify.notify_waiters();
            }
            drop(map);
            state.entry = None;
            // The projection is complete — a preservation writer admitted from here on re-reads
            // an already-cleared map and truthfully observes `NoCheckoutUnderCustody`.
            drop(deletion_admission_guard);
            return CleanupReportV1::settled(checkout, state.inner_disposition, first_error);
        }

        // ---- R2f1b fail-closed deletion gate (slice 2b1) ------------------------------------
        // The whole deletion fan-in funnels through the block below: three `start_or_join_cleanup`
        // callers, two `run_cleanup_flight` spawn sites, and every external subsystem
        // (`BindingGuard::Drop`, `ExpiryClaim`'s three entry APIs, the eleven direct
        // `release_session` sites, workflow cold cleanup, controller retire) reaches it through
        // one of the `AgentBackend` cleanup methods. That convergence is why ONE gate suffices.
        //
        // Refusal is reported as Ok, not Err, and that is a decision with two reasons. It is not
        // a cleanup FAILURE — the inner session teardown above completed, and only the checkout
        // was deliberately retained; and the failed-configure reporter loop retries on an Err
        // report while `failed_configure_cleanup_pending` is set, so an Err here would spin a
        // protected rollback forever at the 30s backoff cap.
        //
        // On refusal we leave `state.provider_removed` / `state.sidecar_removed` false and
        // `state.entry` populated, so the map is never emptied as if the checkout were gone and
        // any later flight on this session re-runs the same refusal. Cleanup cells are
        // per-session, so a refusal cannot wedge any OTHER session's cleanup.
        //
        // BOTH 2b1 DEFERRED RULINGS ARE DISCHARGED IN THIS SLICE, and the mechanics are here.
        // (1) Refusal is still reported as `Ok` — the two reasons above are unchanged — but the
        // report now carries a TYPED checkout disposition (`Retained` / `Preserved`), so no caller
        // reads a refusal as a removal, and `cleanup_session_observed` publishes a distinct
        // terminal code for it. (2) A refused rollback of a `Reserving` entry no longer loses its
        // cleanup owner: `entry_for_cleanup` still pops the map entry (releasing the reservation
        // so a configure can retry is pre-existing and correct), and the refusal below RE-INSERTS
        // it as `WtState::Retained`, which is not reusable and is still an owner. 2b2's
        // `add_under_custody` prohibition is what makes the configure-retry path safe meanwhile.
        //
        // SLICE 2b2 ADDITION (S7): the probe and the removal happen inside the checkout's
        // PUBLICATION CELL, entered with the refusing acquirer, so a V3 writer cannot publish a
        // record between them. `_removal_window` is bound for the rest of this scope on purpose —
        // its `Drop` is the release, and it now spans the SETTLEMENT below too (the remaining half
        // of 2b1 sol SMELL-1, which 2b2 split and assigned here).
        let (_removal_window, refusal) = match entry.as_ref() {
            None => (None, None),
            Some(entry) => match CheckoutRemovalWindowV1::enter(entry) {
                Err(refusal) => (None, Some(refusal)),
                Ok(window) => (window, checkout_removal_refusal(entry)),
            },
        };
        let entry = match entry {
            Some(entry) => match refusal {
                None => Some(entry),
                Some(refusal) => {
                    tracing::warn!(
                        session = session.as_str(),
                        worktree_path = entry.worktree_path,
                        reason = refusal.reason(),
                        detail = refusal.detail(),
                        "refusing to remove a worktree checkout under R2f1b custody"
                    );
                    Self::retain_refused_entry(
                        map.as_ref(),
                        notify.as_ref(),
                        &session,
                        &entry,
                        &refusal,
                        barrier.as_ref(),
                        durable_state,
                    )
                    .await;
                    // The refusal is about the CHECKOUT only. A genuine inner-teardown failure
                    // recorded above is still the flight's result — swallowing it here would
                    // report a broken session release as a clean cleanup.
                    //
                    // The `Preserved` label comes from EITHER this flight's own barrier or the
                    // record on disk (slice 2c2, P5): a flight on a rebuilt cell has no barrier
                    // outcome to consult, and reporting `Retained` for a checkout whose durable
                    // record is a settled preservation is exactly the mislabelling opus W3 named.
                    let durably_preserved = durable_state
                        .is_some_and(WorktreeCustodyStateKindV1::is_terminal_preservation);
                    let checkout = match barrier.as_ref() {
                        Some(outcome) if outcome.is_terminal_preservation() => {
                            CheckoutCleanupDispositionV1::Preserved
                        }
                        _ if durably_preserved => CheckoutCleanupDispositionV1::Preserved,
                        _ => CheckoutCleanupDispositionV1::Retained,
                    };
                    return CleanupReportV1::settled(
                        checkout,
                        state.inner_disposition,
                        first_error,
                    );
                }
            },
            None => None,
        };

        let mut checkout = CheckoutCleanupDispositionV1::NotNeeded;
        if let Some(entry) = entry {
            checkout = CheckoutCleanupDispositionV1::Removed;
            if !state.provider_removed {
                match provider
                    .remove(&entry.canonical_source, &entry.worktree_path)
                    .await
                {
                    Ok(()) => state.provider_removed = true,
                    Err(error) if first_error.is_none() => first_error = Some(error),
                    Err(_) => {}
                }
            }
            if !state.sidecar_removed {
                match std::fs::remove_file(sidecar_path(&entry.worktree_path)) {
                    Ok(()) => state.sidecar_removed = true,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        state.sidecar_removed = true;
                    }
                    Err(_) if first_error.is_none() => {
                        first_error = Some(BridgeError::agent_crashed(
                            "worktree sidecar removal failed",
                        ));
                    }
                    Err(_) => {}
                }
            }
            if state.provider_removed && state.sidecar_removed {
                let mut map = map.lock().await;
                // `Retained` is matched alongside `Ready` because a retained entry is the map's
                // owner for a checkout whose protection later lifted: without this arm the
                // removal would succeed and the entry would stay mapped forever, which is a
                // different leak from the one `Retained` exists to fix.
                let still_same = match map.get(session.as_str()) {
                    Some(WtState::Ready(current))
                    | Some(WtState::Retained { entry: current, .. }) => {
                        current.canonical_source == entry.canonical_source
                            && current.worktree_path == entry.worktree_path
                    }
                    _ => false,
                };
                if still_same {
                    map.remove(session.as_str());
                    notify.notify_waiters();
                }
                state.entry = None;
            } else {
                checkout = CheckoutCleanupDispositionV1::RemovalFailed;
            }
        } else {
            state.provider_removed = true;
            state.sidecar_removed = true;
        }

        CleanupReportV1::settled(checkout, state.inner_disposition, first_error)
    }

    /// Keep exactly one in-memory owner for a checkout the gate refused to remove (2b1 sol-2).
    ///
    /// Scoped to the two CUSTODY-POSITIVE refusals on purpose. `ProbeInconclusive` and
    /// `CellContended` are transient unknowns, not evidence that a custody record governs the
    /// checkout, and 2b1's accepted V2 trade for them is a *self-healing* protective leak: the
    /// legacy `.meta.json` is retained, so the run-end guard or the next boot sweep reclaims it,
    /// and a configure retry proceeds. Converting an unknown into a durable non-reusable retention
    /// would turn that self-healing leak into a permanently wedged session id — a strictly worse
    /// outcome, and one no custody evidence justifies.
    ///
    /// A `Ready` entry is left `Ready` unless a terminal preservation exists: §5.1 keeps a
    /// live-but-protected checkout reusable by its own session, and only a preserved claim (which
    /// awaits R2f2 disposition) must never be handed onward.
    async fn retain_refused_entry(
        map: &Mutex<HashMap<String, WtState>>,
        notify: &Notify,
        session: &SessionId,
        entry: &WtEntry,
        refusal: &CheckoutRemovalRefusalV1,
        barrier: Option<&PreservationOutcomeV1>,
        durable_state: Option<WorktreeCustodyStateKindV1>,
    ) {
        let custody_positive = matches!(
            refusal,
            CheckoutRemovalRefusalV1::Discriminated | CheckoutRemovalRefusalV1::RecordPresent
        );
        if !custody_positive {
            return;
        }
        let from_barrier = match barrier {
            Some(PreservationOutcomeV1::Preserved | PreservationOutcomeV1::AlreadyPreserved) => {
                CheckoutRetentionV1::Preserved
            }
            Some(
                PreservationOutcomeV1::PreservationUnknown(_)
                | PreservationOutcomeV1::AlreadyUnknown,
            ) => CheckoutRetentionV1::PreservationUnknown,
            Some(PreservationOutcomeV1::Ambiguous(_)) => CheckoutRetentionV1::PreservationAmbiguous,
            Some(PreservationOutcomeV1::Refused(_)) | None => {
                CheckoutRetentionV1::RefusedUnderCustody
            }
        };
        // The RECORD is the authoritative disposition source once the cell that held the
        // in-memory one is gone (slice 2c2, P5). Take the strongest of the two: a flight with no
        // barrier outcome at all must still label a durably-preserved checkout `Preserved`.
        let from_record = match durable_state {
            Some(WorktreeCustodyStateKindV1::Preserved) => CheckoutRetentionV1::Preserved,
            Some(WorktreeCustodyStateKindV1::PreservationUnknown) => {
                CheckoutRetentionV1::PreservationUnknown
            }
            Some(WorktreeCustodyStateKindV1::PreservationPrepared) => {
                CheckoutRetentionV1::PreservationAmbiguous
            }
            _ => CheckoutRetentionV1::RefusedUnderCustody,
        };
        let retention = from_barrier.max(from_record);
        let mut map = map.lock().await;
        match map.get(session.as_str()) {
            // The reservation was popped by `entry_for_cleanup`; re-insert so an owner survives.
            None => {
                map.insert(
                    session.as_str().to_owned(),
                    WtState::Retained {
                        entry: entry.clone(),
                        retention,
                    },
                );
                notify.notify_waiters();
            }
            Some(WtState::Ready(_)) if retention != CheckoutRetentionV1::RefusedUnderCustody => {
                map.insert(
                    session.as_str().to_owned(),
                    WtState::Retained {
                        entry: entry.clone(),
                        retention,
                    },
                );
                notify.notify_waiters();
            }
            // An existing `Retained` keeps the STRONGEST retention of the two (repair RE-6 made
            // this true; it was previously only claimed). A second refusal can carry better
            // knowledge than the first — a barrier that came back `Ambiguous` and then settled on
            // a later flight is exactly that — and silently keeping the older, weaker label would
            // make the configure refusal message and any future reader understate what is known.
            Some(WtState::Retained {
                entry: current,
                retention: recorded,
            }) if retention > *recorded => {
                let entry = current.clone();
                map.insert(
                    session.as_str().to_owned(),
                    WtState::Retained { entry, retention },
                );
            }
            // An existing `Ready` (live-protected) stays reusable; a `Reserving` entry belongs to
            // a configure that is still running and must not be stolen.
            Some(_) => {}
        }
    }
}

impl WorktreeBackend {
    async fn configure_bound_inner_at(
        &self,
        session: &SessionId,
        spec: &BoundSessionSpecV1,
        worktree_path: &str,
    ) -> Result<(), BridgeError> {
        if spec.session.cwd.as_ref().map(SessionCwd::as_str) != Some(worktree_path) {
            return Err(BridgeError::ConfigMismatch {
                field: "bound session cwd",
            });
        }
        self.inner.configure_bound_session(session, spec).await
    }

    /// Materialize the checkout under whichever record regime this spec routes.
    ///
    /// Folded into one step because both V2 legs already shared one rollback: `provider.add`
    /// failure and `write_sidecar` failure ran byte-identical recovery at the call site.
    async fn materialize_checkout(
        &self,
        session: &SessionId,
        spec: &BoundSessionSpecV1,
        resolved: &ResolvedWorktree,
    ) -> Result<(WtCustodyV1, Option<Box<ProtectedCheckoutV1>>), BridgeError> {
        let Some(custody) = spec.custody() else {
            // ---- V2: unchanged, in its original order ----
            let common_dir = self
                .provider
                .add(&resolved.canonical_source, &resolved.worktree_path)
                .await?;
            write_sidecar(&WorktreeSidecar {
                canonical_source: resolved.canonical_source.clone(),
                common_dir,
                worktree_path: resolved.worktree_path.clone(),
                owner: self.cfg.owner.clone(),
                run_id: self.identity.run_id.clone(),
                host: self.identity.host.clone(),
                lease: self.identity.lease.clone(),
            })?;
            return Ok((WtCustodyV1::Legacy, None));
        };
        self.materialize_under_custody(session, custody.clone(), resolved)
            .await
    }

    /// Claim and detach the V3 materialization before the first filesystem effect. The returned
    /// receiver observes the independently owned runner; dropping it cannot abort its custody
    /// publication, provider add, map projection, or terminal record.
    async fn materialize_under_custody(
        &self,
        session: &SessionId,
        custody: bridge_core::execution_policy::BoundWorktreeCustodyV1,
        resolved: &ResolvedWorktree,
    ) -> Result<(WtCustodyV1, Option<Box<ProtectedCheckoutV1>>), BridgeError> {
        // This preflight is effect-free. A refusing provider gets no preparation claim, no
        // companion record, no custody record, and no add.
        if !self.provider.supports_custody_add() {
            return Err(BridgeError::ConfigInvalid {
                reason: "worktree provider does not implement the R2f1b custody-aware add".into(),
            });
        }
        let session_key = session.as_str().to_owned();
        #[cfg(test)]
        let preparation_bound = self
            .preparation_test_bound
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        #[cfg(test)]
        let flight = Arc::new(MaterializationPreparationFlightV1::claim(
            self.preparation_test_hooks.clone(),
            preparation_bound,
        )?);
        #[cfg(not(test))]
        let flight = Arc::new(MaterializationPreparationFlightV1::claim()?);
        let journal = Arc::new(PreparationFlightJournalV1::new(
            self.preparation_control_root.clone(),
            &resolved.worktree_path,
            flight.id().clone(),
        )?);
        flight.set_journal(journal.clone());
        let active_flight = Arc::new(ActivePreparationFlightV1::new(flight.clone()));
        {
            let mut flights = self
                .preparation_flights
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if flights.contains_key(&session_key) {
                return Err(BridgeError::AgentOverloaded);
            }
            flights.insert(session_key.clone(), active_flight.clone());
        }
        flight.begin_operation(PreparationOperationV1::JournalOpenPublish);
        let root_pin_claimed = self
            .preparation_control_root
            .begin_pin_after_owner_published();
        if root_pin_claimed {
            let root_owner = self.preparation_control_root.clone();
            std::mem::drop(tokio::task::spawn_blocking(move || {
                let _ = root_owner.open_claimed_for_session_admission();
            }));
        }

        let caller_guard = flight.caller_guard();
        let provider = self.provider.clone();
        let map = self.map.clone();
        let flights = self.preparation_flights.clone();
        let recovery_flights = self.preparation_recovery_flights.clone();
        let resolved = ResolvedWorktree {
            canonical_source: resolved.canonical_source.clone(),
            worktree_path: resolved.worktree_path.clone(),
        };
        let expected_worktree_path = resolved.worktree_path.clone();
        let task_flight = flight.clone();
        let task_owner = active_flight.clone();
        let task_journal = journal.clone();
        let (result_tx, result_rx) = oneshot::channel();
        active_flight.install_result(result_tx);
        let task_root = self.preparation_control_root.clone();
        let (runner_exit_tx, runner_exit_rx) = oneshot::channel();
        let runner_exit_flights = self.preparation_flights.clone();
        let runner_exit_owner = active_flight.clone();
        let runner_exit_session = session_key.clone();
        let runner = tokio::spawn(async move {
            let mut runner_exit_guard = PreparationRunnerExitGuardV1::new(runner_exit_tx);
            let root_ready =
                tokio::task::spawn_blocking(move || task_root.pinned_root().map(|_| ()))
                    .await
                    .map_err(|_| BridgeError::StoreFailure)
                    .and_then(|result| result);
            if let Err(error) = root_ready {
                if !task_flight.begin_failure_publication() {
                    runner_exit_guard.complete();
                    return;
                }
                // Release the reservation BEFORE publishing the caller's result. Publishing
                // first lets the caller resume and retry the same session while this entry is
                // still present, so the admission check refuses it `AgentOverloaded` for a
                // flight that wrote no record and admitted no effect.
                task_owner.complete(Err(error.clone()));
                {
                    let mut active = flights.lock().unwrap_or_else(|error| error.into_inner());
                    if active
                        .get(&session_key)
                        .is_some_and(|current| Arc::ptr_eq(current, &task_owner))
                    {
                        active.remove(&session_key);
                    }
                }
                task_owner.send_result(Err(error)).await;
                runner_exit_guard.complete();
                return;
            }
            let initial = tokio::task::spawn_blocking({
                #[cfg(test)]
                let initial_flight = task_flight.clone();
                let journal = task_journal.clone();
                move || -> Result<(), BridgeError> {
                    #[cfg(test)]
                    initial_flight.block_initial_open_publish_for_test();
                    #[cfg(test)]
                    if initial_flight.fail_initial_open_parent_sync_for_test() {
                        journal.fail_next_parent_sync_for_test();
                    }
                    journal.publish(PreparationFlightStateV1::Open {}, true)
                }
            })
            .await
            .map_err(|_| BridgeError::StoreFailure)
            .and_then(|result| result);

            // A transfer may have written the first control record while initial Open was blocked.
            // It owns completion and recovery publication; this released runner must not overwrite it.
            if task_flight.transfer_owned() {
                runner_exit_guard.complete();
                return;
            }

            let result = match initial {
                Ok(()) => {
                    let journal = task_journal.clone();
                    if let Some((operation, reason)) = task_flight.expired_pre_barrier() {
                        match transfer_preparation_flight(
                            &flights,
                            &recovery_flights,
                            &session_key,
                            &task_owner,
                            operation,
                            reason,
                        )
                        .await
                        {
                            Ok(true) => {
                                runner_exit_guard.complete();
                                return;
                            }
                            Ok(false) => {}
                            Err(error) => {
                                task_owner
                                    .complete_with_result(Err(error.clone()), Err(error))
                                    .await;
                                runner_exit_guard.complete();
                                return;
                            }
                        }
                    }
                    #[cfg(test)]
                    task_flight.after_open_for_test().await;
                    task_flight.begin_operation(PreparationOperationV1::CustodyEntryPublish);
                    if let Some((operation, reason)) = task_flight.expired_pre_barrier() {
                        match transfer_preparation_flight(
                            &flights,
                            &recovery_flights,
                            &session_key,
                            &task_owner,
                            operation,
                            reason,
                        )
                        .await
                        {
                            Ok(true) => {
                                runner_exit_guard.complete();
                                return;
                            }
                            Ok(false) => {}
                            Err(error) => {
                                task_owner
                                    .complete_with_result(Err(error.clone()), Err(error))
                                    .await;
                                runner_exit_guard.complete();
                                return;
                            }
                        }
                    }
                    let caller_departed_at_add_admission = task_flight.commit_add_admission();
                    let result = if caller_departed_at_add_admission {
                        Err(BridgeError::ConfigInvalid {
                            reason: "configure caller departed before worktree add admission"
                                .into(),
                        })
                    } else {
                        #[cfg(test)]
                        task_flight.after_add_admission_for_test().await;
                        WorktreeBackend::run_materialization_under_custody(
                            provider,
                            custody,
                            resolved,
                            journal.clone(),
                            PreparationFlightRunContextV1 {
                                flights: &flights,
                                recovery_flights: &recovery_flights,
                                session_key: &session_key,
                                owner: &task_owner,
                            },
                        )
                        .await
                    };
                    match result {
                        Ok(materialized) => {
                            let projection = if materialized.0 == WtCustodyV1::Protected {
                                match &materialized.1 {
                                    None => Err(BridgeError::agent_crashed(
                                        "protected preparation flight omitted retained identities",
                                    )),
                                    Some(protection) => {
                                        let mut entries = map.lock().await;
                                        match entries.get_mut(&session_key) {
                                            Some(WtState::Reserving { entry, .. })
                                            | Some(WtState::Ready(entry))
                                            | Some(WtState::Retained { entry, .. })
                                                if entry.worktree_path == expected_worktree_path =>
                                            {
                                                entry.custody = WtCustodyV1::Protected;
                                                entry.protection = Some(protection.clone());
                                                Ok(())
                                            }
                                            Some(_) => Err(BridgeError::agent_crashed(
                                                "preparation flight map ownership changed before projection",
                                            )),
                                            None => Err(BridgeError::agent_crashed(
                                                "committed preparation flight lost its map entry before projection",
                                            )),
                                        }
                                    }
                                }
                            } else {
                                Ok(())
                            };
                            match projection {
                                Ok(()) => {
                                    let settled = PreparationFlightStateV1::Settled {};
                                    debug_assert!(preparation_state_is_terminal(&settled));
                                    publish_preparation_state(
                                        journal,
                                        task_flight.clone(),
                                        settled,
                                        false,
                                    )
                                    .await
                                    .map(|()| materialized)
                                }
                                Err(error) => Err(error),
                            }
                        }
                        Err(error) => {
                            let phase = task_flight.phase();
                            if phase == PreparationPublicationPhaseV1::FailurePublishing {
                                return;
                            }
                            if phase == PreparationPublicationPhaseV1::TransferPublishing
                                || (phase == PreparationPublicationPhaseV1::Preparing
                                    && !task_flight.begin_failure_publication())
                            {
                                Err(error)
                            } else {
                                let failed = if caller_departed_at_add_admission {
                                    preparation_caller_departed_failure_state()
                                } else {
                                    preparation_failure_state()
                                };
                                debug_assert!(preparation_state_is_terminal(&failed));
                                match publish_preparation_state(
                                    journal,
                                    task_flight.clone(),
                                    failed,
                                    false,
                                )
                                .await
                                {
                                    Ok(()) => Err(error),
                                    Err(publication_error) => Err(publication_error),
                                }
                            }
                        }
                    }
                }
                Err(error) => {
                    let phase = task_flight.phase();
                    if phase == PreparationPublicationPhaseV1::FailurePublishing {
                        return;
                    }
                    if phase == PreparationPublicationPhaseV1::TransferPublishing
                        || (phase == PreparationPublicationPhaseV1::Preparing
                            && !task_flight.begin_failure_publication())
                    {
                        Err(error)
                    } else {
                        let failed = preparation_failure_state();
                        match publish_preparation_state(
                            task_journal.clone(),
                            task_flight.clone(),
                            failed,
                            false,
                        )
                        .await
                        {
                            Ok(()) => Err(error),
                            Err(publication_error) => Err(publication_error),
                        }
                    }
                }
            };
            if task_flight.transfer_owned() {
                runner_exit_guard.complete();
                return;
            }
            let completion = if task_flight.has_durable_terminal() {
                Ok(())
            } else {
                Err(result.as_ref().err().cloned().unwrap_or_else(|| {
                    BridgeError::agent_crashed(
                        "preparation flight completed without a durable terminal record",
                    )
                }))
            };
            task_owner
                .complete_with_result(completion.clone(), result)
                .await;
            if completion.is_ok() {
                let mut active = flights.lock().unwrap_or_else(|error| error.into_inner());
                if active
                    .get(&session_key)
                    .is_some_and(|current| Arc::ptr_eq(current, &task_owner))
                {
                    active.remove(&session_key);
                }
            }
            runner_exit_guard.complete();
        });
        active_flight.install_runner(runner);
        tokio::spawn(async move {
            if runner_exit_rx.await.is_ok() {
                terminalize_preparation_runner_exit(
                    runner_exit_flights,
                    runner_exit_session,
                    runner_exit_owner,
                )
                .await;
            }
        });
        let result = result_rx.await.map_err(|_| {
            BridgeError::agent_crashed("materialization preparation flight ended without a result")
        })?;
        caller_guard.disarm();
        result
    }

    /// The V3 writer's control flow (§2.5). Ordering is the property, so it is stated once here
    /// and nowhere else:
    ///
    /// 1. enter both cells + pin the root, publish `ProtectionPrepared` (no-replace) + parent
    ///    sync, replace `Materializing` + parent sync — **all before any provider effect**;
    /// 2. `add_under_custody`, which never reaches `cleanup_failed_add`;
    /// 3. success → capture the four identities by descriptor → replace `LiveProtected`;
    ///    failure → replace `PreservationUnknown{materialization_inflight}`, target untouched.
    ///
    /// The custody cells are held across the add on purpose: the record must stay this
    /// custodian's for the whole window in which the checkout is half-made. The add itself never
    /// takes a custody cell, so this cannot deadlock.
    async fn run_materialization_under_custody(
        provider: Arc<dyn WorktreeProvider>,
        custody: bridge_core::execution_policy::BoundWorktreeCustodyV1,
        resolved: ResolvedWorktree,
        journal: Arc<PreparationFlightJournalV1>,
        context: PreparationFlightRunContextV1<'_>,
    ) -> Result<(WtCustodyV1, Option<Box<ProtectedCheckoutV1>>), BridgeError> {
        let flight = context.owner.flight.clone();
        let worktree_root = Path::new(&resolved.worktree_path)
            .parent()
            .ok_or(BridgeError::ConfigMismatch {
                field: "bound worktree target has no enclosing root",
            })?
            .to_path_buf();
        let worktree_path = resolved.worktree_path.clone();
        let canonical_source = resolved.canonical_source.clone();

        // Blocking: every step is descriptor-level filesystem work behind two blocking file
        // locks. `custody_lock.rs` requires offloading, and the pinned root and both guards are
        // `Send`, so the custodian moves back out.
        let custody_result = tokio::task::spawn_blocking({
            let worktree_path = worktree_path.clone();
            let custody_flight = flight.clone();
            move || -> Result<WorktreeCustodianV1, CustodyWriteRefusalV1> {
                #[cfg(test)]
                custody_flight.block_custody_sync_for_test();
                if custody_flight.transfer_owned() {
                    return Err(CustodyWriteRefusalV1::Failed(
                        "preparation transferred before custody entry".to_owned(),
                    ));
                }
                let custodian =
                    WorktreeCustodianV1::enter(&worktree_root, &worktree_path, custody)?;
                custodian.publish_protection_prepared()?;
                custodian.replace_materializing()?;
                Ok(custodian)
            }
        })
        .await
        .map_err(|error| {
            BridgeError::agent_crashed(format!("custody preparation task failed: {error}"))
        })?;

        // The post-return sample closes the slow-return window: a custody operation that crossed
        // the action bound may transfer, but neither terminal state nor a provider effect may be
        // admitted after that transfer wins.
        if let Some((operation, reason)) = flight.expired_pre_barrier() {
            let transferred = transfer_preparation_flight(
                context.flights,
                context.recovery_flights,
                context.session_key,
                context.owner,
                operation,
                reason,
            )
            .await?;
            if transferred || flight.transfer_owned() {
                return Err(BridgeError::ConfigInvalid {
                    reason: "preparation transferred before custody effect admission".into(),
                });
            }
        }
        let custodian = custody_result.map_err(custody_write_error)?;
        if !flight.begin_barrier_publication() {
            return Err(BridgeError::ConfigInvalid {
                reason: "preparation transferred before barrier publication".into(),
            });
        }
        publish_preparation_state(
            journal.clone(),
            flight.clone(),
            PreparationFlightStateV1::BarrierSynced {},
            false,
        )
        .await?;
        flight.begin_operation(PreparationOperationV1::IdentityCapture);

        // A runtime `Err` here (a git spawn failure, say) is NOT allowed to propagate raw: the
        // record is already `Materializing`, and returning without settling would leave a durable
        // live state for a materialization that is over. Normalize it into the same classified
        // failure the settlement arm already handles, with the most protective answers available:
        // the target is Unproven (so it is treated as present and never touched) and registration
        // is unproven (so no definite locator is invented from an operation that never reported).
        let outcome = match provider
            .add_under_custody(&canonical_source, &worktree_path)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => CustodyAddOutcomeV1::Failed(crate::provider::CustodyAddFailureV1 {
                reason: format!("custody-aware add failed before reporting an outcome: {error:?}"),
                target: CustodyAddTargetV1::Unproven,
                common_dir: None,
                recovery_locator: crate::custody::RecoveryLocatorV1::RegistrationUnproven {},
            }),
        };
        #[cfg(test)]
        flight.after_add_for_test().await;

        let root_path = custodian.worktree_root().to_string_lossy().into_owned();
        let binding = custodian.binding().clone();
        type MaterializedV1 = (WtCustodyV1, Option<Box<ProtectedCheckoutV1>>);
        tokio::task::spawn_blocking(move || -> Result<MaterializedV1, CustodyWriteRefusalV1> {
            match outcome {
                CustodyAddOutcomeV1::Materialized { common_dir } => {
                    let identities = MaterializedIdentitiesV1 {
                        source: observed_identity(&canonical_source),
                        root: observed_identity(&root_path),
                        worktree: observed_identity(&worktree_path),
                        common_dir: observed_identity(&common_dir),
                    };
                    custodian.replace_live_protected(&identities)?;
                    // SUCCESS-PATH IDENTITY RETENTION (2b2 opus S-9 / sol S-3, slice 2c1 P7).
                    // `LiveProtected` forbids a claim, so these four identities were previously
                    // observed and then dropped on the floor. They are the ONLY evidence that can
                    // later distinguish "the objects we materialized" from "whatever now occupies
                    // those paths", so they are retained on the mapped entry and reverified by
                    // descriptor at claim-mint time.
                    Ok((
                        WtCustodyV1::Protected,
                        Some(Box::new(ProtectedCheckoutV1 {
                            binding,
                            identities,
                            // The add reported `Materialized`, which is git-level proof the linked
                            // worktree is registered with its common dir. Retained here because
                            // nothing re-probes registration at preservation time.
                            locator: crate::custody::RecoveryLocatorV1::RegisteredWorktree {},
                        })),
                    ))
                }
                CustodyAddOutcomeV1::Failed(failure) => {
                    // §5.7 row 4 / §5.1: an unresolved materialization is published unknown and
                    // the target is NEVER deleted — including when the target is provably absent,
                    // where the record is simply retained rather than reclaimed (the
                    // `Materializing -> UnusedSettled` edge is not in 2a's frozen transition
                    // table, and minting a marker removal is not this slice's authority).
                    let identities = MaterializedIdentitiesV1 {
                        source: observed_identity(&canonical_source),
                        root: observed_identity(&root_path),
                        worktree: match failure.target {
                            CustodyAddTargetV1::ProvablyAbsent => planned_identity(&worktree_path),
                            _ => observed_identity(&worktree_path),
                        },
                        // No observed common dir: record the PLAN-DERIVED common-dir path, not
                        // the source repo (repair R7). `<source>/.git` is what the common dir of a
                        // linked worktree is, so a degraded identity there is a true statement
                        // about the right object; naming the source repo instead made the claim
                        // assert that the source directory IS the common dir, which is false and
                        // would send an R2f2 consumer to the wrong object.
                        common_dir: match &failure.common_dir {
                            Some(path) => observed_identity(path),
                            None => planned_identity(
                                &Path::new(&canonical_source).join(".git").to_string_lossy(),
                            ),
                        },
                    };
                    custodian.replace_preservation_unknown(
                        PreservationReasonV1::MaterializationInFlight,
                        &identities,
                        failure.recovery_locator,
                        wall_clock_ms(),
                    )?;
                    Err(CustodyWriteRefusalV1::Failed(failure.reason))
                }
            }
        })
        .await
        .map_err(|error| {
            BridgeError::agent_crashed(format!("custody settlement task failed: {error}"))
        })?
        .map_err(custody_write_error)
    }

    async fn configure_bound_resolved_with_admission(
        &self,
        session: &SessionId,
        spec: &BoundSessionSpecV1,
        resolved: ResolvedWorktree,
        mut admission: ConfigureAdmission<'_>,
    ) -> Result<(), BridgeError> {
        let key = session.as_str().to_string();
        let reservation_entry = WtEntry {
            canonical_source: resolved.canonical_source.clone(),
            worktree_path: resolved.worktree_path.clone(),
            // Legacy: a reservation precedes materialization, so no custody evidence exists yet.
            // The disk arm of the deletion gate still applies to this entry.
            custody: WtCustodyV1::Legacy,
            protection: None,
        };
        let admission_cell = admission.cell.clone();
        let claim;

        loop {
            let map_changed = self.notify.notified();
            let configure_changed = admission_cell.configure_settled.notified();
            let mut map = self.map.lock().await;
            match map.get(session.as_str()) {
                // R2f1b READY-REUSE POLICY (2b1 opus S-3), enforced by an explicit arm rather
                // than a wildcard: a checkout the custody machinery is retaining — because a
                // preservation claim awaits R2f2 disposition, or because the deletion gate refused
                // and this entry is its last owner — is NOT a cwd a new session may be handed. The
                // pre-2c1 `Ready` arm validated only `canonical_source`, so it would have
                // configured a session directly on top of preserved work and let the agent write
                // over it.
                //
                // V2 is byte-identical: a legacy checkout never enters this state (it is reached
                // only from a custody-positive gate refusal or the preservation barrier), and the
                // `Ready` arm below is unchanged for both regimes.
                Some(WtState::Retained { entry, retention }) => {
                    let reason = format!(
                        "worktree checkout {} is retained under R2f1b custody ({retention:?}) and \
                         cannot be reused as a session cwd",
                        entry.worktree_path
                    );
                    drop(map);
                    return Err(BridgeError::ConfigInvalid { reason });
                }
                Some(WtState::Ready(entry)) => {
                    if entry.canonical_source != resolved.canonical_source
                        || entry.worktree_path != resolved.worktree_path
                    {
                        return Err(BridgeError::ConfigMismatch {
                            field: "bound worktree identity",
                        });
                    }
                    let worktree_path = entry.worktree_path.clone();
                    drop(map);
                    let result = self
                        .configure_bound_inner_at(session, spec, &worktree_path)
                        .await;
                    if result.is_ok() {
                        admission.retain_for_session();
                    }
                    return result;
                }
                Some(WtState::Reserving { configure, .. }) => {
                    let owner_active = admission_cell
                        .lifecycle
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .active_configures
                        .contains(configure);
                    drop(map);
                    if !owner_active {
                        admission.retain_failed_configure_cleanup();
                        drop(admission);
                        self.cleanup_session_with_sealed_admission(
                            session,
                            CleanupStrength::Release,
                            true,
                        )
                        .await?;
                        return Err(BridgeError::SessionExpired);
                    }
                    tokio::select! {
                        _ = map_changed => {}
                        _ = configure_changed => {}
                    }
                }
                None => {
                    if self.sealed.load(Ordering::SeqCst) {
                        return Err(BridgeError::SessionExpired);
                    }
                    admission.arm_cleanup_on_drop();
                    claim = self.next_claim.fetch_add(1, Ordering::Relaxed);
                    map.insert(
                        key.clone(),
                        WtState::Reserving {
                            claim,
                            configure: admission.id(),
                            entry: reservation_entry.clone(),
                        },
                    );
                    break;
                }
            }
        }

        // ---- V2/V3 fork (slice 2b2) --------------------------------------------------------
        // The ONE place the two record regimes diverge. V2 keeps its exact sequence: add, then
        // `.meta.json`. V3 inverts it — record published and parent-synced BEFORE any
        // `git worktree add` — and writes NO `.meta.json` at all, which is the rollback condition
        // (§2.2 "Record naming"; brief §4): an older binary enumerates only `*.meta.json`, so it
        // cannot name a V3 checkout, and emitting both names would hand the same checkout to the
        // legacy boot arm, which deletes.
        let (custody_kind, protection) = match self
            .materialize_checkout(session, spec, &resolved)
            .await
        {
            Ok(materialized) => materialized,
            Err(error) => {
                admission.retain_failed_configure_cleanup();
                drop(admission);
                let _ = self
                    .cleanup_session_with_sealed_admission(session, CleanupStrength::Release, true)
                    .await;
                return Err(error);
            }
        };

        // ---- CUSTODY EVIDENCE IS UPGRADED ONTO THE RESERVATION HERE (repair RD) --------------
        // Immediately after materialization and BEFORE the next await, not at the `Ready`
        // publication below. Everything between those two points — the inner configure, and the
        // cancellation window around it — used to see a `Legacy`/`None` reservation entry sitting
        // beside a durable `LiveProtected` record. The consequence was not a deletion hole (the
        // gate's DISK arm refuses on the record's presence regardless of the discriminator, and
        // 2b1 pins that): it was an EVIDENCE hole. Preservation answered
        // `NoCheckoutUnderCustody`, so the checkout was retained with no claim, and the exact
        // identities needed to mint one — observed by descriptor under the custody cell, and
        // unobtainable afterwards — were dropped on the floor. No later authority could recover
        // them, so `LiveProtected` would have been the checkout's permanent state.
        //
        // RESIDUAL WINDOW, named rather than closed: the materializing `spawn_blocking` can
        // complete and this future can be dropped before the map write lands. The record is
        // durable by then and the disk gate contains the consequence (nothing deletes it), so the
        // residual cost is the same evidence loss over a strictly smaller window. Closing it needs
        // a claimed, non-cancellable materialization flight — that is §2.5's preparation flight,
        // and it is slice 3's runner, LEDGERED not improvised.
        if custody_kind == WtCustodyV1::Protected {
            let mut map = self.map.lock().await;
            if let Some(WtState::Reserving { entry, .. }) = map.get_mut(session.as_str()) {
                if entry.worktree_path == resolved.worktree_path {
                    entry.custody = custody_kind;
                    entry.protection = protection.clone();
                }
            }
        }

        if let Err(error) = self
            .configure_bound_inner_at(session, spec, &resolved.worktree_path)
            .await
        {
            admission.retain_failed_configure_cleanup();
            drop(admission);
            let _ = self
                .cleanup_session_with_sealed_admission(session, CleanupStrength::Release, true)
                .await;
            return Err(error);
        }

        let mut map = self.map.lock().await;
        let owns_claim = matches!(
            map.get(session.as_str()),
            Some(WtState::Reserving { claim: current, .. }) if *current == claim
        );
        if owns_claim {
            let sealed = self.sealed.load(Ordering::SeqCst);
            map.insert(
                key,
                WtState::Ready(WtEntry {
                    canonical_source: resolved.canonical_source,
                    worktree_path: resolved.worktree_path,
                    custody: custody_kind,
                    protection,
                }),
            );
            self.notify.notify_waiters();
            drop(map);
            if sealed {
                admission.retain_failed_configure_cleanup();
                drop(admission);
                let _ = self
                    .cleanup_session_with_sealed_admission(session, CleanupStrength::Release, true)
                    .await;
                return Err(BridgeError::SessionExpired);
            }
            admission.retain_for_session();
            return Ok(());
        }
        drop(map);
        admission.retain_failed_configure_cleanup();
        drop(admission);
        let _ = self
            .cleanup_session_with_sealed_admission(session, CleanupStrength::Release, true)
            .await;
        self.notify.notify_waiters();
        Err(BridgeError::SessionExpired)
    }
}

async fn wait_for_cleanup_report(mut report: CleanupReportReceiver) -> CleanupReportV1 {
    loop {
        if let Some(result) = report.borrow().clone() {
            return result;
        }
        if report.changed().await.is_err() {
            return CleanupReportV1 {
                result: Err(BridgeError::agent_crashed(
                    "worktree cleanup report channel closed",
                )),
                checkout: CheckoutCleanupDispositionV1::RemovalFailed,
            };
        }
    }
}

async fn wait_for_preparation_completion(
    mut completion: watch::Receiver<Option<Result<(), BridgeError>>>,
) -> Result<(), BridgeError> {
    loop {
        if let Some(result) = completion.borrow().clone() {
            return result;
        }
        if completion.changed().await.is_err() {
            return Err(BridgeError::agent_crashed(
                "active preparation flight ended without a completion record",
            ));
        }
    }
}

async fn record_cleanup_transition(
    observer: &dyn DiagnosticObserver,
    status: bridge_core::diagnostics::PhaseStatus,
    code: &'static str,
) -> Result<(), BridgeError> {
    use bridge_core::diagnostics::{
        diagnostic_timestamp_ms, DiagnosticEvent, DiagnosticPhase, DiagnosticRedactor,
        PersistedPhaseTransition, PersistedPhaseTransitionInput,
    };

    let transition = PersistedPhaseTransition::build_static_code(
        PersistedPhaseTransitionInput {
            phase: DiagnosticPhase::Teardown,
            status,
            at_ms: diagnostic_timestamp_ms(),
            operation: None,
            code: None,
            auth: None,
        },
        Some(code),
        &DiagnosticRedactor::default(),
    )
    .map_err(|_| BridgeError::InvalidStateTransition)?;
    observer
        .record(
            DiagnosticEvent::new(transition, None)
                .map_err(|_| BridgeError::InvalidStateTransition)?,
        )
        .await
}

#[cfg(test)]
#[path = "backend_tests.rs"]
mod tests;
