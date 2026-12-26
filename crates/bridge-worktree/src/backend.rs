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

/// Exactly one pre-effect publisher owns a preparation flight. The phase is intentionally
/// sticky: a failed transfer publication remains transfer-owned debt rather than allowing a
/// barrier writer to race in and claim a different terminal outcome.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreparationPublicationPhaseV1 {
    Preparing = 0,
    TransferPublishing = 1,
    BarrierPublishing = 2,
    FailurePublishing = 3,
}

impl PreparationPublicationPhaseV1 {
    const fn as_u8(self) -> u8 {
        self as u8
    }

    fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Preparing,
            1 => Self::TransferPublishing,
            2 => Self::BarrierPublishing,
            3 => Self::FailurePublishing,
            _ => unreachable!("preparation publication phase is initialized from this enum"),
        }
    }
}

/// The pre-barrier blocking population is intentionally closed. A future slice may add a
/// blocking operation only by giving it a durable name here and placing a one-sample observation
/// on both sides of that operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreparationOperationV1 {
    JournalOpenPublish,
    CustodyEntryPublish,
    IdentityCapture,
}

impl PreparationOperationV1 {
    const fn as_str(self) -> &'static str {
        match self {
            Self::JournalOpenPublish => "journal_open_publish_sync",
            Self::CustodyEntryPublish => "custody_entry_publish_sync",
            Self::IdentityCapture => "identity_capture_sync",
        }
    }
}

/// An unarmed production flight cannot expire. Slice 4 will own production construction of this
/// carrier; this slice only permits the test seam to inject one.
#[derive(Clone, Debug)]
struct PreparationBoundV1 {
    clock: PreparationClockV1,
}

impl PreparationBoundV1 {
    fn expired_reason(
        &self,
        operation: PreparationOperationV1,
    ) -> Option<BoundedPreparationTransferReasonV1> {
        let elapsed_ms = self.clock.elapsed_ms();
        if elapsed_ms < PREPARATION_ACTION_BOUND_MS {
            return None;
        }
        BoundedPreparationTransferReasonV1::new(format!(
            "preparation action bound exceeded before prepared barrier: operation={}, \
             action_bound_ms={}, control_bound_ms={}, observed_elapsed_ms={elapsed_ms}",
            operation.as_str(),
            PREPARATION_ACTION_BOUND_MS,
            PREPARATION_CONTROL_BOUND_MS,
        ))
        .ok()
    }
}
#[derive(Clone)]
pub struct WorktreeIdentity {
    pub run_id: String,
    pub host: String,
    pub lease: String,
}

enum WtState {
    Reserving {
        claim: u64,
        configure: u64,
        entry: WtEntry,
    },
    Ready(WtEntry),
    /// The checkout is RETAINED under R2f1b custody: a cleanup refused to remove it, or the
    /// preservation barrier settled a terminal claim over it. This state exists for two reasons,
    /// both of them ledger obligations 2b1 deferred here (slice 2c1).
    ///
    /// **Ownership retention through refusal (2b1 sol-2 / D-2).** `entry_for_cleanup` POPS a
    /// `Reserving` entry before the gate runs, so a refused rollback used to lose its last
    /// in-memory owner while the checkout persisted: the cleanup cell is then evicted by the
    /// reporter (a refusal reports `Ok`), `state.entry` dies with it, and a later cleanup finds
    /// nothing to remove — ever. Re-inserting here keeps exactly one owner, so once protection
    /// lifts the next cleanup reaches exactly one provider removal.
    ///
    /// **Ready-means-reusable (2b1 opus S-3).** Re-inserting a refused reservation as `Ready` was
    /// explicitly rejected in 2b1 because `configure_session`'s `Ready` arm hands the checkout to
    /// the next session after validating only `canonical_source` — which would hand a checkout
    /// awaiting R2f2 disposition to a new session and let it write over preserved work. `Retained`
    /// is not reusable, and both configure entry points refuse it by name.
    Retained {
        entry: WtEntry,
        retention: CheckoutRetentionV1,
    },
}

/// Why a checkout is retained rather than removed. Reported, not collapsed to a bool, because a
/// live-but-protected checkout and a terminally-preserved one have different R2f1b futures: the
/// first is released by 2c2's deletion authority on a healthy workflow outcome, the second only by
/// an R2f2 disposition.
///
/// `Ord` is the "keep the strongest knowledge" rule used by [`WorktreeBackend::retain_refused_entry`],
/// in increasing order of how settled the disposition is. It is monotonic and cannot mislabel in
/// practice: `Preserved` and `PreservationUnknown` are both R2f1b-terminal and neither has an
/// outgoing edge, so a checkout can never legitimately move down this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CheckoutRetentionV1 {
    /// The deletion gate refused on custody evidence; no preservation claim was minted here.
    RefusedUnderCustody,
    /// A preservation transition returned AMBIGUOUS: the record on disk is protective either way,
    /// but which of the two states it holds is unknown to this process.
    ///
    /// **Named separately from `PreservationUnknown` (repair RE-6), because they are not the same
    /// disk state.** After an ambiguous *prepared* publication the record says
    /// `PreservationPrepared`, not `PreservationUnknown`, so labelling it the latter asserted a
    /// terminal state that is not there. It is also no longer a dead end: with repair RA a later
    /// barrier RESUMES a stranded `PreservationPrepared` to its terminal state, which is exactly
    /// why this arm must be distinguishable from one that is already terminal.
    PreservationAmbiguous,
    /// A durable `PreservationUnknown` claim exists. Terminal for R2f1b.
    PreservationUnknown,
    /// A durable `Preserved` claim exists. Terminal for R2f1b.
    Preserved,
}

#[derive(Clone)]
struct WtEntry {
    canonical_source: String,
    worktree_path: String,
    custody: WtCustodyV1,
    /// The materialization-time evidence a preservation claim is minted from (slice 2c1, P7).
    ///
    /// **Deliberately a separate field from `custody`, not a payload on
    /// [`WtCustodyV1::Protected`].** The two answer different questions and are genuinely
    /// independent: `custody` is the AUTHORITY question the deletion gate asks ("may this be
    /// deleted?") and must be answerable when no evidence was ever captured, while this is the
    /// EVIDENCE question the preservation barrier asks ("can a truthful claim be minted?"). Fusing
    /// them would make "protected, but its identities were never captured" unrepresentable — and
    /// that state is real, it is exactly what 2b1's
    /// `the_discriminator_alone_refuses_deletion_with_no_record_on_disk` exercises, and the
    /// fail-closed answer there is *refuse the deletion AND refuse to mint a claim*, not one or
    /// the other.
    protection: Option<Box<ProtectedCheckoutV1>>,
}

type MaterializationResultV1 = Result<(WtCustodyV1, Option<Box<ProtectedCheckoutV1>>), BridgeError>;

/// One durable snapshot of the materialization preparation flight. It is deliberately a
/// companion to the custody record: preparation owns the runner lifecycle while custody remains
/// the sole authority for checkout state transitions.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PreparationFlightRecordV1 {
    schema_version: u16,
    flight_id: PreparationFlightIdV1,
    state: PreparationFlightStateV1,
}

/// The in-process claim is made before the detached task can perform a filesystem effect. The
/// durable companion record below is the cross-process truth; this mutex only lets the owner
/// retain an exact state while a caller drops its observer future.
struct MaterializationPreparationFlightV1 {
    id: PreparationFlightIdV1,
    state: StdMutex<PreparationFlightStateV1>,
    bound: Option<PreparationBoundV1>,
    operation: StdMutex<Option<PreparationOperationV1>>,
    journal: StdMutex<Option<Arc<PreparationFlightJournalV1>>>,
    phase: AtomicU8,
    /// The observing configure future owns the only guard that can set this flag. The detached
    /// runner samples it exactly once between durable Open and add admission; after that sample,
    /// caller departure cannot cancel a committed materialization.
    caller_departed: Arc<AtomicU8>,
    #[cfg(test)]
    hooks: Arc<PreparationFlightTestHooks>,
}

struct PreparationFlightCallerGuardV1 {
    caller_departed: Arc<AtomicU8>,
    armed: bool,
}

impl PreparationFlightCallerGuardV1 {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for PreparationFlightCallerGuardV1 {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.caller_departed.compare_exchange(
                PREPARATION_CALLER_PRESENT,
                PREPARATION_CALLER_DEPARTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }
}

/// A detached runner may panic or be aborted after its result sender has been installed in the
/// active owner. The exit guard makes that failure observable to a backend-owned terminalizer;
/// otherwise the retained sender would leave configure waiting forever.
struct PreparationRunnerExitGuardV1 {
    exit: Option<oneshot::Sender<()>>,
    completed: bool,
}

impl PreparationRunnerExitGuardV1 {
    fn new(exit: oneshot::Sender<()>) -> Self {
        Self {
            exit: Some(exit),
            completed: false,
        }
    }

    fn complete(&mut self) {
        self.completed = true;
    }
}

impl Drop for PreparationRunnerExitGuardV1 {
    fn drop(&mut self) {
        if !self.completed {
            if let Some(exit) = self.exit.take() {
                let _ = exit.send(());
            }
        }
    }
}

impl MaterializationPreparationFlightV1 {
    fn claim(
        #[cfg(test)] hooks: Arc<PreparationFlightTestHooks>,
        #[cfg(test)] bound: Option<PreparationBoundV1>,
    ) -> Result<Self, BridgeError> {
        #[cfg(not(test))]
        let bound = None;
        Ok(Self {
            id: PreparationFlightIdV1::mint()?,
            state: StdMutex::new(PreparationFlightStateV1::Open {}),
            bound,
            operation: StdMutex::new(None),
            journal: StdMutex::new(None),
            phase: AtomicU8::new(PreparationPublicationPhaseV1::Preparing.as_u8()),
            caller_departed: Arc::new(AtomicU8::new(PREPARATION_CALLER_PRESENT)),
            #[cfg(test)]
            hooks,
        })
    }

    fn id(&self) -> &PreparationFlightIdV1 {
        &self.id
    }

    fn record(&self, state: PreparationFlightStateV1) {
        *self.state.lock().unwrap_or_else(|error| error.into_inner()) = state;
    }

    fn begin_operation(&self, operation: PreparationOperationV1) {
        *self
            .operation
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(operation);
    }

    fn set_journal(&self, journal: Arc<PreparationFlightJournalV1>) {
        *self
            .journal
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(journal);
    }

    fn expired_pre_barrier(
        &self,
    ) -> Option<(PreparationOperationV1, BoundedPreparationTransferReasonV1)> {
        if self.phase.load(Ordering::Acquire) != PreparationPublicationPhaseV1::Preparing.as_u8() {
            return None;
        }
        let operation = (*self
            .operation
            .lock()
            .unwrap_or_else(|error| error.into_inner()))?;
        let bound = self.bound.as_ref()?;
        bound
            .expired_reason(operation)
            .map(|reason| (operation, reason))
    }

    fn begin_transfer(&self) -> bool {
        self.phase
            .compare_exchange(
                PreparationPublicationPhaseV1::Preparing.as_u8(),
                PreparationPublicationPhaseV1::TransferPublishing.as_u8(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn transfer_owned(&self) -> bool {
        self.phase.load(Ordering::Acquire)
            == PreparationPublicationPhaseV1::TransferPublishing.as_u8()
    }

    fn phase(&self) -> PreparationPublicationPhaseV1 {
        PreparationPublicationPhaseV1::from_u8(self.phase.load(Ordering::Acquire))
    }

    fn begin_failure_publication(&self) -> bool {
        self.phase
            .compare_exchange(
                PreparationPublicationPhaseV1::Preparing.as_u8(),
                PreparationPublicationPhaseV1::FailurePublishing.as_u8(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn begin_barrier_publication(&self) -> bool {
        if self
            .phase
            .compare_exchange(
                PreparationPublicationPhaseV1::Preparing.as_u8(),
                PreparationPublicationPhaseV1::BarrierPublishing.as_u8(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return false;
        }
        *self
            .operation
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        true
    }

    fn journal(&self) -> Option<Arc<PreparationFlightJournalV1>> {
        self.journal
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn caller_guard(&self) -> PreparationFlightCallerGuardV1 {
        PreparationFlightCallerGuardV1 {
            caller_departed: self.caller_departed.clone(),
            armed: true,
        }
    }

    /// This is the one and only cancellation observation for a claimed preparation flight. The
    /// successful compare-and-exchange IS the false sample and commits the runner in one atomic
    /// transition, so cleanup cannot observe an uncommitted gap before custody admission.
    fn commit_add_admission(&self) -> bool {
        self.caller_departed
            .compare_exchange(
                PREPARATION_CALLER_PRESENT,
                PREPARATION_CALLER_COMMITTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
    }

    fn committed(&self) -> bool {
        self.caller_departed.load(Ordering::Acquire) == PREPARATION_CALLER_COMMITTED
    }

    fn has_durable_terminal(&self) -> bool {
        preparation_state_is_terminal(&self.state.lock().unwrap_or_else(|error| error.into_inner()))
    }
}

/// Backend-owned completion for a claimed preparation flight. A normal terminal publication
/// releases the active-flight entry; a publication failure leaves its typed debt here for the
/// cleanup/retirement owner to observe. This is intentionally separate from the caller's
/// one-shot result: observer departure must not erase a nonterminal durable-record failure.
struct ActivePreparationFlightV1 {
    flight: Arc<MaterializationPreparationFlightV1>,
    completion: watch::Sender<Option<Result<(), BridgeError>>>,
    #[allow(dead_code)] // Read by T3 recovery; this slice must retain it without consuming it.
    runner: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    result: StdMutex<Option<oneshot::Sender<MaterializationResultV1>>>,
}

impl ActivePreparationFlightV1 {
    fn new(flight: Arc<MaterializationPreparationFlightV1>) -> Self {
        let (completion, _receiver) = watch::channel(None);
        Self {
            flight,
            completion,
            runner: StdMutex::new(None),
            result: StdMutex::new(None),
        }
    }

    fn completion(&self) -> watch::Receiver<Option<Result<(), BridgeError>>> {
        self.completion.subscribe()
    }

    fn install_result(&self, result: oneshot::Sender<MaterializationResultV1>) {
        *self
            .result
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(result);
    }

    fn install_runner(&self, runner: tokio::task::JoinHandle<()>) {
        *self
            .runner
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(runner);
    }

    fn complete(&self, result: Result<(), BridgeError>) {
        if self.completion.borrow().is_none() {
            self.completion.send_replace(Some(result));
        }
    }

    async fn send_result(&self, result: MaterializationResultV1) {
        if let Some(sender) = self
            .result
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            let _ = sender.send(result);
        }
        #[cfg(test)]
        self.flight.after_result_publication_for_test().await;
    }

    async fn complete_with_result(
        &self,
        completion: Result<(), BridgeError>,
        result: MaterializationResultV1,
    ) {
        self.complete(completion);
        self.send_result(result).await;
    }
}

/// The runner's transfer inputs are grouped so the custody helper keeps the exact active owner
/// coupled to the registries it may transfer into. The flight itself is always derived from that
/// owner, avoiding a mismatched flight/owner pair across the transfer-versus-barrier boundary.
struct PreparationFlightRunContextV1<'a> {
    flights: &'a Arc<StdMutex<HashMap<String, Arc<ActivePreparationFlightV1>>>>,
    recovery_flights: &'a Arc<StdMutex<HashMap<String, Arc<TransferredPreparationFlightV1>>>>,
    session_key: &'a str,
    owner: &'a Arc<ActivePreparationFlightV1>,
}

/// Recovery owns this exact active owner after a pre-effect transfer. Its `runner` field retains
/// the nonreturning operation future; no cleanup path is permitted to detach or discard it.
#[allow(dead_code)] // T3 is the first production recovery/inventory consumer.
struct TransferredPreparationFlightV1 {
    owner: Arc<ActivePreparationFlightV1>,
    operation: PreparationOperationV1,
    reason: BoundedPreparationTransferReasonV1,
}

enum PreparationControlRootStateV1 {
    Unpinned,
    Pinning,
    Pinned(Arc<PinnedDirectoryV1>),
}

struct PreparationControlRootV1 {
    path: PathBuf,
    state: StdMutex<PreparationControlRootStateV1>,
    pinned: Condvar,
    #[cfg(test)]
    hooks: Arc<PreparationFlightTestHooks>,
}

impl PreparationControlRootV1 {
    fn new(path: PathBuf, #[cfg(test)] hooks: Arc<PreparationFlightTestHooks>) -> Self {
        Self {
            path,
            state: StdMutex::new(PreparationControlRootStateV1::Unpinned),
            pinned: Condvar::new(),
            #[cfg(test)]
            hooks,
        }
    }

    fn begin_pin_after_owner_published(&self) -> bool {
        let mut held = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if matches!(&*held, PreparationControlRootStateV1::Unpinned) {
            *held = PreparationControlRootStateV1::Pinning;
            true
        } else {
            false
        }
    }

    fn open_claimed_for_session_admission(&self) -> Result<(), BridgeError> {
        #[cfg(test)]
        self.hooks.block_control_root_pin_for_test();
        let opened = PinnedDirectoryV1::open(&self.path, "preparation flight root")
            .map(Arc::new)
            .map_err(|_| BridgeError::StoreFailure);
        let mut held = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let result = match opened {
            Ok(root) if matches!(&*held, PreparationControlRootStateV1::Pinning) => {
                *held = PreparationControlRootStateV1::Pinned(root);
                Ok(())
            }
            Ok(_) => Err(BridgeError::StoreFailure),
            Err(error) => {
                *held = PreparationControlRootStateV1::Unpinned;
                Err(error)
            }
        };
        self.pinned.notify_all();
        result
    }

    fn pin_is_pending(&self) -> bool {
        matches!(
            &*self.state.lock().unwrap_or_else(|error| error.into_inner()),
            PreparationControlRootStateV1::Pinning
        )
    }

    fn pinned_root(&self) -> Result<Arc<PinnedDirectoryV1>, BridgeError> {
        let mut held = self.state.lock().unwrap_or_else(|error| error.into_inner());
        loop {
            match &*held {
                PreparationControlRootStateV1::Pinned(root) => {
                    pinned_root_unchanged(root).map_err(|_| BridgeError::StoreFailure)?;
                    return Ok(root.clone());
                }
                PreparationControlRootStateV1::Pinning => {
                    held = self
                        .pinned
                        .wait(held)
                        .unwrap_or_else(|error| error.into_inner());
                }
                PreparationControlRootStateV1::Unpinned => return Err(BridgeError::StoreFailure),
            }
        }
    }
}

/// Descriptor-safe, parent-synced companion record for one materialization flight. It is not a
/// custody transition and therefore cannot add an edge to the frozen custody table.
struct PreparationFlightJournalV1 {
    control_root: Arc<PreparationControlRootV1>,
    record_name: OsString,
    flight_id: PreparationFlightIdV1,
}

impl PreparationFlightJournalV1 {
    fn new(
        control_root: Arc<PreparationControlRootV1>,
        worktree_path: &str,
        flight_id: PreparationFlightIdV1,
    ) -> Result<Self, BridgeError> {
        let record_path = format!("{worktree_path}{PREPARATION_FLIGHT_RECORD_SUFFIX}");
        let record_name = Path::new(&record_path)
            .file_name()
            .map(OsStr::to_os_string)
            .ok_or(BridgeError::StoreFailure)?;
        Ok(Self {
            control_root,
            record_name,
            flight_id,
        })
    }

    fn root(&self) -> Result<Arc<PinnedDirectoryV1>, BridgeError> {
        self.control_root.pinned_root()
    }

    fn root_pin_is_pending(&self) -> bool {
        self.control_root.pin_is_pending()
    }

    fn publish_with_root(
        &self,
        root: &PinnedDirectoryV1,
        state: PreparationFlightStateV1,
        first: bool,
    ) -> Result<(), BridgeError> {
        let bytes = serde_json::to_vec(&PreparationFlightRecordV1 {
            schema_version: PREPARATION_FLIGHT_RECORD_SCHEMA_V1,
            flight_id: self.flight_id.clone(),
            state,
        })
        .map_err(|_| BridgeError::StoreFailure)?;
        let nonce = PreparationFlightIdV1::mint().map_err(|_| BridgeError::StoreFailure)?;
        let suffix = &nonce.as_str()[PreparationFlightIdV1::PREFIX.len()..];
        let mut staged_name = self.record_name.clone();
        staged_name.push(format!(".staging-{suffix}"));
        let staged_path = root.canonical_path().join(&staged_name);
        let mut staged = open_options_create_new_owner_private()
            .open(&staged_path)
            .map_err(|_| BridgeError::StoreFailure)?;
        staged
            .write_all(&bytes)
            .and_then(|()| staged.sync_all())
            .map_err(|_| BridgeError::StoreFailure)?;
        let source = RegularChildRefV1::new(&staged_name, &staged);
        let published = if first {
            root.publish_new_regular_child(source, &self.record_name, "preparation flight record")
        } else {
            root.replace_regular_child(source, &self.record_name, "preparation flight record")
        }
        .map_err(|_| BridgeError::StoreFailure)?;
        match published {
            CustodyPublicationV1::Durable { .. } => Ok(()),
            CustodyPublicationV1::ParentSyncAmbiguous(_)
            | CustodyPublicationV1::TargetIdentityUnverified(_)
            | CustodyPublicationV1::RenameOutcomeUnverified(_) => Err(BridgeError::StoreFailure),
        }
    }

    fn publish(&self, state: PreparationFlightStateV1, first: bool) -> Result<(), BridgeError> {
        let root = self.root()?;
        self.publish_with_root(&root, state, first)
    }

    fn decode_record(
        &self,
        file: &std::fs::File,
    ) -> Result<PreparationFlightRecordV1, BridgeError> {
        let mut existing = file.try_clone().map_err(|_| BridgeError::StoreFailure)?;
        let mut bytes = Vec::new();
        existing
            .read_to_end(&mut bytes)
            .map_err(|_| BridgeError::StoreFailure)?;
        let record: PreparationFlightRecordV1 =
            serde_json::from_slice(&bytes).map_err(|_| BridgeError::StoreFailure)?;
        if record.schema_version != PREPARATION_FLIGHT_RECORD_SCHEMA_V1
            || record.flight_id != self.flight_id
        {
            return Err(BridgeError::StoreFailure);
        }
        Ok(record)
    }

    fn publish_terminal(&self, state: PreparationFlightStateV1) -> Result<(), BridgeError> {
        let root = self.root()?;
        let exists = root
            .child_entry_exists(&self.record_name, "preparation flight record")
            .map_err(|_| BridgeError::StoreFailure)?;
        if !exists && self.publish_with_root(&root, state.clone(), true).is_ok() {
            return Ok(());
        }
        root.with_existing_regular_child_lease(
            &self.record_name,
            "preparation flight record",
            |existing| -> Result<(), BridgeError> {
                let record = self.decode_record(existing)?;
                let allowed = matches!(
                    (&record.state, &state),
                    (
                        PreparationFlightStateV1::Open {},
                        PreparationFlightStateV1::Transferred { .. }
                    ) | (
                        PreparationFlightStateV1::Open {},
                        PreparationFlightStateV1::Failed { .. }
                    ) | (
                        PreparationFlightStateV1::BarrierSynced {},
                        PreparationFlightStateV1::Settled {}
                    ) | (
                        PreparationFlightStateV1::BarrierSynced {},
                        PreparationFlightStateV1::Failed { .. }
                    )
                );
                if !allowed {
                    return Err(BridgeError::StoreFailure);
                }
                #[cfg(test)]
                self.control_root
                    .hooks
                    .block_initial_open_publish_if_armed();
                self.publish_with_root(&root, state.clone(), false)
            },
        )
        .map_err(|_| BridgeError::StoreFailure)??;
        Ok(())
    }

    #[cfg(test)]
    fn fail_next_parent_sync_for_test(&self) {
        if let Ok(root) = self.root() {
            root.fail_sync_on_nth_call_for_test(1);
        }
    }
}

fn preparation_failure_state() -> PreparationFlightStateV1 {
    PreparationFlightStateV1::Failed {
        cause: BoundedCauseV1 {
            failure_class: DiagnosticFailureClass::Persistence,
            code: DiagnosticCode::build(
                "bridge.worktree_preparation_failed",
                &DiagnosticRedactor::default(),
            )
            .expect("static preparation flight diagnostic code is valid"),
            deepest_cause: None,
            cause_truncated: false,
            evidence_overflow: false,
            dependency_set: None,
        },
    }
}

fn preparation_caller_departed_failure_state() -> PreparationFlightStateV1 {
    PreparationFlightStateV1::Failed {
        cause: BoundedCauseV1 {
            failure_class: DiagnosticFailureClass::Canceled,
            code: DiagnosticCode::build(
                "bridge.worktree_preparation_caller_departed",
                &DiagnosticRedactor::default(),
            )
            .expect("static preparation flight diagnostic code is valid"),
            deepest_cause: None,
            cause_truncated: false,
            evidence_overflow: false,
            dependency_set: None,
        },
    }
}

fn preparation_state_is_terminal(state: &PreparationFlightStateV1) -> bool {
    match state {
        PreparationFlightStateV1::Open {} | PreparationFlightStateV1::BarrierSynced {} => false,
        PreparationFlightStateV1::Settled {}
        | PreparationFlightStateV1::Transferred { .. }
        | PreparationFlightStateV1::Failed { .. } => true,
    }
}

async fn publish_preparation_state(
    journal: Arc<PreparationFlightJournalV1>,
    flight: Arc<MaterializationPreparationFlightV1>,
    state: PreparationFlightStateV1,
    first: bool,
) -> Result<(), BridgeError> {
    #[cfg(test)]
    if preparation_state_is_terminal(&state) && flight.terminal_publication_fails_for_test() {
        return Err(BridgeError::StoreFailure);
    }
    let terminal = preparation_state_is_terminal(&state);
    let durable_state = state.clone();
    tokio::task::spawn_blocking(move || {
        if terminal {
            journal.publish_terminal(durable_state)
        } else {
            journal.publish(durable_state, first)
        }
    })
    .await
    .map_err(|_| BridgeError::StoreFailure)??;
    flight.record(state);
    #[cfg(test)]
    if terminal {
        flight.terminal_recorded_for_test();
    }
    #[cfg(not(test))]
    let _ = terminal;
    Ok(())
}

async fn publish_runner_exit_failure(
    journal: Arc<PreparationFlightJournalV1>,
    flight: Arc<MaterializationPreparationFlightV1>,
) -> Result<(), BridgeError> {
    publish_preparation_state(journal, flight, preparation_failure_state(), false).await
}

async fn terminalize_preparation_runner_exit(
    flights: Arc<StdMutex<HashMap<String, Arc<ActivePreparationFlightV1>>>>,
    session_key: String,
    owner: Arc<ActivePreparationFlightV1>,
) {
    match owner.flight.phase() {
        PreparationPublicationPhaseV1::TransferPublishing => return,
        PreparationPublicationPhaseV1::Preparing if !owner.flight.begin_failure_publication() => {
            return;
        }
        PreparationPublicationPhaseV1::Preparing
        | PreparationPublicationPhaseV1::FailurePublishing
        | PreparationPublicationPhaseV1::BarrierPublishing => {}
    }
    let runner_error =
        BridgeError::agent_crashed("materialization preparation runner exited unexpectedly");
    let completion = if owner.flight.has_durable_terminal() {
        Ok(())
    } else if let Some(journal) = owner.flight.journal() {
        match publish_runner_exit_failure(journal, owner.flight.clone()).await {
            Ok(()) => Ok(()),
            Err(error) => Err(error),
        }
    } else {
        Err(BridgeError::StoreFailure)
    };
    let result = Err(completion.as_ref().err().cloned().unwrap_or(runner_error));
    owner.complete_with_result(completion.clone(), result).await;
    if completion.is_ok() {
        let mut active = flights.lock().unwrap_or_else(|error| error.into_inner());
        if active
            .get(&session_key)
            .is_some_and(|current| Arc::ptr_eq(current, &owner))
        {
            active.remove(&session_key);
        }
    }
}

/// Move an expired pre-effect runner into the backend's recovery inventory.
async fn transfer_preparation_flight(
    flights: &Arc<StdMutex<HashMap<String, Arc<ActivePreparationFlightV1>>>>,
    recovery_flights: &Arc<StdMutex<HashMap<String, Arc<TransferredPreparationFlightV1>>>>,
    session_key: &str,
    owner: &Arc<ActivePreparationFlightV1>,
    operation: PreparationOperationV1,
    reason: BoundedPreparationTransferReasonV1,
) -> Result<bool, BridgeError> {
    if !owner.flight.begin_transfer() {
        return Ok(false);
    }
    let Some(journal) = owner.flight.journal() else {
        owner
            .complete_with_result(
                Err(BridgeError::StoreFailure),
                Err(BridgeError::StoreFailure),
            )
            .await;
        return Err(BridgeError::StoreFailure);
    };
    let state = PreparationFlightStateV1::Transferred {
        reason: reason.clone(),
    };
    let deferred = journal.root_pin_is_pending();
    if deferred {
        let delayed_journal = journal.clone();
        let delayed_flight = owner.flight.clone();
        let delayed_owner = owner.clone();
        std::mem::drop(tokio::spawn(async move {
            delayed_owner.complete(
                publish_preparation_state(delayed_journal, delayed_flight, state, false).await,
            );
        }));
    } else if let Err(error) =
        publish_preparation_state(journal, owner.flight.clone(), state, false).await
    {
        owner
            .complete_with_result(Err(error.clone()), Err(error.clone()))
            .await;
        return Err(error);
    }
    let recovered = Arc::new(TransferredPreparationFlightV1 {
        owner: owner.clone(),
        operation,
        reason,
    });
    let registry_moved = {
        let mut recovery = recovery_flights
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if recovery.contains_key(session_key) {
            false
        } else {
            recovery.insert(session_key.to_owned(), recovered);
            let mut active = flights.lock().unwrap_or_else(|error| error.into_inner());
            if active
                .get(session_key)
                .is_some_and(|current| Arc::ptr_eq(current, owner))
            {
                active.remove(session_key);
                true
            } else {
                recovery.remove(session_key);
                false
            }
        }
    };
    if !registry_moved {
        owner
            .complete_with_result(
                Err(BridgeError::StoreFailure),
                Err(BridgeError::StoreFailure),
            )
            .await;
        return Err(BridgeError::StoreFailure);
    }
    let result = Err(BridgeError::ConfigInvalid {
        reason: format!(
            "preparation transferred before effect admission at {}",
            operation.as_str()
        ),
    });
    if deferred {
        owner.send_result(result).await;
    } else {
        owner.complete_with_result(Ok(()), result).await;
    }
    Ok(true)
}
/// How long a blocking test gate waits to be released before giving up and proceeding.
///
/// These gates park a blocking-pool thread until the test releases them. If the test panics
/// FIRST — an assertion failure, or a `remove_dir` that returns `ENOTEMPTY` — the unwind drops
/// the runtime and `BlockingPool::shutdown` joins the parked thread forever, so a clean red
/// becomes an unbounded hang with the test binary at 0% CPU. That turned one 3d-T2 assertion
/// failure into a 3-hour CI verify before anyone learned what had failed.
///
/// The bound is orders of magnitude above any legitimate hold (tests hold these gates across a
/// few assertions), so it never changes the behavior of a passing test. It only converts "hang
/// forever" into "proceed, and let the real failure surface".
#[cfg(test)]
const TEST_GATE_RELEASE_BOUND: Duration = Duration::from_secs(30);

/// Wait for a blocking test gate's release flag, bounded by [`TEST_GATE_RELEASE_BOUND`].
/// Wait for a gate's release, bounded, recording a timeout on the OWNING hooks instance.
///
/// Releasing the blocking thread is necessary — otherwise runtime drop hangs — but releasing it
/// SILENTLY lets a test pass for the wrong reason. Concretely, in
/// `terminal_replacement_serializes_exact_open_writers`, if the controller stalls past the bound
/// the first writer publishes its terminal and drops its lease; the second writer then gets the
/// expected `StoreFailure` because the record is already terminal, NOT because it contended — and
/// every assertion still passes, with the serialization schedule never exercised.
///
/// The record lives on the hooks instance, NOT in a process-global: tests run in parallel, each
/// with its own hooks, so a global would let one test's timeout fail whichever test dropped first
/// while the owning test passed — an attribution bug inside an attribution fix.
#[cfg(test)]
fn await_test_gate_release(
    timed_out: &StdMutex<Option<String>>,
    released: &StdMutex<bool>,
    release: &Condvar,
    gate: &str,
) {
    // ONE absolute deadline. Passing the full bound to each `wait_timeout` would restart the
    // clock on every spurious wakeup, so the "bound" could be extended indefinitely.
    let deadline = std::time::Instant::now() + TEST_GATE_RELEASE_BOUND;
    let mut held = released.lock().unwrap_or_else(|error| error.into_inner());
    while !*held {
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            *timed_out.lock().unwrap_or_else(|error| error.into_inner()) = Some(gate.to_owned());
            eprintln!(
                "test gate `{gate}` was never released within {TEST_GATE_RELEASE_BOUND:?} — \
                 releasing the blocking thread so the real failure can surface; the owning test \
                 will fail on this record"
            );
            return;
        };
        let (next, _timeout) = release
            .wait_timeout(held, remaining)
            .unwrap_or_else(|error| error.into_inner());
        held = next;
    }
}

#[cfg(test)]
impl Drop for PreparationFlightTestHooks {
    fn drop(&mut self) {
        // Never panic while already unwinding: the test's own failure is the better diagnostic.
        if std::thread::panicking() {
            return;
        }
        let timed_out = self
            .timed_out_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(gate) = timed_out {
            panic!(
                "test gate `{gate}` blew its {TEST_GATE_RELEASE_BOUND:?} deadline; the gated \
                 schedule was NOT exercised, so this test's result is not evidence"
            );
        }
    }
}

#[cfg(test)]
#[derive(Default)]
struct PreparationFlightTestHooks {
    /// Set when one of this instance's gates blew its deadline; asserted on drop.
    timed_out_gate: StdMutex<Option<String>>,
    open_count: AtomicUsize,
    open: Notify,
    pause_after_open: AtomicBool,
    release_after_open: Notify,
    fail_initial_open_parent_sync: AtomicBool,
    block_initial_open_publish: AtomicBool,
    initial_open_publish_entered_count: AtomicUsize,
    initial_open_publish_entered: Notify,
    initial_open_publish_released: StdMutex<bool>,
    initial_open_publish_release: Condvar,
    block_control_root_pin: AtomicBool,
    control_root_pin_entered_count: AtomicUsize,
    control_root_pin_entered: Notify,
    control_root_pin_released: StdMutex<bool>,
    control_root_pin_release: Condvar,
    result_publication_count: AtomicUsize,
    result_published: Notify,
    pause_after_result_publication: AtomicBool,
    release_after_result_publication: Notify,
    add_admission_count: AtomicUsize,
    add_admission: Notify,
    pause_after_add_admission: AtomicBool,
    release_after_add_admission: Notify,
    add_count: AtomicUsize,
    add: Notify,
    pause_after_add: AtomicBool,
    release_after_add: Notify,
    terminal_count: AtomicUsize,
    terminal: Notify,
    fail_terminal_publication: AtomicBool,
    block_custody_sync: AtomicBool,
    custody_sync_entered_count: AtomicUsize,
    custody_sync_entered: Notify,
    custody_sync_released: StdMutex<bool>,
    custody_sync_release: Condvar,
}

#[cfg(test)]
impl PreparationFlightTestHooks {
    async fn after_open(&self) {
        self.open_count.fetch_add(1, Ordering::SeqCst);
        self.open.notify_waiters();
        if self.pause_after_open.swap(false, Ordering::SeqCst) {
            self.release_after_open.notified().await;
        }
    }

    fn take_initial_open_parent_sync_failure(&self) -> bool {
        self.fail_initial_open_parent_sync
            .swap(false, Ordering::SeqCst)
    }

    fn arm_nonreturning_initial_open_publish(&self) {
        *self
            .initial_open_publish_released
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = false;
        self.block_initial_open_publish
            .store(true, Ordering::SeqCst);
    }

    fn block_initial_open_publish_if_armed(&self) {
        if self
            .block_initial_open_publish
            .swap(false, Ordering::SeqCst)
        {
            self.initial_open_publish_entered_count
                .fetch_add(1, Ordering::SeqCst);
            self.initial_open_publish_entered.notify_waiters();
            await_test_gate_release(
                &self.timed_out_gate,
                &self.initial_open_publish_released,
                &self.initial_open_publish_release,
                "initial_open_publish",
            );
        }
    }

    async fn wait_for_initial_open_publish(&self) {
        while self
            .initial_open_publish_entered_count
            .load(Ordering::SeqCst)
            == 0
        {
            self.initial_open_publish_entered.notified().await;
        }
    }

    fn release_initial_open_publish(&self) {
        *self
            .initial_open_publish_released
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = true;
        self.initial_open_publish_release.notify_all();
    }

    fn arm_nonreturning_control_root_pin(&self) {
        *self
            .control_root_pin_released
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = false;
        self.block_control_root_pin.store(true, Ordering::SeqCst);
    }

    fn block_control_root_pin_for_test(&self) {
        if self.block_control_root_pin.swap(false, Ordering::SeqCst) {
            self.control_root_pin_entered_count
                .fetch_add(1, Ordering::SeqCst);
            self.control_root_pin_entered.notify_waiters();
            await_test_gate_release(
                &self.timed_out_gate,
                &self.control_root_pin_released,
                &self.control_root_pin_release,
                "control_root_pin",
            );
        }
    }

    async fn wait_for_control_root_pin(&self) {
        while self.control_root_pin_entered_count.load(Ordering::SeqCst) == 0 {
            self.control_root_pin_entered.notified().await;
        }
    }

    fn release_control_root_pin(&self) {
        *self
            .control_root_pin_released
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = true;
        self.control_root_pin_release.notify_all();
    }

    async fn after_result_publication(&self) {
        self.result_publication_count.fetch_add(1, Ordering::SeqCst);
        self.result_published.notify_waiters();
        if self
            .pause_after_result_publication
            .swap(false, Ordering::SeqCst)
        {
            self.release_after_result_publication.notified().await;
        }
    }

    async fn wait_for_result_publication(&self) {
        while self.result_publication_count.load(Ordering::SeqCst) == 0 {
            self.result_published.notified().await;
        }
    }

    async fn after_add_admission(&self) {
        self.add_admission_count.fetch_add(1, Ordering::SeqCst);
        self.add_admission.notify_waiters();
        if self.pause_after_add_admission.swap(false, Ordering::SeqCst) {
            self.release_after_add_admission.notified().await;
        }
    }

    async fn after_add(&self) {
        self.add_count.fetch_add(1, Ordering::SeqCst);

        self.add.notify_waiters();
        if self.pause_after_add.swap(false, Ordering::SeqCst) {
            self.release_after_add.notified().await;
        }
    }

    fn arm_nonreturning_custody_sync(&self) {
        *self
            .custody_sync_released
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = false;
        self.block_custody_sync.store(true, Ordering::SeqCst);
    }

    fn block_custody_sync_if_armed(&self) {
        if self.block_custody_sync.swap(false, Ordering::SeqCst) {
            self.custody_sync_entered_count
                .fetch_add(1, Ordering::SeqCst);
            self.custody_sync_entered.notify_waiters();
            await_test_gate_release(
                &self.timed_out_gate,
                &self.custody_sync_released,
                &self.custody_sync_release,
                "custody_sync",
            );
        }
    }

    async fn wait_for_custody_sync(&self) {
        while self.custody_sync_entered_count.load(Ordering::SeqCst) == 0 {
            self.custody_sync_entered.notified().await;
        }
    }

    fn release_custody_sync(&self) {
        *self
            .custody_sync_released
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = true;
        self.custody_sync_release.notify_all();
    }

    fn terminal_publication_fails(&self) -> bool {
        self.fail_terminal_publication.load(Ordering::SeqCst)
    }

    fn terminal_recorded(&self) {
        self.terminal_count.fetch_add(1, Ordering::SeqCst);
        self.terminal.notify_waiters();
    }

    async fn wait_for_open(&self) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.open_count.load(Ordering::SeqCst) == 0 {
                let notified = self.open.notified();
                if self.open_count.load(Ordering::SeqCst) == 0 {
                    notified.await;
                }
            }
        })
        .await
        .expect("preparation test timed out waiting for durable Open");
    }

    async fn wait_for_add_admission(&self) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.add_admission_count.load(Ordering::SeqCst) == 0 {
                let notified = self.add_admission.notified();
                if self.add_admission_count.load(Ordering::SeqCst) == 0 {
                    notified.await;
                }
            }
        })
        .await
        .expect("preparation test timed out waiting for committed add admission");
    }

    async fn wait_for_add(&self) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.add_count.load(Ordering::SeqCst) == 0 {
                let notified = self.add.notified();
                if self.add_count.load(Ordering::SeqCst) == 0 {
                    notified.await;
                }
            }
        })
        .await
        .expect("preparation test timed out waiting for custody-aware add");
    }

    async fn wait_for_terminal(&self) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.terminal_count.load(Ordering::SeqCst) == 0 {
                let notified = self.terminal.notified();
                if self.terminal_count.load(Ordering::SeqCst) == 0 {
                    notified.await;
                }
            }
        })
        .await
        .expect("preparation test timed out waiting for terminal publication");
    }
}

#[cfg(test)]
impl MaterializationPreparationFlightV1 {
    async fn after_open_for_test(&self) {
        self.hooks.after_open().await;
    }

    fn fail_initial_open_parent_sync_for_test(&self) -> bool {
        self.hooks.take_initial_open_parent_sync_failure()
    }

    fn block_initial_open_publish_for_test(&self) {
        self.hooks.block_initial_open_publish_if_armed();
    }

    async fn after_result_publication_for_test(&self) {
        self.hooks.after_result_publication().await;
    }

    async fn after_add_admission_for_test(&self) {
        self.hooks.after_add_admission().await;
    }

    async fn after_add_for_test(&self) {
        self.hooks.after_add().await;
    }

    fn terminal_publication_fails_for_test(&self) -> bool {
        self.hooks.terminal_publication_fails()
    }

    fn block_custody_sync_for_test(&self) {
        self.hooks.block_custody_sync_if_armed();
    }
    fn terminal_recorded_for_test(&self) {
        self.hooks.terminal_recorded();
    }
}

/// Everything a later preservation transition needs, captured at materialization under the custody
/// cell and retained for the checkout's lifetime (2b2 opus S-9 / sol S-3).
///
/// The 2b2 writer observed all four object identities by descriptor to publish `LiveProtected` —
/// and then discarded them, because `LiveProtected` FORBIDS a claim. At preservation time the
/// objects can no longer be trusted to be the same ones, so re-observing them is not a
/// substitute: it would mint a claim over whatever now occupies those paths.
#[derive(Clone, Debug)]
struct ProtectedCheckoutV1 {
    /// The binding the custodian re-enters with: it carries the custody id (the cell key), the
    /// attempt identity, the node ref, and the frozen plan the claim repeats.
    binding: bridge_core::execution_policy::BoundWorktreeCustodyV1,
    /// The four object identities, observed by descriptor at materialization.
    identities: MaterializedIdentitiesV1,
    /// The recovery locator the materializing add proved. Git-level registration is NOT re-probed
    /// at preservation time — no `WorktreeProvider` operation exposes it, and inventing one is a
    /// later slice's — so the claim reports this answer, downgraded to
    /// [`RecoveryLocatorV1::RegistrationUnproven`] whenever the descriptor reverification fails.
    locator: crate::custody::RecoveryLocatorV1,
}

/// How a mapped checkout is governed — the discriminator the fail-closed deletion gate reads.
///
/// `WtEntry` is exactly the value that flows to the removal block in [`run_cleanup_flight`]:
/// every construction site copies into `WtState`, `entry_for_cleanup` clones it into
/// `state.entry`, and the removal block dereferences it. So a discriminator set at construction
/// is visible verbatim at the one place a checkout can be deleted.
///
/// All four production construction sites set [`Self::Legacy`] in slice 2b1 — the V3 writer and
/// its routing are 2b2's — so production behaviour is unchanged by the discriminator alone. What
/// is *not* unchanged is the disk arm of the gate, which applies to every entry regardless.
///
/// [`run_cleanup_flight`]: WorktreeBackend::run_cleanup_flight
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WtCustodyV1 {
    /// A V2 checkout: a `.meta.json` sidecar, no custody record, no protective state machine.
    /// Ordinary cleanup deletes it exactly as it did before this slice.
    Legacy,
    /// An R2f1b V3 checkout under custody. Never deleted here — 2a's
    /// `CustodySweepDispositionV1::authorizes_checkout_removal` is exhaustively false for every
    /// custody state, and the removal block inherits that refusal.
    Protected,
}

/// Why the removal block declined to delete a checkout.
///
/// Recorded rather than collapsed to a bool because the three arms mean operationally different
/// things: one is the in-memory discriminator, one is durable truth on disk contradicting it, and
/// one is the gate being unable to read durable truth at all.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CheckoutRemovalRefusalV1 {
    /// The mapped entry is custody-discriminated.
    Discriminated,
    /// The entry says legacy but a V3 custody record exists beside the checkout. Durable truth
    /// wins: the record is the authority, the in-memory discriminator is a cache of it.
    RecordPresent,
    /// Durable truth could not be read. Fail closed.
    ProbeInconclusive(String),
    /// The checkout's publication cell is held by another actor, so a writer may be mid-transition
    /// on this very target. Fail closed: an uninspectable custody cell is unknown, and unknown
    /// never licenses deletion (§5.2).
    CellContended(String),
}

impl CheckoutRemovalRefusalV1 {
    fn reason(&self) -> &'static str {
        match self {
            Self::Discriminated => "entry is custody-discriminated",
            Self::RecordPresent => "a V3 custody record exists beside the checkout",
            Self::ProbeInconclusive(_) => "the custody record could not be read",
            Self::CellContended(_) => "the checkout publication cell is held by another owner",
        }
    }

    fn detail(&self) -> &str {
        match self {
            Self::Discriminated | Self::RecordPresent => "",
            Self::ProbeInconclusive(detail) | Self::CellContended(detail) => detail,
        }
    }
}

/// The gate's held window: the publication cell, taken with the REFUSING acquirer, spanning
/// probe → removal (slice 2b2, S7).
///
/// **Why this exists.** 2b1's gate probed for a record and then removed, with nothing serializing
/// the two: a writer publishing `ProtectionPrepared` inside that window makes the gate delete a
/// checkout that is protected on disk by the time the `remove` lands. That was deliberate in 2b1
/// (no writer existed) and is wrong the moment one does.
///
/// **Why the publication cell and not the custody cell.** The gate cannot name the custody cell —
/// the custody id lives inside the record, and the gate's discipline is presence-not-content, so
/// it must never depend on decoding one (a corrupt record must still protect). The canonical
/// target path is the only key both the writer and the gate certainly share.
///
/// This SUPERSEDES the 2b1 dual-review ledger's assignment of "hold the refusing custody lock
/// across probe→removal→settlement" to 2c1 (sol SMELL-1): the writer landing here is exactly what
/// made it due now. What remains 2c1's is holding it across *settlement*, which needs the typed
/// retained/refused disposition 2c1 mints.
struct CheckoutRemovalWindowV1 {
    _cell: crate::custody_lock::PublicationLockGuardV1,
}

impl CheckoutRemovalWindowV1 {
    /// `Ok(None)` means no cell is needed because the enclosing root does not exist: the checkout
    /// is gone, there is nothing for a writer to be publishing about, and refusing there would
    /// permanently wedge the ordinary legacy cleanup of an already-vanished worktree — the same
    /// ruling 2b1 made for `probe_custody_record_presence`'s missing-directory arm. Every other
    /// failure to enter the cell refuses.
    fn enter(entry: &WtEntry) -> Result<Option<Self>, CheckoutRemovalRefusalV1> {
        let Some(root) = Path::new(&entry.worktree_path).parent() else {
            return Err(CheckoutRemovalRefusalV1::ProbeInconclusive(format!(
                "worktree path has no enclosing root: {}",
                entry.worktree_path
            )));
        };
        // The root check must come BEFORE the cell attempt, not after it (repair R6). Entering
        // the cell goes through `liveness::open_persistent_lock_file`, which does
        // `create_dir_all(<root>/.custody-locks)` — so on a vanished root the old order RE-CREATED
        // the `[worktrees].root` tree from a TEARDOWN path, and the `Unavailable` arm it keyed the
        // `Ok(None)` answer on could never fire, because `create_dir_all` had already succeeded.
        // The documented vanished-root behaviour was therefore unreachable and the code did the
        // opposite of what it claimed.
        match root.try_exists() {
            // Root gone: the checkout is gone, there is nothing for a writer to be publishing
            // about, and refusing here would permanently wedge the ordinary legacy cleanup of an
            // already-vanished worktree — the same ruling 2b1 made for
            // `probe_custody_record_presence`'s missing-directory arm.
            Ok(false) => return Ok(None),
            Ok(true) => {}
            Err(error) => {
                return Err(CheckoutRemovalRefusalV1::ProbeInconclusive(format!(
                    "worktree root is unstattable: {error}"
                )))
            }
        }
        match crate::custody_lock::try_acquire_publication_lock_in(root, &entry.worktree_path) {
            Ok(cell) => Ok(Some(Self { _cell: cell })),
            Err(crate::custody_lock::CustodyLockRefusalV1::Contended(id)) => {
                Err(CheckoutRemovalRefusalV1::CellContended(id))
            }
            Err(crate::custody_lock::CustodyLockRefusalV1::Unavailable(_, error)) => {
                Err(CheckoutRemovalRefusalV1::ProbeInconclusive(format!(
                    "checkout publication cell is unavailable: {error}"
                )))
            }
        }
    }
}

/// The R2f1b fail-closed deletion gate. `None` authorizes removal; anything else refuses.
///
/// **Strength-independent and context-free by construction.** It takes only a `WtEntry`, so it
/// cannot consult a cleanup strength, a workflow outcome, or a cancellation cause even by
/// accident — which is the property `ExpiryClaim::Drop`, `BindingGuard::Drop`, and the idle
/// reaper need, since none of them has any of those things to offer.
///
/// **The discriminator/disk rule.** Durable truth is the record at
/// `custody_record_path(worktree_path)`; the discriminator is an in-memory cache of it. Removal
/// is authorized only when BOTH say unprotected, so the gate fails closed in either direction of
/// disagreement:
///
/// * discriminated but no record on disk (a crash between marking and publishing, or a record
///   an actor deleted) — refuse;
/// * legacy discriminator but a record present (a V3 checkout reached through a legacy code
///   path, or a discriminator lost across a restart) — refuse;
/// * the probe cannot answer — refuse.
///
/// The disk arm is what makes the gate survive a process restart, which the discriminator alone
/// cannot: after a crash the map is empty and every rebuilt entry is `Legacy`.
fn checkout_removal_refusal(entry: &WtEntry) -> Option<CheckoutRemovalRefusalV1> {
    if entry.custody == WtCustodyV1::Protected {
        return Some(CheckoutRemovalRefusalV1::Discriminated);
    }
    // Blocking filesystem calls, deliberately: the removal block a few lines below already does
    // blocking `std::fs::remove_file` on this same path, and a stat is strictly cheaper.
    match probe_custody_record_presence(&entry.worktree_path) {
        CustodyRecordPresenceV1::ProvablyAbsent => None,
        CustodyRecordPresenceV1::Present => Some(CheckoutRemovalRefusalV1::RecordPresent),
        CustodyRecordPresenceV1::Inconclusive(detail) => {
            Some(CheckoutRemovalRefusalV1::ProbeInconclusive(detail))
        }
    }
}

/// Run §5.1's `preserve_after_cancel` for one mapped entry. The barrier's whole implementation.
///
/// **Platform exclusion, restated exactly (risk R-10, slice 2c1 review opus S5).** Off unix,
/// `DirectoryIdentityV1` carries no `dev`/`ino`, so `identities_reverify` requires
/// `dev.is_some()` and is therefore **always false** — not "degraded", always false. Every
/// preservation on a non-unix host consequently settles `PreservationUnknown{AmbiguousCleanup}`
/// with a downgraded locator, and `Preserved` is unreachable there. That is MORE protective than
/// the unix behaviour, never less, but it is a real claim-quality cost: an R2f2 consumer on such a
/// host can never be told a checkout was cleanly preserved.
///
/// Returns `None` when the entry is not custody-governed — a V2 checkout has nothing to preserve,
/// and this is what keeps the barrier byte-identical for every legacy path.
///
/// Blocking work (two file locks, a pinned directory, stage/fsync/rename/parent-sync) is offloaded
/// per `custody_lock.rs`'s acquisition contract, exactly as the 2b2 writer does.
async fn preserve_entry_checkout(
    entry: &WtEntry,
    reason: PreservationReasonV1,
) -> PreservationOutcomeV1 {
    if entry.custody != WtCustodyV1::Protected {
        return PreservationOutcomeV1::Refused("checkout is not under R2f1b custody".to_string());
    }
    let Some(protection) = entry.protection.clone() else {
        // Protected by the discriminator, but the materialization evidence a claim is minted from
        // was never captured (or was lost with the process). Refusing is the only honest answer:
        // re-observing the objects now would mint a claim over whatever occupies those paths, and
        // that is precisely the substitution P7 exists to refuse. The checkout stays protected —
        // the gate refuses on the discriminator regardless of this answer.
        return PreservationOutcomeV1::Refused(
            "no retained materialization identities for this checkout".to_string(),
        );
    };
    let Some(worktree_root) = Path::new(&entry.worktree_path)
        .parent()
        .map(Path::to_path_buf)
    else {
        return PreservationOutcomeV1::Refused(format!(
            "worktree path has no enclosing root: {}",
            entry.worktree_path
        ));
    };
    let worktree_path = entry.worktree_path.clone();
    let created_wall_ms = wall_clock_ms();
    let joined = tokio::task::spawn_blocking(move || {
        let custodian = match WorktreeCustodianV1::enter(
            &worktree_root,
            &worktree_path,
            protection.binding.clone(),
        ) {
            Ok(custodian) => custodian,
            Err(error) => return PreservationOutcomeV1::from(error),
        };
        custodian.preserve_after_cancel(
            reason,
            &protection.identities,
            protection.locator,
            created_wall_ms,
        )
    })
    .await;
    match joined {
        Ok(outcome) => outcome,
        Err(error) => PreservationOutcomeV1::Refused(format!("preservation task failed: {error}")),
    }
}

/// What one capability removal settled on. Nothing here is a `Result`: a removal that did not
/// verifiably complete is not an error to propagate, it is a checkout that stayed on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CapabilityRemovalV1 {
    /// Minted, consumed, removed, tombstoned. The only arm that means the checkout is gone AND
    /// the record says so.
    Removed,
    /// Removed and verified gone, but the tombstone's publication outcome is unknown. The record
    /// is `DeleteAuthorized` or `Removed`; both are truthful about a checkout that no longer
    /// exists, and neither can lose work.
    RemovedRecordAmbiguous(String),
    /// The CAS refused, or the provider cannot consume a capability. Nothing was touched.
    MintRefused(String),
    /// The CAS's own publication was ambiguous, so no capability was minted and nothing was
    /// removed. The record is `LiveProtected` or `DeleteAuthorized` — protective either way.
    MintAmbiguous(String),
    /// Authority was minted and the removal did NOT verifiably complete. The record stays
    /// `DeleteAuthorized`, whose sweep disposition is `Recover`: the checkout is recovery-owned,
    /// and no re-mint is possible because the CAS refuses from that state.
    RemovalFailed(String),
}

impl CapabilityRemovalV1 {
    /// Is the checkout provably gone? Exhaustive so a later arm must be classified by decision.
    fn checkout_is_gone(&self) -> bool {
        match self {
            Self::Removed | Self::RemovedRecordAmbiguous(_) => true,
            Self::MintRefused(_) | Self::MintAmbiguous(_) | Self::RemovalFailed(_) => false,
        }
    }
}

/// §5.1's only automatic deletion path, end to end for one checkout.
///
/// The whole sequence runs with the custodian ALIVE, which means both custody cells are held from
/// before the CAS until after the tombstone. That is stronger than the gate's own removal window:
/// while it runs, every deletion-side caller takes the publication cell with the refusing acquirer
/// and fails closed, and no other writer can transition this record. It cannot deadlock — neither
/// `remove_v2` nor anything it calls takes a custody cell — and it is the same shape
/// `materialize_under_custody` already uses to hold the cells across `add_under_custody`.
///
/// Ordering, and why each step is where it is:
///
/// 1. **Preflight the provider capability before any record effect.** A provider on the refusing
///    `remove_v2` default would otherwise leave a durable `DeleteAuthorized` for a removal that
///    could never have started — recovery-owned forever. Same defect shape as 2b2's repair R4.
/// 2. **CAS + mint**, under the cells, off the async executor.
/// 3. **Revalidate**, on the caller's thread with NO await between it and the provider call, so
///    §5.1's "immediately before Git removal" is program order and not an aspiration. It is four
///    `openat`+`fstat` calls; the same blocking-work argument the deletion gate's own record probe
///    makes a few lines below applies verbatim.
/// 4. **`remove_v2`**, which re-checks §5.1's post-conditions (registration absent, target absent).
/// 5. **Tombstone only on a verified removal.** An `Err` from step 4 means "the checkout may still
///    be there", so no `Removed` may be written over it — that is P7's post-condition-disagreement
///    boundary, and it is enforced by the shape of the code, not by a message check.
async fn authorize_and_remove_checkout(
    provider: &Arc<dyn WorktreeProvider>,
    entry: &WtEntry,
    #[cfg(test)] removal_tombstone_parent_sync_fault: Arc<AtomicUsize>,
) -> CapabilityRemovalV1 {
    if entry.custody != WtCustodyV1::Protected {
        return CapabilityRemovalV1::MintRefused("checkout is not under R2f1b custody".to_string());
    }
    let Some(protection) = entry.protection.clone() else {
        // Protected by the discriminator, but the materialization evidence a capability is bound
        // to was never captured. Refusing is the only honest answer — the same fail-closed shape
        // the preservation barrier takes for a missing claim, and for the same reason: an
        // authority minted over identities we never observed authorizes a removal of whatever now
        // occupies those paths.
        return CapabilityRemovalV1::MintRefused(
            "no retained materialization identities for this checkout".to_string(),
        );
    };
    let Some(worktree_root) = Path::new(&entry.worktree_path)
        .parent()
        .map(Path::to_path_buf)
    else {
        return CapabilityRemovalV1::MintRefused(format!(
            "worktree path has no enclosing root: {}",
            entry.worktree_path
        ));
    };
    if !provider.supports_capability_removal() {
        return CapabilityRemovalV1::MintRefused(
            "worktree provider does not implement the R2f1b capability removal".to_string(),
        );
    }

    let worktree_path = entry.worktree_path.clone();
    let canonical_source = entry.canonical_source.clone();
    let minted = tokio::task::spawn_blocking({
        let worktree_path = worktree_path.clone();
        let canonical_source = canonical_source.clone();
        let binding = protection.binding.clone();
        let identities = protection.identities.clone();
        move || -> (Option<WorktreeCustodianV1>, DeletionAuthorizationV1) {
            let custodian =
                match WorktreeCustodianV1::enter(&worktree_root, &worktree_path, binding) {
                    Ok(custodian) => custodian,
                    Err(CustodyWriteRefusalV1::Ambiguous(detail)) => {
                        return (None, DeletionAuthorizationV1::Ambiguous(detail))
                    }
                    Err(other) => {
                        return (None, DeletionAuthorizationV1::Refused(other.to_string()))
                    }
                };
            let authorization = custodian.authorize_deletion(&canonical_source, &identities);
            (Some(custodian), authorization)
        }
    })
    .await;
    let (custodian, authorization) = match minted {
        Ok(minted) => minted,
        Err(error) => {
            return CapabilityRemovalV1::MintRefused(format!(
                "deletion authorization task failed: {error}"
            ))
        }
    };
    let capability = match authorization {
        DeletionAuthorizationV1::Authorized(capability) => capability,
        DeletionAuthorizationV1::Ambiguous(detail) => {
            return CapabilityRemovalV1::MintAmbiguous(detail)
        }
        DeletionAuthorizationV1::Refused(detail) => {
            return CapabilityRemovalV1::MintRefused(detail)
        }
    };
    let Some(custodian) = custodian else {
        return CapabilityRemovalV1::MintRefused(
            "a capability was minted without a custodian".to_string(),
        );
    };

    #[cfg(test)]
    if removal_tombstone_parent_sync_fault.swap(0, Ordering::SeqCst) != 0 {
        custodian.pinned_root().fail_sync_on_nth_call_for_test(1);
    }

    // NO AWAIT between here and the provider call: this is §5.1's "revalidates ... immediately
    // before Git removal".
    let authorized = match capability.revalidate_for_removal() {
        Ok(authorized) => authorized,
        Err(detail) => return CapabilityRemovalV1::RemovalFailed(detail),
    };
    if let Err(error) = provider.remove_v2(authorized).await {
        return CapabilityRemovalV1::RemovalFailed(format!("{error:?}"));
    }

    let recorded =
        tokio::task::spawn_blocking(move || custodian.record_removed(&protection.identities)).await;
    match recorded {
        Ok(RemovalRecordV1::Recorded) => CapabilityRemovalV1::Removed,
        Ok(RemovalRecordV1::Ambiguous(detail)) => {
            CapabilityRemovalV1::RemovedRecordAmbiguous(detail)
        }
        // The checkout IS gone — `remove_v2` proved target and registration absence — so this is
        // not a `RemovalFailed`. What is unknown is only whether the tombstone landed, and both
        // candidate records are truthful about an absent checkout.
        Ok(RemovalRecordV1::Refused(detail)) => CapabilityRemovalV1::RemovedRecordAmbiguous(detail),
        Err(error) => CapabilityRemovalV1::RemovedRecordAmbiguous(format!(
            "removal tombstone task failed: {error}"
        )),
    }
}

/// The DURABLE checkout disposition, re-derived from the record on disk (slice 2c2, P5).
///
/// **The defect this closes (2c1 review, opus W3, made binding on this slice).** A session's
/// disposition lives in its cleanup cell, and the reporter EVICTS that cell the moment a flight
/// reports `Ok` — which a gate refusal does. A later flight therefore starts from `Reclaim` and
/// reports `Retained` for a checkout whose record says `Preserved`. Once the cell is gone the
/// record is the authority, so every flight re-derives from it and takes the stronger of the two.
///
/// It returns `Preserve` for all three preserving states, prepared included: a stranded
/// `PreservationPrepared` is a preservation in progress (2c1 repair RA resumes it), and treating
/// it as anything else would let a mint request run against a checkout somebody is preserving.
fn durable_checkout_disposition(
    worktree_path: &str,
) -> (CheckoutDispositionV1, Option<WorktreeCustodyStateKindV1>) {
    let state = probe_custody_record_state(worktree_path);
    let disposition = match state {
        Some(kind) if kind.is_preserving() => CheckoutDispositionV1::Preserve,
        // No answer, or a state that asserts no preservation. `Reclaim` here means "this read adds
        // no knowledge" — it is the identity of the `max` below, never a downgrade: the caller
        // takes the STRONGER of this and the cell's own disposition.
        _ => CheckoutDispositionV1::Reclaim,
    };
    (disposition, state)
}

/// Map a custody write refusal onto the backend's error vocabulary.
///
/// An AMBIGUOUS publication is deliberately reported as a configure failure, not swallowed: the
/// record may or may not carry the new state, so the configure cannot be attested. It is not a
/// licence to delete anything — the checkout's protection is the record on disk, which the
/// deletion gate reads independently of this return value.
fn custody_write_error(refusal: CustodyWriteRefusalV1) -> BridgeError {
    BridgeError::ConfigInvalid {
        reason: format!("R2f1b custody transition: {refusal}"),
    }
}

fn wall_clock_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// What a cleanup request wants done with the CHECKOUT, as opposed to how hard it tears down the
/// session (that is [`CleanupStrength`]).
///
/// **The join key defect this closes (R-8 / risk R-7, prospective until this slice).** Before 2c1
/// the single-flight join key was `(session cell, strength ordering)` and nothing else, because
/// both strengths reached the same unconditional removal — so there was no second axis to get
/// wrong. The moment a preservation request exists, an equal-strength request of the OTHER
/// disposition would join the in-flight one and be handed its report: a preserve request could be
/// told "done" by a flight that removed the checkout, and a reclaim request could be told "done"
/// by a flight that deliberately kept it.
///
/// `Ord` is the monotonic rule: `Preserve` dominates. Once a session's checkout disposition is
/// preservation, no later request downgrades it (§5.1: "once a preserved claim exists, only
/// R2f2's explicit local retain/archive/delete disposition can clear it; no later healthy
/// projection or TTL can mint deletion authority").
/// **The `Ord` is the whole safety property, and slice 2c2's third variant is placed inside it
/// deliberately.** `Reclaim < DeleteAuthorized < Preserve`. Design note 2 of the 2c1 handoff
/// anticipated exactly this variant and warned that enum equality across generations becomes
/// accidentally true once a third disposition exists, which is why the epoch is carried on the
/// flight slot and re-checked at the mint (P5).
///
/// `Preserve` dominating `DeleteAuthorized` is §5.1's monotonicity in the in-memory half: a
/// workflow-level mint REQUEST cannot lower a checkout whose disposition is already preservation,
/// because `raise_checkout_disposition` only ever moves upward — so the flight that would mint is
/// never even started for a preserved checkout. The durable half is independent and redundant:
/// `WorktreeCustodianV1::authorize_deletion` refuses from every from-state but `LiveProtected`.
/// Two mechanisms, either one sufficient.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
enum CheckoutDispositionV1 {
    /// The ordinary teardown request: remove the checkout if — and only if — the fail-closed
    /// deletion gate authorizes it. This is every pre-2c1 caller, unchanged.
    #[default]
    Reclaim,
    /// §5.1's globally-healthy workflow outcome (slice 2c2): the flight may mint a
    /// `DeletionCapabilityV1` and consume it. Raised ONLY by
    /// `settle_workflow_checkout_v1(GloballyHealthy)`; no context-free caller can reach it.
    DeleteAuthorized,
    /// §5.1's non-success exit: preserve the checkout durably, and never remove it.
    Preserve,
}

/// What a cleanup flight actually did with the checkout.
///
/// **This is the typed retained/refused disposition the 2b1 dual-review ledger made binding on
/// 2c1 (sol-1 / D-1).** Until it existed, a gate refusal returned a bare `Ok` and every caller in
/// the R-11 fan-in read it as "the checkout is gone". `Removed` and
/// `RemovedRecordAmbiguous` are the only arms that mean that; the latter never asserts a durable
/// tombstone.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CheckoutCleanupDispositionV1 {
    /// No mapped checkout for this session; there was nothing to dispose of.
    NotNeeded,
    /// The checkout was removed and its sidecar cleared — the pre-2c1 meaning of a clean report.
    Removed,
    /// The checkout is gone, but syncing the `Removed` tombstone to its parent was ambiguous.
    /// The map can be cleared; only durable-record evidence remains unknown.
    RemovedRecordAmbiguous(String),
    /// A removal was authorized and did not complete. The flight's `result` carries the error.
    RemovalFailed,
    /// Deliberately retained: the fail-closed deletion gate refused on custody evidence, or could
    /// not read durable truth. NOT a clean completion, and never to be projected as one.
    Retained,
    /// Deliberately retained AND durably preserved by this slice's §5.1 barrier.
    Preserved,
}

impl CheckoutCleanupDispositionV1 {
    fn backend_disposition(&self) -> BackendCleanupDispositionV1 {
        match self {
            Self::NotNeeded | Self::Removed => BackendCleanupDispositionV1::Complete,
            Self::Retained => BackendCleanupDispositionV1::Retained,
            Self::Preserved => BackendCleanupDispositionV1::Preserved,
            Self::RemovedRecordAmbiguous(_) | Self::RemovalFailed => {
                BackendCleanupDispositionV1::Unknown
            }
        }
    }

    /// The static teardown transition code this disposition publishes on a successful flight.
    ///
    /// A distinct code rather than a distinct `PhaseStatus`: the session teardown genuinely did
    /// complete (the gate's refusal is scoped to the checkout, and a real inner failure is still
    /// reported as `Failed`), so `PhaseStatus::Skipped` would assert that no teardown happened,
    /// which is false. What was skipped is the checkout removal, and that is what the code names.
    fn completed_code(self, strength: CleanupStrength) -> &'static str {
        match self {
            Self::NotNeeded | Self::Removed | Self::RemovalFailed => strength.transition_codes().1,
            Self::RemovedRecordAmbiguous(_) => "worktree.teardown.removed_record_ambiguous",
            Self::Retained => "worktree.teardown.retained",
            Self::Preserved => "worktree.teardown.preserved",
        }
    }
}

/// One cleanup flight's answer: the teardown result AND what became of the checkout.
#[derive(Clone, Debug)]
struct CleanupReportV1 {
    result: Result<BackendCleanupDispositionV1, BridgeError>,
    checkout: CheckoutCleanupDispositionV1,
}

impl CleanupReportV1 {
    fn ok(checkout: CheckoutCleanupDispositionV1) -> Self {
        Self::settled(checkout, BackendCleanupDispositionV1::Complete, None)
    }

    fn settled(
        checkout: CheckoutCleanupDispositionV1,
        inner: BackendCleanupDispositionV1,
        error: Option<BridgeError>,
    ) -> Self {
        let result = match error {
            Some(error) => Err(error),
            None => Ok(inner.combine(checkout.backend_disposition())),
        };
        Self { result, checkout }
    }

    fn is_ok(&self) -> bool {
        self.result.is_ok()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CleanupStrength {
    Forget,
    Release,
}

impl CleanupStrength {
    fn transition_codes(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Forget => (
                "worktree.teardown.forget",
                "worktree.teardown.forgotten",
                "worktree.teardown.forget_failed",
            ),
            Self::Release => (
                "worktree.teardown.release",
                "worktree.teardown.released",
                "worktree.teardown.release_failed",
            ),
        }
    }
}

#[derive(Default)]
struct CleanupCellState {
    inner_strength: Option<CleanupStrength>,
    inner_disposition: BackendCleanupDispositionV1,
    provider_removed: bool,
    sidecar_removed: bool,
    entry: Option<WtEntry>,
}

struct CleanupCell {
    state: Mutex<CleanupCellState>,
    flight: StdMutex<Option<CleanupFlightSlot>>,
    lifecycle: StdMutex<CleanupLifecycle>,
    /// Serializes a preservation raise with the deletion generation validation and its subsequent
    /// `LiveProtected -> DeleteAuthorized` mint. The lifecycle mutex alone cannot do that: it is
    /// intentionally released before the async custody-cell admission, leaving a preserve writer
    /// able to change the epoch in the old check-to-CAS window.
    deletion_admission: Mutex<()>,
    #[cfg(test)]
    deletion_admission_barrier: Arc<DeletionAdmissionBarrier>,
    #[cfg(test)]
    removal_projection_barrier: Arc<DeletionAdmissionBarrier>,
    configure_settled: Notify,
}

struct CleanupFlightSlot {
    id: u64,
    strength: CleanupStrength,
    /// The checkout disposition this flight is serving. Half of the join key (slice 2c1, P3).
    disposition: CheckoutDispositionV1,
    /// The monotonic identity of that disposition, minted from the backend-wide counter the
    /// instant the cell's disposition last CHANGED. Redundant with `disposition` today by
    /// construction — only a strict upgrade mints a new epoch — and kept anyway so the invariant
    /// "a flight serves exactly the disposition generation it was started for" is asserted rather
    /// than inferred, and so a future third disposition cannot make equality accidental.
    disposition_epoch: u64,
    report: CleanupReportReceiver,
    #[cfg(test)]
    joined_waiters: u64,
}

type CleanupReportReceiver = watch::Receiver<Option<CleanupReportV1>>;
type CleanupFlightHandle = (CleanupStrength, CleanupReportReceiver);

#[derive(Default)]
struct CleanupLifecycle {
    configuring: u64,
    active_configures: HashSet<u64>,
    configured: bool,
    cleanup_started: bool,
    failed_configure_cleanup_pending: bool,
    /// The cell's monotonic checkout disposition and its epoch (slice 2c1, P3).
    ///
    /// It lives in the LIFECYCLE mutex, not in `CleanupCellState`, because the join decision is
    /// made in `start_or_join_cleanup`, which is deliberately synchronous — it publishes the
    /// flight before the caller's first await so that dropping the report receiver detaches
    /// rather than cancels. `CleanupCellState` is behind an async mutex and is unreachable there.
    checkout_disposition: CheckoutDispositionV1,
    disposition_epoch: u64,
    /// Why preservation was requested, retained so the flight-side barrier can RETRY a
    /// preservation whose first attempt was ambiguous or refused, with the caller's original
    /// trigger rather than a guess.
    preservation_reason: Option<crate::custody::PreservationReasonV1>,
}

#[cfg(test)]
#[derive(Default)]
struct DeletionAdmissionBarrier {
    armed: AtomicBool,
    checked: Notify,
    proceed: Notify,
}
struct ConfigureAdmission<'a> {
    owner: &'a WorktreeBackend,
    count: &'a AtomicU64,
    notify: &'a Notify,
    id: u64,
    session: String,
    session_id: SessionId,
    cell: Arc<CleanupCell>,
    cells: Arc<StdMutex<HashMap<String, Arc<CleanupCell>>>>,
    cleanup_on_drop: bool,
}

impl Drop for ConfigureAdmission<'_> {
    fn drop(&mut self) {
        let (remove_configure_only_cell, start_cleanup) = {
            let mut lifecycle = self
                .cell
                .lifecycle
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let start_cleanup = self.cleanup_on_drop && !lifecycle.configured;
            if start_cleanup {
                lifecycle.failed_configure_cleanup_pending = true;
            }
            lifecycle.configuring = lifecycle
                .configuring
                .checked_sub(1)
                .expect("configure admission count is balanced");
            assert!(
                lifecycle.active_configures.remove(&self.id),
                "configure admission identity is balanced"
            );
            self.cell.configure_settled.notify_waiters();
            (
                !lifecycle.configured
                    && lifecycle.configuring == 0
                    && !lifecycle.cleanup_started
                    && !lifecycle.failed_configure_cleanup_pending,
                start_cleanup,
            )
        };
        if remove_configure_only_cell {
            let mut cells = self.cells.lock().unwrap_or_else(|error| error.into_inner());
            if cells
                .get(&self.session)
                .is_some_and(|current| Arc::ptr_eq(current, &self.cell))
            {
                let lifecycle = self
                    .cell
                    .lifecycle
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if !lifecycle.configured
                    && lifecycle.configuring == 0
                    && !lifecycle.cleanup_started
                    && !lifecycle.failed_configure_cleanup_pending
                {
                    cells.remove(&self.session);
                }
            }
        }
        self.count.fetch_sub(1, Ordering::SeqCst);
        self.notify.notify_waiters();
        if start_cleanup {
            // Reservation publication arms this synchronous fallback before
            // provider/sidecar/inner awaits. Dropping the returned receiver
            // detaches from the observer-free flight; its reporter retains
            // exact failed-configure retry ownership.
            let _ =
                self.owner
                    .start_or_join_cleanup(&self.session_id, CleanupStrength::Release, true);
        }
    }
}

impl ConfigureAdmission<'_> {
    fn id(&self) -> u64 {
        self.id
    }

    fn retain_for_session(&mut self) {
        self.cell
            .lifecycle
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .configured = true;
        self.cleanup_on_drop = false;
    }

    fn retain_failed_configure_cleanup(&mut self) {
        self.cell
            .lifecycle
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .failed_configure_cleanup_pending = true;
        self.cleanup_on_drop = true;
    }

    fn arm_cleanup_on_drop(&mut self) {
        self.cleanup_on_drop = true;
    }
}

impl CleanupCell {
    fn new() -> Self {
        Self {
            state: Mutex::new(CleanupCellState::default()),
            flight: StdMutex::new(None),
            lifecycle: StdMutex::new(CleanupLifecycle::default()),
            #[cfg(test)]
            deletion_admission_barrier: Arc::new(DeletionAdmissionBarrier::default()),
            #[cfg(test)]
            removal_projection_barrier: Arc::new(DeletionAdmissionBarrier::default()),
            deletion_admission: Mutex::new(()),
            configure_settled: Notify::new(),
        }
    }

    #[cfg(test)]
    async fn pause_deletion_mint_for_test(&self) {
        if self
            .deletion_admission_barrier
            .armed
            .swap(false, Ordering::SeqCst)
        {
            self.deletion_admission_barrier.checked.notify_one();
            self.deletion_admission_barrier.proceed.notified().await;
        }
    }

    // 3s repair R1: pauses AFTER the removal + tombstone, BEFORE the map projection — the window
    // both review lenses named. Discriminates the deletion-admission guard's scope: with the guard
    // held across the projection a queued preservation writer stays blocked here; with the old
    // block-scoped guard it would run against the stale map entry.
    #[cfg(test)]
    async fn pause_removal_projection_for_test(&self) {
        if self
            .removal_projection_barrier
            .armed
            .swap(false, Ordering::SeqCst)
        {
            self.removal_projection_barrier.checked.notify_one();
            self.removal_projection_barrier.proceed.notified().await;
        }
    }
}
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

#[async_trait::async_trait]
impl AgentBackend for WorktreeBackend {
    async fn prompt(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
    ) -> Result<BackendStream, BridgeError> {
        self.inner.prompt(session, parts).await
    }

    async fn prompt_observed(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
        sink: Arc<dyn RichEventSink>,
    ) -> Result<BackendStream, BridgeError> {
        self.inner.prompt_observed(session, parts, sink).await
    }

    async fn prompt_with_observers(
        &self,
        session: &SessionId,
        parts: Vec<Part>,
        observers: BackendObservers,
    ) -> Result<BackendStream, BridgeError> {
        self.inner
            .prompt_with_observers(session, parts, observers)
            .await
    }

    fn resource_flight_v1(&self) -> Result<BackendResourceFlightV1, BridgeError> {
        self.inner.resource_flight_v1()
    }

    fn session_catalog(&self, session: &SessionId) -> Option<bridge_core::catalog::AgentCaps> {
        self.inner.session_catalog(session)
    }

    fn attach_resource_flight_owner_v1(
        &self,
        session: &SessionId,
    ) -> Result<BackendResourceFlightV1, BridgeError> {
        self.inner.attach_resource_flight_owner_v1(session)
    }

    fn transfer_cleanup_deadline_v1(
        &self,
        session: &SessionId,
        reason: BoundedRecoveryReasonV1,
    ) -> Result<CleanupDeadlineTransferV1, BridgeError> {
        self.inner.transfer_cleanup_deadline_v1(session, reason)
    }

    async fn cancel(&self, session: &SessionId) -> Result<(), BridgeError> {
        self.inner.cancel(session).await
    }

    async fn cancel_observed(
        &self,
        session: &SessionId,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<(), BridgeError> {
        self.inner.cancel_observed(session, observer).await
    }

    async fn configure_turn(&self, session: &SessionId, meta: TurnMeta) {
        self.inner.configure_turn(session, meta).await;
    }

    async fn configure_turn_liveness(
        &self,
        session: &SessionId,
        liveness: bridge_core::turn_liveness::TurnLivenessRequestV1,
    ) {
        self.inner.configure_turn_liveness(session, liveness).await;
    }

    async fn configure_bound_session(
        &self,
        session: &SessionId,
        spec: &BoundSessionSpecV1,
    ) -> Result<(), BridgeError> {
        let admission = self.admit_configure(session)?;
        let frozen = spec.provider_effect.frozen();
        let session_cwd = spec
            .session
            .cwd
            .as_ref()
            .ok_or(BridgeError::ConfigMismatch {
                field: "bound session cwd",
            })?;
        if session_cwd != &frozen.effect.effective_session_cwd
            || session_cwd != frozen.checkout.effective_cwd()
        {
            return Err(BridgeError::ConfigMismatch {
                field: "bound session cwd",
            });
        }

        match &frozen.checkout {
            FrozenCheckoutEffectV1::Direct { .. } => {
                let mut admission = admission;
                let result = self.inner.configure_bound_session(session, spec).await;
                if result.is_ok() {
                    admission.retain_for_session();
                }
                result
            }
            FrozenCheckoutEffectV1::Worktree { .. } => {
                let resolved =
                    validate_bound_worktree(&self.cfg, &self.allowed_root, &frozen.checkout)?;
                self.configure_bound_resolved_with_admission(session, spec, resolved, admission)
                    .await
            }
        }
    }

    async fn configure_session(
        &self,
        session: &SessionId,
        spec: &SessionSpec,
    ) -> Result<(), BridgeError> {
        let mut admission = self.admit_configure(session)?;
        let repo = match &spec.cwd {
            Some(c) => c.clone(),
            None => {
                let result = self.inner.configure_session(session, spec).await;
                if result.is_ok() {
                    admission.retain_for_session();
                }
                return result;
            }
        };

        if !self.provider.is_git_repo(repo.as_str()).await {
            let result = self.inner.configure_session(session, spec).await;
            if result.is_ok() {
                admission.retain_for_session();
            }
            return result;
        }

        let resolved = resolve_worktree(
            &self.cfg,
            &self.allowed_root,
            repo.as_str(),
            session.as_str(),
        )?;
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
                Some(WtState::Ready(e)) => {
                    if e.canonical_source != resolved.canonical_source {
                        return Err(BridgeError::ConfigMismatch { field: "cwd" });
                    }
                    let worktree_path = e.worktree_path.clone();
                    drop(map);
                    let sub = SessionSpec {
                        config: spec.config.clone(),
                        cwd: Some(SessionCwd::parse(&worktree_path)?),
                    };
                    let result = self.inner.configure_session(session, &sub).await;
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
                        // The reservation owner was canceled before publishing
                        // Ready. Give up our own admission so the cleanup flight
                        // can take the orphaned metadata without self-waiting.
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

        let common_dir = match self
            .provider
            .add(&resolved.canonical_source, &resolved.worktree_path)
            .await
        {
            Ok(common_dir) => common_dir,
            Err(e) => {
                // Keep the reservation metadata until the shared cleanup cell
                // owns it. Provider add may have partially succeeded, so an
                // explicit retry must retain the exact source/path.
                admission.retain_failed_configure_cleanup();
                drop(admission);
                let _ = self
                    .cleanup_session_with_sealed_admission(session, CleanupStrength::Release, true)
                    .await;
                return Err(e);
            }
        };

        let sidecar = WorktreeSidecar {
            canonical_source: resolved.canonical_source.clone(),
            common_dir,
            worktree_path: resolved.worktree_path.clone(),
            owner: self.cfg.owner.clone(),
            run_id: self.identity.run_id.clone(),
            host: self.identity.host.clone(),
            lease: self.identity.lease.clone(),
        };
        if let Err(e) = write_sidecar(&sidecar) {
            admission.retain_failed_configure_cleanup();
            drop(admission);
            let _ = self
                .cleanup_session_with_sealed_admission(session, CleanupStrength::Release, true)
                .await;
            return Err(e);
        }

        let sub_cwd = match SessionCwd::parse(&resolved.worktree_path) {
            Ok(cwd) => cwd,
            Err(e) => {
                admission.retain_failed_configure_cleanup();
                drop(admission);
                let _ = self
                    .cleanup_session_with_sealed_admission(session, CleanupStrength::Release, true)
                    .await;
                return Err(e);
            }
        };
        let sub = SessionSpec {
            config: spec.config.clone(),
            cwd: Some(sub_cwd),
        };
        if let Err(e) = self.inner.configure_session(session, &sub).await {
            admission.retain_failed_configure_cleanup();
            drop(admission);
            let _ = self
                .cleanup_session_with_sealed_admission(session, CleanupStrength::Release, true)
                .await;
            return Err(e);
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
                    custody: WtCustodyV1::Legacy,
                    protection: None,
                }),
            );
            self.notify.notify_waiters();
            drop(map);
            if sealed {
                // Per-session cleanup waits for admitted configuration. Give
                // up this admission before joining the cleanup flight to avoid
                // waiting on ourselves during retirement.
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

    async fn forget_session(&self, session: &SessionId) {
        let _ = self.cleanup_session(session, CleanupStrength::Forget).await;
    }

    async fn forget_session_checked(
        &self,
        session: &SessionId,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.cleanup_session(session, CleanupStrength::Forget).await
    }

    async fn forget_session_observed(
        &self,
        session: &SessionId,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.cleanup_session_observed(session, CleanupStrength::Forget, observer)
            .await
    }

    async fn release_session(&self, session: &SessionId) {
        let _ = self
            .cleanup_session(session, CleanupStrength::Release)
            .await;
    }

    async fn release_session_checked(
        &self,
        session: &SessionId,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.cleanup_session(session, CleanupStrength::Release)
            .await
    }

    async fn release_session_observed(
        &self,
        session: &SessionId,
        observer: Arc<dyn DiagnosticObserver>,
    ) -> Result<BackendCleanupDispositionV1, BridgeError> {
        self.cleanup_session_observed(session, CleanupStrength::Release, observer)
            .await
    }

    /// §5.1 step 6's barrier, from the caller's side: preserve this session's checkout BEFORE the
    /// caller signals the session or its resources.
    ///
    /// This backend does NOT forward to `inner`. A checkout belongs to the worktree layer; an
    /// inner ACP/API/container backend owns none, so forwarding would only give a wrapped backend
    /// a chance to answer a question about an object it does not have.
    ///
    /// Three effects, in this order, and the order matters:
    ///
    /// 1. **The transitions run first** — `LiveProtected → PreservationPrepared →
    ///    Preserved | PreservationUnknown` — so the durable claim exists before the caller's next
    ///    line, which is the death signal.
    /// 2. **The session's checkout disposition is raised to `Preserve`**, monotonically, so every
    ///    later cleanup flight for this session serves preservation and no equal-strength reclaim
    ///    can join a preserve flight (or the reverse).
    /// 3. **A terminally-preserved `Ready` entry becomes `Retained`**, which is what stops
    ///    `configure_session` handing a checkout awaiting R2f2 disposition to the next session
    ///    (2b1 opus S-3).
    ///
    /// # RULING — context-free callers must NOT arm preservation (slice 2c1 review)
    ///
    /// `SessionManager` (its eleven direct `release_session` sites, `ExpiryClaim`'s three entry
    /// APIs, the idle reaper), `BindingGuard::Drop`, `ConfigureAdmission::Drop` and controller
    /// retire must **not** call this method, and none of them does. It was proposed that a manager
    /// should preserve before every cancel; that is refused, and the reason is mechanical rather
    /// than stylistic: those callers have no workflow outcome by construction — a reaper fires on
    /// idleness, a `Drop` on a dropped future — so an unconditional manager-side `Preserve` would
    /// terminalize the checkout of a perfectly healthy warm session that merely went quiet, and
    /// `Preserved` is R2f1b-terminal. Only an R2f2 disposition could undo it.
    ///
    /// What those callers get instead is the fail-closed gate: their teardown reaches
    /// `run_cleanup_flight`, the gate refuses on custody evidence, and the report says `Retained`.
    /// The checkout survives with no claim, and the workflow-level owner (2c2's post-loop mint)
    /// makes the actual disposition decision when it has the outcome to make it with. Losing the
    /// exact claim in that window is the accepted cost, and it is bounded by 2c2 landing.
    async fn preserve_checkout_v1(
        &self,
        session: &SessionId,
        reason: CheckoutPreservationReasonV1,
    ) -> CheckoutPreservationV1 {
        let reason = match reason {
            CheckoutPreservationReasonV1::NodeFailure => PreservationReasonV1::NodeFailure,
            CheckoutPreservationReasonV1::Cancellation => PreservationReasonV1::Cancellation,
        };
        let entry = match self.map.lock().await.get(session.as_str()) {
            Some(WtState::Ready(entry)) | Some(WtState::Retained { entry, .. }) => entry.clone(),
            Some(WtState::Reserving { entry, .. }) => entry.clone(),
            None => return CheckoutPreservationV1::NoCheckoutUnderCustody,
        };
        if entry.custody != WtCustodyV1::Protected {
            return CheckoutPreservationV1::NoCheckoutUnderCustody;
        }
        if self
            .raise_checkout_disposition(session, CheckoutDispositionV1::Preserve, Some(reason))
            .await
            .is_none()
        {
            return CheckoutPreservationV1::NoCheckoutUnderCustody;
        }
        // 3s linearization: the raise above queues at the deletion-admission guard, so an
        // in-flight capability mint completes before it returns — and (repair R1, both review
        // lenses) the mint holds that guard THROUGH its map projection, so this post-admission
        // re-read is exact in BOTH directions: absence means removal preceded the raise, and
        // presence means the checkout genuinely still exists (no removal can be mid-projection
        // while this writer holds admission, and no new mint can run once `Preserve` is raised).
        let entry = match self.map.lock().await.get(session.as_str()) {
            Some(WtState::Ready(entry)) | Some(WtState::Retained { entry, .. }) => entry.clone(),
            Some(WtState::Reserving { entry, .. }) => entry.clone(),
            None => return CheckoutPreservationV1::NoCheckoutUnderCustody,
        };
        if entry.custody != WtCustodyV1::Protected {
            return CheckoutPreservationV1::NoCheckoutUnderCustody;
        }
        let outcome = preserve_entry_checkout(&entry, reason).await;
        let retention = match &outcome {
            PreservationOutcomeV1::Preserved | PreservationOutcomeV1::AlreadyPreserved => {
                Some(CheckoutRetentionV1::Preserved)
            }
            PreservationOutcomeV1::PreservationUnknown(_)
            | PreservationOutcomeV1::AlreadyUnknown => {
                Some(CheckoutRetentionV1::PreservationUnknown)
            }
            // Repair RE-6: an ambiguous outcome is NOT a `PreservationUnknown` record. After an
            // ambiguous prepared publication the disk says `PreservationPrepared`, and repair RA
            // makes that resumable, so it must stay distinguishable from a terminal state.
            PreservationOutcomeV1::Ambiguous(_) => Some(CheckoutRetentionV1::PreservationAmbiguous),
            PreservationOutcomeV1::Refused(_) => None,
        };
        if let Some(retention) = retention {
            let mut map = self.map.lock().await;
            let promote = matches!(
                map.get(session.as_str()),
                Some(WtState::Ready(current)) if current.worktree_path == entry.worktree_path
            );
            if promote {
                map.insert(
                    session.as_str().to_owned(),
                    WtState::Retained { entry, retention },
                );
                self.notify.notify_waiters();
            }
        }
        match outcome {
            PreservationOutcomeV1::Preserved | PreservationOutcomeV1::AlreadyPreserved => {
                CheckoutPreservationV1::Preserved
            }
            PreservationOutcomeV1::PreservationUnknown(reason) => {
                CheckoutPreservationV1::Unknown(format!("{reason:?}"))
            }
            PreservationOutcomeV1::AlreadyUnknown => {
                CheckoutPreservationV1::Unknown("already preservation-unknown".to_string())
            }
            PreservationOutcomeV1::Ambiguous(detail) => CheckoutPreservationV1::Ambiguous(detail),
            PreservationOutcomeV1::Refused(detail) => CheckoutPreservationV1::Refused(detail),
        }
    }

    /// §5.1's workflow-level checkout disposition (slice 2c2) — the post-loop settlement, and the
    /// ONLY entry point in the workspace from which a `DeletionCapabilityV1` can be minted.
    ///
    /// # The V2 boundary is the first check, and it is load-bearing
    ///
    /// A non-custody entry returns `NoCheckoutUnderCustody` before any disposition is raised and
    /// before any flight is started, so a legacy checkout's teardown is byte-identical to
    /// pre-2c2: the executor may call this for every session it configured without knowing which
    /// ones are V3, and a V2 session gets no extra release, no extra probe, and no extra cleanup
    /// flight. The worktree layer is the only layer that knows, so it is the one that answers.
    ///
    /// # The two arms
    ///
    /// * **Not healthy** — exactly [`Self::preserve_checkout_v1`]'s behaviour, reached through the
    ///   same helper. This is what disposes of P6's gate-retained context-free deaths: a checkout
    ///   whose session a reaper or a `Drop` tore down mid-run is `Retained` with NO claim (2c1's
    ///   ruling), and this pass is where it finally gets one.
    /// * **Globally healthy** — raise the disposition to `DeleteAuthorized` (monotonically: a
    ///   checkout already at `Preserve` is NOT lowered, so a preserved sibling cannot be deleted by
    ///   a later healthy projection) and run one ordinary `Release` cleanup flight. The mint,
    ///   the capability, and its consumption all live inside that flight, so the capability never
    ///   escapes the function that creates it.
    ///
    /// Running the healthy arm through the cleanup flight rather than beside it is deliberate: it
    /// is what makes the removal single-flighted against every concurrent teardown of the same
    /// session, gives it 2c1's typed `CleanupReportV1`, and composes the map-entry lifecycle
    /// (`Retained` cleared exactly once) with a capability-driven removal.
    async fn settle_workflow_checkout_v1(
        &self,
        session: &SessionId,
        outcome: WorkflowCheckoutOutcomeV1,
    ) -> CheckoutSettlementV1 {
        let mapped = match self.map.lock().await.get(session.as_str()) {
            Some(WtState::Ready(entry))
            | Some(WtState::Retained { entry, .. })
            | Some(WtState::Reserving { entry, .. }) => entry.clone(),
            None => return CheckoutSettlementV1::NoCheckoutUnderCustody,
        };
        if mapped.custody != WtCustodyV1::Protected {
            return CheckoutSettlementV1::NoCheckoutUnderCustody;
        }
        let reason = match outcome {
            WorkflowCheckoutOutcomeV1::NotHealthy(reason) => {
                return match self.preserve_checkout_v1(session, reason).await {
                    CheckoutPreservationV1::Preserved => CheckoutSettlementV1::Preserved,
                    CheckoutPreservationV1::Unknown(_detail) => CheckoutSettlementV1::Preserved,
                    CheckoutPreservationV1::Ambiguous(detail) => {
                        CheckoutSettlementV1::Ambiguous(detail)
                    }
                    CheckoutPreservationV1::Refused(detail) => {
                        CheckoutSettlementV1::Refused(detail)
                    }
                    CheckoutPreservationV1::NoCheckoutUnderCustody => {
                        CheckoutSettlementV1::NoCheckoutUnderCustody
                    }
                };
            }
            WorkflowCheckoutOutcomeV1::GloballyHealthy => None,
        };
        if self
            .raise_checkout_disposition(session, CheckoutDispositionV1::DeleteAuthorized, reason)
            .await
            .is_none()
        {
            return CheckoutSettlementV1::Refused(
                "the worktree backend is retiring; the checkout stays protected".to_string(),
            );
        }
        let report = self
            .cleanup_session_reported(session, CleanupStrength::Release, false)
            .await;
        match report.checkout {
            CheckoutCleanupDispositionV1::Removed => CheckoutSettlementV1::Removed,
            CheckoutCleanupDispositionV1::RemovedRecordAmbiguous(detail) => {
                CheckoutSettlementV1::RemovedRecordAmbiguous(detail)
            }
            CheckoutCleanupDispositionV1::Preserved => CheckoutSettlementV1::Preserved,
            CheckoutCleanupDispositionV1::NotNeeded => CheckoutSettlementV1::NoCheckoutUnderCustody,
            CheckoutCleanupDispositionV1::Retained
            | CheckoutCleanupDispositionV1::RemovalFailed => {
                CheckoutSettlementV1::Retained(match &report.result {
                    Ok(_) => "the checkout was retained under R2f1b custody".to_string(),
                    Err(error) => format!("{error:?}"),
                })
            }
        }
    }

    async fn reconcile_config(
        &self,
        session: &SessionId,
        spec: &SessionSpec,
    ) -> Result<ReconcileOutcome, BridgeError> {
        // DECISION (slice 2c1 review, opus S7): `WtState::Retained` deliberately gets NO arm here
        // and falls through the wildcard to "not mapped". Reconciliation only forwards model and
        // effort to a live inner session; it hands no checkout to anybody and performs no
        // filesystem work, so the reuse hazard `Retained` exists to stop is not present. Routing a
        // retained checkout's path into a reconcile would be strictly worse — it would name a
        // preserved cwd to a live session — and refusing outright would break reconciliation for a
        // session whose checkout is merely retained. Falling through reconciles against the
        // caller's own spec, which is correct for both.
        let mapped = match self.map.lock().await.get(session.as_str()) {
            Some(WtState::Ready(e)) => Some(e.worktree_path.clone()),
            _ => None,
        };
        match mapped {
            Some(wt) => {
                let sub = SessionSpec {
                    config: spec.config.clone(),
                    cwd: Some(SessionCwd::parse(&wt)?),
                };
                self.inner.reconcile_config(session, &sub).await
            }
            None => self.inner.reconcile_config(session, spec).await,
        }
    }

    fn capabilities(&self) -> AgentSessionCaps {
        self.inner.capabilities()
    }

    fn terminal_evidence_capability(&self) -> EvidenceCapability {
        self.inner.terminal_evidence_capability()
    }

    fn bridge_owned_acp_child_liveness(&self) -> AcpChildLiveness {
        self.inner.bridge_owned_acp_child_liveness()
    }

    async fn retire(&self) -> Result<(), BridgeError> {
        self.inner.resource_flight_v1()?;
        {
            // Linearize the admission boundary with configure publication and
            // successful-flight eviction. A configured session already owns a
            // retained cell, so no known owner can fall through the sealed
            // no-op path before retirement snapshots it.
            let _cells = self
                .cleanup_cells
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            self.sealed.store(true, Ordering::SeqCst);
        }

        loop {
            let settled = self.configure_settled.notified();
            if self.configure_inflight.load(Ordering::SeqCst) == 0 {
                break;
            }
            settled.await;
        }

        // No configure admission remains. A Ready entry is ordinary retirement
        // work; any remaining Reserving entry is an ownerless canceled
        // configure whose stored cleanup metadata is now safe to take over.
        let mut sessions: Vec<String> = self.map.lock().await.keys().cloned().collect();
        sessions.extend(
            self.cleanup_cells
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .keys()
                .cloned(),
        );
        sessions.extend(
            self.preparation_flights
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .keys()
                .cloned(),
        );
        sessions.sort();
        sessions.dedup();

        let mut first_error = None;
        for raw in sessions {
            #[cfg(test)]
            {
                if self
                    .cleanup_cells
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .contains_key(&raw)
                {
                    self.retirement_joined_cell_count
                        .fetch_add(1, Ordering::SeqCst);
                    self.retirement_joined_cell.notify_waiters();
                }
            }
            let Ok(session) = SessionId::parse(raw) else {
                if first_error.is_none() {
                    first_error = Some(BridgeError::InvalidStateTransition);
                }
                continue;
            };
            if let Err(error) = self
                .cleanup_session_with_sealed_admission(&session, CleanupStrength::Release, true)
                .await
            {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        if let Err(error) = self.inner.retire().await {
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
#[path = "backend_tests.rs"]
mod tests;
